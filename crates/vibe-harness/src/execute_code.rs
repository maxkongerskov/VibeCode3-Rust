//! `execute_code`: bounded Python or JavaScript script runner.
//!
//! Port of the sidecar's `ExecuteCode.swift` wrapper semantics: supported
//! runtimes (python3 / node), per-runtime invocation from a temp script file,
//! output capping through `OutputBudget`, a hard timeout, exit-code
//! reporting, and the same Seatbelt write fence shape as `run_shell` when the
//! session is sandboxed on macOS. Missing runtimes are explicit errors.
//!
//! The Swift original also injects a `call_tool(name, args)` RPC bridge into
//! the script prelude; that bridge dispatches through the live tool registry
//! and is not part of this port — the schema description intentionally does
//! not promise it.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::output_budget;
use crate::tools::{
    arg_i64, arg_str, executable_search_dirs, find_executable_in, run_bounded, ToolOutcome,
    ToolRuntime,
};

/// Seatbelt write fence for execute_code. Port of the sidecar's
/// `seatbeltProfile(writableRoots:deniedRoots:)`: writes are denied by
/// default, allowed only under the writable roots (plus the null/zero/tty
/// devices), and the main checkout is denied when a worktree is active.
fn seatbelt_profile(writable_roots: &[PathBuf], denied_roots: &[PathBuf]) -> String {
    let quote = |value: &Path| {
        format!(
            "\"{}\"",
            value
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
        )
    };
    let mut lines = vec![
        "(version 1)".to_string(),
        ";; VibeCode3 execute_code write fence".to_string(),
        "(allow default)".to_string(),
        "(deny file-write*)".to_string(),
        "(deny file-write-create)".to_string(),
    ];
    if !writable_roots.is_empty() {
        lines.push("(allow file-write*".to_string());
        for root in writable_roots {
            lines.push(format!("  (subpath {})", quote(root)));
        }
        lines.push(")".to_string());
        lines.push("(allow file-write-create".to_string());
        for root in writable_roots {
            lines.push(format!("  (subpath {})", quote(root)));
        }
        lines.push(")".to_string());
    }
    for root in denied_roots {
        lines.push(format!("(deny file-write* (subpath {}))", quote(root)));
        lines.push(format!(
            "(deny file-write-create (subpath {}))",
            quote(root)
        ));
    }
    lines.push("(allow file-write-data".to_string());
    for device in ["/dev/null", "/dev/zero", "/dev/tty"] {
        lines.push(format!("  (literal \"{}\")", device));
    }
    lines.push(")".to_string());
    format!("{}\n", lines.join("\n"))
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| crate::permissions::lexical_normalize(path))
}

fn is_inside(path: &Path, root: &Path) -> bool {
    let root_str = root.to_string_lossy();
    let prefix = if root_str.ends_with('/') {
        root_str.to_string()
    } else {
        format!("{root_str}/")
    };
    path == root || path.to_string_lossy().starts_with(&prefix)
}

fn missing_runtime_error(name: &str) -> String {
    format!("execute_code: {name} was not found on this Mac.")
}

pub(crate) async fn tool_execute_code(
    runtime: &ToolRuntime,
    args: &Value,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let raw_language = match arg_str(args, "language") {
        Ok(value) => value.trim().to_ascii_lowercase(),
        Err(error) => return ToolOutcome::error(format!("execute_code: {error}")),
    };
    let language = match raw_language.as_str() {
        "python" | "python3" | "py" => "python",
        "javascript" | "js" | "node" => "javascript",
        _ => {
            return ToolOutcome::error("execute_code: language must be python or javascript");
        }
    };
    let code = match arg_str(args, "code") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("execute_code: {error}")),
    };
    if code.trim().is_empty() {
        return ToolOutcome::error("execute_code: code must not be empty");
    }
    if code.len() > 200_000 {
        return ToolOutcome::error("execute_code: code is too large (max 200000 bytes)");
    }
    let timeout = arg_i64(args, "timeoutSeconds").unwrap_or(30).clamp(1, 120) as u64;
    let max_bytes = arg_i64(args, "maxBytes")
        .unwrap_or(16_000)
        .clamp(256, 200_000) as usize;
    let cwd = canonical(&runtime.workspace);

    let (executable, extension) = if language == "python" {
        let Some(python) = find_executable_in(&executable_search_dirs(), &["python3"]) else {
            return ToolOutcome::error(missing_runtime_error("python3"));
        };
        (python, "py")
    } else {
        let Some(node) = find_executable_in(&executable_search_dirs(), &["node"]) else {
            return ToolOutcome::error(missing_runtime_error("node"));
        };
        (node, "js")
    };

    let temp_root = cwd
        .join(".vibecoder")
        .join(".tmp")
        .join(format!("execute-code-{}", uuid::Uuid::new_v4()));
    let script_path = temp_root.join(format!("script.{extension}"));
    if let Err(error) = fs::create_dir_all(&temp_root).and_then(|_| fs::write(&script_path, code)) {
        return ToolOutcome::error(format!("execute_code: could not prepare script: {error}"));
    }

    // Same sandbox gate as tool_run_shell: seatbelt whenever the session is
    // sandboxed and Full access has not been granted.
    let use_seatbelt = runtime.sandbox_on && !runtime.full_access();
    let mut profile_path: Option<PathBuf> = None;
    let mut command = if use_seatbelt && cfg!(target_os = "macos") {
        if !Path::new("/usr/bin/sandbox-exec").exists() {
            let _ = fs::remove_dir_all(&temp_root);
            return ToolOutcome::error(
                "execute_code: sandbox-exec is missing; refusing to run unsandboxed code.",
            );
        }
        let mut roots: Vec<PathBuf> = vec![cwd.clone()];
        let mut temp_candidates: Vec<String> = vec![
            "/tmp".into(),
            "/private/tmp".into(),
            "/private/var/folders".into(),
        ];
        if let Some(tmpdir) = std::env::var_os("TMPDIR") {
            temp_candidates.push(tmpdir.to_string_lossy().to_string());
        }
        for raw in temp_candidates {
            let root = canonical(Path::new(&raw));
            if is_inside(&root, &cwd) {
                continue;
            }
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        let mut denied: Vec<PathBuf> = Vec::new();
        if let Some(main) = runtime.main_checkout.as_ref() {
            let main_n = canonical(main);
            if main_n != canonical(&runtime.workspace) {
                denied.push(main_n);
            }
        }
        let dir = runtime.store_dir.join("engine").join("sandbox");
        if let Err(error) = fs::create_dir_all(&dir) {
            let _ = fs::remove_dir_all(&temp_root);
            return ToolOutcome::error(format!(
                "execute_code: could not prepare sandbox profile: {error}"
            ));
        }
        let path = dir.join(format!("{}.sb", uuid::Uuid::new_v4()));
        if let Err(error) = fs::write(&path, seatbelt_profile(&roots, &denied)) {
            let _ = fs::remove_dir_all(&temp_root);
            return ToolOutcome::error(format!(
                "execute_code: could not write sandbox profile: {error}"
            ));
        }
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-f").arg(&path).arg(&executable).arg(&script_path);
        profile_path = Some(path);
        cmd
    } else {
        let mut cmd = Command::new(&executable);
        cmd.arg(&script_path);
        cmd
    };
    command.current_dir(&runtime.workspace);

    let bounded = run_bounded(command, timeout, Some(cancel)).await;
    if let Some(path) = profile_path {
        let _ = fs::remove_file(path);
    }
    let _ = fs::remove_dir_all(&temp_root);

    let mut combined = bounded.stdout.clone();
    if !bounded.stderr.is_empty() {
        combined.push_str("\n--- stderr ---\n");
        combined.push_str(&bounded.stderr);
    }
    let combined = output_budget::trim(&combined, max_bytes);
    let exit_code = bounded.exit_code;
    let header = format!(
        "execute_code {language} [seatbelt: {}] [exit {exit_code}]\n",
        if use_seatbelt && cfg!(target_os = "macos") {
            "on"
        } else {
            "off"
        }
    );
    ToolOutcome {
        content: format!("{header}{combined}"),
        is_error: bounded.timed_out || bounded.cancelled || exit_code != 0,
        shell_exit_code: Some(i64::from(exit_code)),
        ..ToolOutcome::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::harness;
    use serde_json::json;

    fn node_available() -> bool {
        find_executable_in(&executable_search_dirs(), &["node"]).is_some()
    }

    fn python_available() -> bool {
        find_executable_in(&executable_search_dirs(), &["python3"]).is_some()
    }

    #[tokio::test]
    async fn execute_code_runs_javascript_and_reports_exit_code() {
        if !node_available() {
            eprintln!("skipping: node is not available on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let token = CancellationToken::new();
        let outcome = tool_execute_code(
            &env.runtime,
            &json!({"language": "javascript", "code": "console.log('hello from js')"}),
            &token,
        )
        .await;
        assert!(!outcome.is_error, "content: {}", outcome.content);
        assert!(
            outcome
                .content
                .starts_with("execute_code javascript [seatbelt: off] [exit 0]"),
            "content: {}",
            outcome.content
        );
        assert!(outcome.content.contains("hello from js"));
        assert_eq!(outcome.shell_exit_code, Some(0));
    }

    #[tokio::test]
    async fn execute_code_runs_python_when_present() {
        if !python_available() {
            eprintln!("skipping: python3 is not available on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let token = CancellationToken::new();
        let outcome = tool_execute_code(
            &env.runtime,
            &json!({"language": "python", "code": "print('hello from py')"}),
            &token,
        )
        .await;
        assert!(!outcome.is_error, "content: {}", outcome.content);
        assert!(
            outcome
                .content
                .starts_with("execute_code python [seatbelt: off] [exit 0]"),
            "content: {}",
            outcome.content
        );
        assert!(outcome.content.contains("hello from py"));
    }

    #[tokio::test]
    async fn execute_code_reports_nonzero_exit_and_stderr() {
        if !node_available() {
            eprintln!("skipping: node is not available on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let token = CancellationToken::new();
        let outcome = tool_execute_code(
            &env.runtime,
            &json!({
                "language": "javascript",
                "code": "console.error('boom'); process.exit(3);"
            }),
            &token,
        )
        .await;
        assert!(outcome.is_error, "content: {}", outcome.content);
        assert!(
            outcome.content.contains("[exit 3]"),
            "content: {}",
            outcome.content
        );
        assert!(outcome.content.contains("boom"));
        assert!(outcome.content.contains("--- stderr ---"));
        assert_eq!(outcome.shell_exit_code, Some(3));
    }

    #[tokio::test]
    async fn execute_code_bounds_output_to_max_bytes() {
        if !node_available() {
            eprintln!("skipping: node is not available on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let token = CancellationToken::new();
        let outcome = tool_execute_code(
            &env.runtime,
            &json!({
                "language": "javascript",
                "code": "console.log('x'.repeat(6000));",
                "maxBytes": 600
            }),
            &token,
        )
        .await;
        assert!(!outcome.is_error, "content: {}", outcome.content);
        assert!(
            outcome.content.contains("output truncated"),
            "content: {}",
            outcome.content
        );
        // Header + trimmed body stays near the requested cap.
        assert!(
            outcome.content.len() < 600 + 200,
            "content len {} should stay near the 600-byte cap",
            outcome.content.len()
        );
    }

    #[tokio::test]
    async fn execute_code_rejects_unknown_language_empty_and_oversized_code() {
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let token = CancellationToken::new();

        let unknown = tool_execute_code(
            &env.runtime,
            &json!({"language": "ruby", "code": "puts 'hi'"}),
            &token,
        )
        .await;
        assert!(unknown.is_error);
        assert_eq!(
            unknown.content.trim(),
            "execute_code: language must be python or javascript"
        );

        let empty = tool_execute_code(
            &env.runtime,
            &json!({"language": "javascript", "code": "   "}),
            &token,
        )
        .await;
        assert!(empty.is_error);
        assert_eq!(empty.content.trim(), "execute_code: code must not be empty");

        let oversized = tool_execute_code(
            &env.runtime,
            &json!({"language": "javascript", "code": "x".repeat(200_001)}),
            &token,
        )
        .await;
        assert!(oversized.is_error);
        assert_eq!(
            oversized.content.trim(),
            "execute_code: code is too large (max 200000 bytes)"
        );
    }

    #[test]
    fn missing_runtime_errors_name_the_runtime() {
        assert_eq!(
            missing_runtime_error("node"),
            "execute_code: node was not found on this Mac."
        );
        assert_eq!(
            missing_runtime_error("python3"),
            "execute_code: python3 was not found on this Mac."
        );
        // The finder returns None when no search dir holds the executable.
        let nowhere = vec![PathBuf::from("/nonexistent-execute-code-dir")];
        assert!(find_executable_in(&nowhere, &["node", "python3"]).is_none());
    }
}
