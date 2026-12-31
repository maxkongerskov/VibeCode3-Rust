//! `project_diagnostics`: bounded project diagnostics in the open
//! project/worktree.
//!
//! Port of the sidecar's `ProjectDiagnostics.swift`: runs the project's own
//! fast check command (TypeScript `tsc --noEmit`, Python syntax compile, or
//! `swift build`), returns capped, project-relative file:line diagnostics with
//! an explicit truncation notice, and never escapes the project/worktree
//! root. The tsc line parser mirrors the one in
//! `crates/vibe-workspace/src/project.rs` (the harness must stay independent
//! of that crate, so the parser is ported here).

use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{json, Value};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::output_budget;
use crate::tools::{
    arg_i64, arg_opt_str, arg_string_array, executable_search_dirs, find_executable_in,
    run_bounded, ToolOutcome, ToolRuntime,
};

const DEFAULT_TIMEOUT: u64 = 20;
const MAX_TIMEOUT: u64 = 60;
const DEFAULT_MAX_DIAGNOSTICS: usize = 40;
const MAX_DIAGNOSTICS_LIMIT: usize = 100;
const DEFAULT_MAX_BYTES: usize = 12_000;
const MAX_BYTES_LIMIT: usize = 40_000;
const MAX_PYTHON_FILES: usize = 40;
const MAX_SCAN_PYTHON_FILES: usize = 5_000;
const SKIPPED_DIRECTORIES: &[&str] = &[
    ".git",
    "node_modules",
    ".build",
    ".vibecoder",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    "target",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Diagnostic {
    file: String,
    line: u32,
    column: Option<u32>,
    severity: String,
    code: Option<String>,
    message: String,
}

struct CheckOutcome {
    label: &'static str,
    command: String,
    exit_code: i32,
    timed_out: bool,
    cancelled: bool,
    diagnostics: Vec<Diagnostic>,
    raw_output: String,
    note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckKind {
    TypeScript,
    Python,
    Swift,
}

impl CheckKind {
    fn label(self) -> &'static str {
        match self {
            CheckKind::TypeScript => "typescript (tsc --noEmit)",
            CheckKind::Python => "python (syntax compile)",
            CheckKind::Swift => "swift (swift build)",
        }
    }

    fn command_label(self) -> &'static str {
        match self {
            CheckKind::TypeScript => "tsc --noEmit --pretty false --incremental false",
            CheckKind::Python => "python3 -B -c <syntax-check>",
            CheckKind::Swift => {
                "swift build --package-path . --scratch-path <temp> --disable-automatic-resolution"
            }
        }
    }
}

// ─────────────────────────── path helpers ──────────────────────────────────

/// Canonicalize through realpath so /var vs /private/var and symlinks agree
/// with the sandbox's view of the filesystem.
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

fn relative_path(path: &str, root: &str) -> String {
    let Some(stripped) = path.strip_prefix(root) else {
        return path.to_string();
    };
    let relative = stripped.trim_start_matches('/');
    if relative.is_empty() {
        ".".to_string()
    } else {
        relative.to_string()
    }
}

/// Normalize a diagnostic file path to project-relative form, mirroring the
/// Swift `normalizeFile`: relative paths keep their separators fixed, absolute
/// paths inside the root become relative, anything else is left as-is.
fn normalize_file(raw: &str, root: &Path) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return trimmed.replace('\\', "/");
    }
    let resolved = canonical(Path::new(trimmed));
    if is_inside(&resolved, root) {
        return relative_path(&resolved.to_string_lossy(), &root.to_string_lossy());
    }
    let standardized = crate::permissions::lexical_normalize(Path::new(trimmed));
    if is_inside(&standardized, root) {
        return relative_path(&standardized.to_string_lossy(), &root.to_string_lossy());
    }
    trimmed.to_string()
}

fn local_tsc(root: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("node_modules/.bin/tsc");
    let executable = fs::metadata(&bin)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false);
    executable.then_some(bin)
}

// ─────────────────────────── entry point ───────────────────────────────────

pub(crate) async fn tool_project_diagnostics(
    runtime: &ToolRuntime,
    args: &Value,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let root = canonical(&runtime.workspace);

    let raw_language = arg_opt_str(args, "language")
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    let requested: Option<CheckKind> = match raw_language.as_str() {
        "" | "auto" => None,
        "typescript" | "ts" | "tsc" => Some(CheckKind::TypeScript),
        "python" | "py" | "python3" => Some(CheckKind::Python),
        "swift" => Some(CheckKind::Swift),
        _ => {
            return ToolOutcome::error(format!(
                "project_diagnostics: unknown language '{raw_language}'. Use auto, typescript, python, or swift."
            ));
        }
    };

    let timeout = arg_i64(args, "timeoutSeconds")
        .unwrap_or(DEFAULT_TIMEOUT as i64)
        .clamp(1, MAX_TIMEOUT as i64) as u64;
    let max_diagnostics = arg_i64(args, "maxDiagnostics")
        .unwrap_or(DEFAULT_MAX_DIAGNOSTICS as i64)
        .clamp(1, MAX_DIAGNOSTICS_LIMIT as i64) as usize;
    let max_bytes = arg_i64(args, "maxBytes")
        .unwrap_or(DEFAULT_MAX_BYTES as i64)
        .clamp(256, MAX_BYTES_LIMIT as i64) as usize;

    let kinds = requested
        .map(|kind| vec![kind])
        .unwrap_or_else(|| auto_detected_kinds(&root));
    if kinds.is_empty() {
        return ToolOutcome::error(
            "project_diagnostics: no supported check found (need tsconfig.json + node_modules/.bin/tsc, .py files, or Package.swift in the project root).",
        );
    }

    let mut python_files: Vec<String> = Vec::new();
    let mut python_note: Option<String> = None;
    if kinds.contains(&CheckKind::Python) {
        let requested_files: Vec<String> = arg_string_array(args, "files")
            .into_iter()
            .map(|file| file.trim().to_string())
            .filter(|file| !file.is_empty())
            .collect();
        if !requested_files.is_empty() {
            match validate_requested_files(&requested_files, &root) {
                Err(error) => return ToolOutcome::error(format!("project_diagnostics: {error}")),
                Ok(files) => {
                    if files.len() > MAX_PYTHON_FILES {
                        python_files = files.iter().take(MAX_PYTHON_FILES).cloned().collect();
                        python_note = Some(format!(
                            "… [truncated: checked first {} of {} requested Python files] …",
                            python_files.len(),
                            files.len()
                        ));
                    } else {
                        python_files = files;
                    }
                }
            }
        } else {
            let discovered = discover_python_files(&root);
            python_files = discovered
                .files
                .iter()
                .take(MAX_PYTHON_FILES)
                .cloned()
                .collect();
            if discovered.total > MAX_PYTHON_FILES {
                python_note = Some(format!(
                    "… [truncated: checked first {} of {} Python files] …",
                    python_files.len(),
                    discovered.total
                ));
            }
        }
    }

    let mut sections: Vec<String> = Vec::new();
    let mut any_failure = false;
    for kind in &kinds {
        let outcome = run_check(
            *kind,
            &root,
            &python_files,
            python_note.as_deref(),
            timeout,
            cancel,
        )
        .await;
        any_failure =
            any_failure || outcome.exit_code != 0 || outcome.timed_out || outcome.cancelled;
        sections.push(format_outcome(&outcome, max_diagnostics, timeout));
    }
    let body = output_budget::trim(&sections.join("\n\n"), max_bytes);

    let mut outcome = ToolOutcome::ok(body);
    // Python diagnostics cover exactly the selected, bounded list. A green
    // section or truncated report cannot establish a project-wide pass.
    if kinds.as_slice() == [CheckKind::Python] {
        outcome.extras.insert(
            "diagnostics_files".into(),
            Value::Array(python_files.iter().map(|file| json!(file)).collect()).to_string(),
        );
    } else if kinds.as_slice() == [CheckKind::Swift] {
        outcome
            .extras
            .insert("diagnostics_project".into(), "swift".into());
    } else if kinds.as_slice() == [CheckKind::TypeScript] {
        outcome
            .extras
            .insert("diagnostics_project".into(), "typescript".into());
    }
    outcome.is_error = any_failure;
    outcome
}

fn auto_detected_kinds(root: &Path) -> Vec<CheckKind> {
    let has_tsconfig = root.join("tsconfig.json").is_file();
    if has_tsconfig && local_tsc(root).is_some() {
        return vec![CheckKind::TypeScript];
    }
    if root.join("Package.swift").is_file() {
        return vec![CheckKind::Swift];
    }
    if discover_python_files(root).total > 0 {
        return vec![CheckKind::Python];
    }
    if has_tsconfig {
        return vec![CheckKind::TypeScript];
    }
    Vec::new()
}

// ─────────────────────────── file selection ───────────────────────────────

fn validate_requested_files(raw_files: &[String], root: &Path) -> Result<Vec<String>, String> {
    let mut files: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for raw in raw_files {
        if raw.chars().count() > 500 {
            return Err("a file path is too long (max 500 characters).".into());
        }
        if raw.contains('\0') {
            return Err("a file path contains a NUL byte.".into());
        }
        let resolved = canonical(&crate::permissions::resolve_path(raw, root));
        if !is_inside(&resolved, root) {
            return Err(format!(
                "path '{raw}' is outside the project/worktree root; refusing to check it."
            ));
        }
        let Ok(metadata) = fs::metadata(&resolved) else {
            return Err(format!("file '{raw}' does not exist inside the project."));
        };
        if !metadata.is_file() {
            return Err(format!("file '{raw}' does not exist inside the project."));
        }
        if !seen.insert(resolved.clone()) {
            continue;
        }
        files.push(relative_path(
            &resolved.to_string_lossy(),
            &root.to_string_lossy(),
        ));
    }
    Ok(files)
}

struct DiscoveredPythonFiles {
    files: Vec<String>,
    total: usize,
}

fn discover_python_files(root: &Path) -> DiscoveredPythonFiles {
    let mut found: Vec<String> = Vec::new();
    let mut total = 0usize;
    for entry in walkdir::WalkDir::new(root)
        .into_iter()
        // Mirror the Swift enumerator: hidden entries are skipped entirely
        // and the known build/dependency directories are pruned.
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            let hidden = name.starts_with('.');
            let skipped_dir =
                entry.file_type().is_dir() && SKIPPED_DIRECTORIES.contains(&name.as_ref());
            !hidden && !skipped_dir
        })
        .flatten()
    {
        if entry.file_type().is_symlink() || !entry.file_type().is_file() {
            continue;
        }
        if entry
            .path()
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            != Some("py".to_string())
        {
            continue;
        }
        let canonical_path = canonical(entry.path());
        if !is_inside(&canonical_path, root) {
            continue;
        }
        total += 1;
        if found.len() < MAX_SCAN_PYTHON_FILES {
            found.push(relative_path(
                &canonical_path.to_string_lossy(),
                &root.to_string_lossy(),
            ));
        }
    }
    found.sort();
    DiscoveredPythonFiles {
        files: found,
        total,
    }
}

// ─────────────────────────── checks ───────────────────────────────────────

async fn run_check(
    kind: CheckKind,
    root: &Path,
    python_files: &[String],
    python_note: Option<&str>,
    timeout: u64,
    cancel: &CancellationToken,
) -> CheckOutcome {
    match kind {
        CheckKind::TypeScript => run_typescript(root, timeout, cancel).await,
        CheckKind::Python => run_python(root, python_files, python_note, timeout, cancel).await,
        CheckKind::Swift => run_swift(root, timeout, cancel).await,
    }
}

fn combined(stdout: &str, stderr: &str) -> String {
    let mut out = stdout.to_string();
    if !stderr.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(stderr);
    }
    out
}

fn failure(label: &'static str, command: &str, message: &str) -> CheckOutcome {
    CheckOutcome {
        label,
        command: command.to_string(),
        exit_code: 1,
        timed_out: false,
        cancelled: false,
        diagnostics: Vec::new(),
        raw_output: message.to_string(),
        note: None,
    }
}

async fn run_typescript(root: &Path, timeout: u64, cancel: &CancellationToken) -> CheckOutcome {
    let label = CheckKind::TypeScript.label();
    let command = CheckKind::TypeScript.command_label();
    if !root.join("tsconfig.json").is_file() {
        return failure(
            label,
            command,
            "Error: tsconfig.json not found in the project root.",
        );
    }
    let Some(tsc) = local_tsc(root) else {
        return failure(
            label,
            command,
            "Error: TypeScript is not installed in this project (node_modules/.bin/tsc).",
        );
    };
    let mut invocation = Command::new(&tsc);
    invocation
        .args(["--noEmit", "--pretty", "false", "--incremental", "false"])
        .current_dir(root);
    let bounded = run_bounded(invocation, timeout, Some(cancel)).await;
    let raw = combined(&bounded.stdout, &bounded.stderr);
    CheckOutcome {
        label,
        command: command.to_string(),
        exit_code: bounded.exit_code,
        timed_out: bounded.timed_out,
        cancelled: bounded.cancelled,
        diagnostics: parse_tsc(&raw, root),
        raw_output: raw,
        note: None,
    }
}

const PYTHON_SYNTAX_SCRIPT: &str = r#"
import sys
bad = 0
for path in sys.argv[1:]:
    try:
        with open(path, "rb") as handle:
            source = handle.read()
        compile(source, path, "exec")
    except SyntaxError as error:
        bad += 1
        line = error.lineno or 1
        column = error.offset or 1
        print("%s:%d:%d: error: %s" % (path, line, column, error.msg))
    except Exception as error:
        bad += 1
        print("%s:1:1: error: %s" % (path, error))
sys.exit(1 if bad else 0)
"#;

async fn run_python(
    root: &Path,
    files: &[String],
    note: Option<&str>,
    timeout: u64,
    cancel: &CancellationToken,
) -> CheckOutcome {
    let label = CheckKind::Python.label();
    let command = format!(
        "python3 -B -c <syntax-check> ({} file{})",
        files.len(),
        if files.len() == 1 { "" } else { "s" }
    );
    if files.is_empty() {
        return CheckOutcome {
            label,
            command,
            exit_code: 0,
            timed_out: false,
            cancelled: false,
            diagnostics: Vec::new(),
            raw_output: "No Python files found in the project.".to_string(),
            note: note.map(str::to_string),
        };
    }
    let Some(python) = find_executable_in(&executable_search_dirs(), &["python3"]) else {
        return failure(label, &command, "Error: python3 was not found on this Mac.");
    };
    let mut invocation = Command::new(&python);
    invocation
        .arg("-B")
        .arg("-c")
        .arg(PYTHON_SYNTAX_SCRIPT)
        .args(files)
        .current_dir(root);
    let bounded = run_bounded(invocation, timeout, Some(cancel)).await;
    let raw = combined(&bounded.stdout, &bounded.stderr);
    CheckOutcome {
        label,
        command,
        exit_code: bounded.exit_code,
        timed_out: bounded.timed_out,
        cancelled: bounded.cancelled,
        diagnostics: parse_python(&raw, root),
        raw_output: raw,
        note: note.map(str::to_string),
    }
}

async fn run_swift(root: &Path, timeout: u64, cancel: &CancellationToken) -> CheckOutcome {
    let label = CheckKind::Swift.label();
    let command = CheckKind::Swift.command_label();
    if !root.join("Package.swift").is_file() {
        return failure(
            label,
            command,
            "Error: Package.swift not found in the project root.",
        );
    }
    let Some(swift) = find_executable_in(&executable_search_dirs(), &["swift"]) else {
        return failure(label, command, "Error: swift was not found on this Mac.");
    };
    let temp_root = root
        .join(".vibecoder")
        .join(".tmp")
        .join(format!("diagnostics-{}", uuid::Uuid::new_v4()));
    let scratch = temp_root.join("scratch");
    let cache = temp_root.join("cache");
    if fs::create_dir_all(&scratch).is_err() || fs::create_dir_all(&cache).is_err() {
        return failure(
            label,
            command,
            "Error: could not prepare a temporary Swift scratch directory.",
        );
    }
    let mut invocation = Command::new(&swift);
    invocation
        .arg("build")
        .arg("--package-path")
        .arg(root)
        .arg("--scratch-path")
        .arg(&scratch)
        .arg("--cache-path")
        .arg(&cache)
        .arg("--disable-automatic-resolution")
        .arg("--disable-dependency-cache")
        .current_dir(root);
    let bounded = run_bounded(invocation, timeout, Some(cancel)).await;
    let _ = fs::remove_dir_all(&temp_root);
    let raw = combined(&bounded.stdout, &bounded.stderr);
    CheckOutcome {
        label,
        command: command.to_string(),
        exit_code: bounded.exit_code,
        timed_out: bounded.timed_out,
        cancelled: bounded.cancelled,
        diagnostics: parse_swift(&raw, root),
        raw_output: raw,
        note: None,
    }
}

// ─────────────────────────── parsing ──────────────────────────────────────

/// Parse tsc output. Handles both the default `file(line,col): error TSx: msg`
/// shape and the `--pretty false`-adjacent `file:line:col - error TSx: msg`
/// shape, deduplicating identical diagnostics. Mirrors the parser in
/// `crates/vibe-workspace/src/project.rs` (kept independent of that crate).
fn parse_tsc(output: &str, root: &Path) -> Vec<Diagnostic> {
    let patterns = [
        Regex::new(r"^(.+?)\((\d+),(\d+)\):\s+(error|warning|info)\s+(TS\d+):\s+(.*)$").unwrap(),
        Regex::new(r"^(.+?):(\d+):(\d+)\s*-\s*(error|warning|info)\s+(TS\d+):\s+(.*)$").unwrap(),
    ];
    parse_with(&patterns, output, root, true)
}

fn parse_python(output: &str, root: &Path) -> Vec<Diagnostic> {
    let patterns = [Regex::new(r"^(.+?):(\d+):(\d+):\s+(error|warning|info):\s+(.*)$").unwrap()];
    parse_with(&patterns, output, root, false)
}

fn parse_swift(output: &str, root: &Path) -> Vec<Diagnostic> {
    let patterns = [Regex::new(r"^(.+?):(\d+):(\d+):\s+(error|warning):\s+(.*)$").unwrap()];
    parse_with(&patterns, output, root, false)
}

fn parse_with(patterns: &[Regex], output: &str, root: &Path, with_code: bool) -> Vec<Diagnostic> {
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for raw_line in output.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(captures) = patterns.iter().find_map(|regex| regex.captures(line)) else {
            continue;
        };
        let file = normalize_file(&captures[1], root);
        let line_no = captures[2].parse::<u32>().unwrap_or(1);
        let column = captures[3].parse::<u32>().ok();
        let severity = captures[4].to_string();
        let code = if with_code {
            Some(captures[5].to_string())
        } else {
            None
        };
        let message = captures
            .get(6)
            .map(|group| group.as_str().trim().to_string())
            .unwrap_or_default();
        let key = format!(
            "{file}:{line_no}:{}:{severity}:{message}",
            column.unwrap_or(0)
        );
        if seen.insert(key) {
            diagnostics.push(Diagnostic {
                file,
                line: line_no,
                column,
                severity,
                code,
                message,
            });
        }
    }
    diagnostics
}

// ─────────────────────────── formatting ───────────────────────────────────

fn format_diagnostic(diagnostic: &Diagnostic) -> String {
    let mut location = format!("{}:{}", diagnostic.file, diagnostic.line);
    if let Some(column) = diagnostic.column {
        location.push_str(&format!(":{column}"));
    }
    let code = diagnostic
        .code
        .as_ref()
        .map(|code| format!(" {code}"))
        .unwrap_or_default();
    format!(
        "{location}: {}{code}: {}",
        diagnostic.severity, diagnostic.message
    )
}

fn format_outcome(outcome: &CheckOutcome, max_diagnostics: usize, timeout: u64) -> String {
    let mut header = format!(
        "project_diagnostics [{}]\n$ {}\n[exit {}]",
        outcome.label, outcome.command, outcome.exit_code
    );
    if outcome.timed_out {
        header.push_str(&format!(" [timed out after {timeout}s]"));
    }
    if outcome.cancelled {
        header.push_str(" [cancelled]");
    }
    let mut lines = vec![header];

    if !outcome.diagnostics.is_empty() {
        let shown: Vec<String> = outcome
            .diagnostics
            .iter()
            .take(max_diagnostics)
            .map(format_diagnostic)
            .collect();
        lines.extend(shown);
        if outcome.diagnostics.len() > max_diagnostics {
            lines.push(format!(
                "… [diagnostics truncated: showing {max_diagnostics} of {} problems; fix these and re-run, or raise maxDiagnostics] …",
                outcome.diagnostics.len()
            ));
        }
        if let Some(note) = outcome.note.as_deref().filter(|note| !note.is_empty()) {
            lines.push(note.to_string());
        }
    } else {
        let raw = outcome.raw_output.trim();
        if !raw.is_empty() {
            lines.push(raw.to_string());
            if let Some(note) = outcome.note.as_deref().filter(|note| !note.is_empty()) {
                lines.push(note.to_string());
            }
        } else if let Some(note) = outcome.note.as_deref().filter(|note| !note.is_empty()) {
            lines.push(note.to_string());
        } else if outcome.exit_code == 0 {
            lines.push("No diagnostics.".to_string());
        } else {
            lines.push(format!("Check failed with exit {}.", outcome.exit_code));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::harness;
    use serde_json::json;
    use std::io::Write;

    fn make_executable_script(path: &Path, body: &str) {
        let mut file = fs::File::create(path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn typescript_check_parses_tsc_style_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("tsconfig.json"), "{}\n").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/broken.ts"), "const x: number = 'nope'\n").unwrap();
        fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
        // Fake local tsc: prints a tsc-style error line and exits 1.
        make_executable_script(
            &root.join("node_modules/.bin/tsc"),
            "#!/bin/sh\n\
             echo \"src/broken.ts(2,7): error TS2322: Type 'string' is not assignable to type 'number'.\"\n\
             exit 1\n",
        );

        let env = harness(root);
        let token = CancellationToken::new();
        let outcome =
            tool_project_diagnostics(&env.runtime, &json!({"language": "auto"}), &token).await;
        assert!(outcome.is_error, "exit 1 must be an error result");
        assert!(
            outcome
                .content
                .contains("project_diagnostics [typescript (tsc --noEmit)]"),
            "content: {}",
            outcome.content
        );
        assert!(
            outcome
                .content
                .contains("$ tsc --noEmit --pretty false --incremental false"),
            "content: {}",
            outcome.content
        );
        assert!(
            outcome.content.contains("[exit 1]"),
            "content: {}",
            outcome.content
        );
        assert!(
            outcome.content.contains(
                "src/broken.ts:2:7: error TS2322: Type 'string' is not assignable to type 'number'."
            ),
            "content: {}",
            outcome.content
        );
        assert_eq!(
            outcome
                .extras
                .get("diagnostics_project")
                .map(String::as_str),
            Some("typescript")
        );
    }

    #[tokio::test]
    async fn typescript_without_local_tsc_reports_missing_toolchain() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // tsconfig present, but no node_modules → auto-detect falls back to
        // the typescript check, which must fail honestly.
        fs::write(root.join("tsconfig.json"), "{}\n").unwrap();

        let env = harness(root);
        let token = CancellationToken::new();
        let outcome = tool_project_diagnostics(&env.runtime, &json!({}), &token).await;
        assert!(outcome.is_error, "content: {}", outcome.content);
        assert!(
            outcome.content.contains(
                "Error: TypeScript is not installed in this project (node_modules/.bin/tsc)."
            ),
            "content: {}",
            outcome.content
        );
        assert!(
            outcome.content.contains("[exit 1]"),
            "content: {}",
            outcome.content
        );
    }

    #[tokio::test]
    async fn no_supported_check_is_an_explicit_error() {
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let token = CancellationToken::new();
        let outcome = tool_project_diagnostics(&env.runtime, &json!({}), &token).await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content.trim(),
            "project_diagnostics: no supported check found (need tsconfig.json + node_modules/.bin/tsc, .py files, or Package.swift in the project root)."
        );

        let unknown =
            tool_project_diagnostics(&env.runtime, &json!({"language": "fortran"}), &token).await;
        assert!(unknown.is_error);
        assert!(unknown
            .content
            .starts_with("project_diagnostics: unknown language 'fortran'."));
    }

    #[tokio::test]
    async fn python_check_reports_syntax_errors_with_files_extra() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("bad.py"), "def f(:\n    pass\n").unwrap();
        fs::write(root.join("good.py"), "x = 1\n").unwrap();

        let env = harness(root);
        let token = CancellationToken::new();
        let outcome =
            tool_project_diagnostics(&env.runtime, &json!({"language": "python"}), &token).await;
        if !find_executable_in(&executable_search_dirs(), &["python3"]).is_some() {
            // Missing toolchain on this machine → explicit error, never a
            // fake pass.
            assert!(outcome.is_error);
            assert!(outcome
                .content
                .contains("python3 was not found on this Mac."));
            return;
        }
        assert!(outcome.is_error, "content: {}", outcome.content);
        assert!(
            outcome
                .content
                .contains("project_diagnostics [python (syntax compile)]"),
            "content: {}",
            outcome.content
        );
        // The exact Python message text varies by interpreter version; pin
        // the structured shape instead: file:line:col: error: <message>.
        assert!(
            outcome.content.contains("bad.py:1:"),
            "content: {}",
            outcome.content
        );
        assert!(
            outcome.content.contains(": error: "),
            "content: {}",
            outcome.content
        );
        // good.py is clean: no diagnostic for it.
        assert!(
            !outcome.content.contains("good.py:1"),
            "content: {}",
            outcome.content
        );
        let files = outcome
            .extras
            .get("diagnostics_files")
            .expect("diagnostics_files extra for python checks");
        assert!(files.contains("bad.py"), "files extra: {files}");
        assert!(files.contains("good.py"), "files extra: {files}");
    }

    #[tokio::test]
    async fn python_check_refuses_files_outside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let token = CancellationToken::new();
        let outcome = tool_project_diagnostics(
            &env.runtime,
            &json!({"language": "python", "files": ["../../outside.py"]}),
            &token,
        )
        .await;
        assert!(outcome.is_error);
        assert!(
            outcome
                .content
                .contains("is outside the project/worktree root; refusing to check it."),
            "content: {}",
            outcome.content
        );
    }

    #[tokio::test]
    async fn python_check_reports_requested_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let token = CancellationToken::new();
        let outcome = tool_project_diagnostics(
            &env.runtime,
            &json!({"language": "python", "files": ["nope.py"]}),
            &token,
        )
        .await;
        assert!(outcome.is_error);
        assert!(
            outcome
                .content
                .contains("file 'nope.py' does not exist inside the project."),
            "content: {}",
            outcome.content
        );
    }

    #[test]
    fn tsc_parser_handles_both_output_shapes_and_dedupes() {
        let root = Path::new("/tmp/project-diagnostics-parser-fixture");
        let output = "src/a.ts(3,11): error TS2339: Property 'x' does not exist.\n\
                      src/b.ts:5:1 - error TS7006: Parameter implicitly has an 'any' type.\n\
                      src/a.ts(3,11): error TS2339: Property 'x' does not exist.\n\
                      unrelated noise line\n";
        let diagnostics = parse_tsc(output, root);
        assert_eq!(diagnostics.len(), 2, "dedupe + noise filtering failed");
        assert_eq!(diagnostics[0].file, "src/a.ts");
        assert_eq!(diagnostics[0].line, 3);
        assert_eq!(diagnostics[0].column, Some(11));
        assert_eq!(diagnostics[0].severity, "error");
        assert_eq!(diagnostics[0].code.as_deref(), Some("TS2339"));
        assert_eq!(diagnostics[0].message, "Property 'x' does not exist.");
        assert_eq!(diagnostics[1].code.as_deref(), Some("TS7006"));
        // Non-matching lines are ignored entirely.
        assert!(parse_tsc(
            "/abs/root missing stays as-is",
            Path::new("/nonexistent-root")
        )
        .is_empty());
    }

    #[test]
    fn parser_normalizes_absolute_paths_to_project_relative() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        let line = format!(
            "{}/src/a.ts(9,4): warning TS6133: 'x' is declared but never used.",
            root.to_string_lossy()
        );
        let diagnostics = parse_tsc(&line, &root);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].file, "src/a.ts",
            "file: {}",
            diagnostics[0].file
        );
        assert_eq!(diagnostics[0].severity, "warning");
        assert_eq!(diagnostics[0].code.as_deref(), Some("TS6133"));
        let text = format_diagnostic(&diagnostics[0]);
        assert_eq!(
            text,
            "src/a.ts:9:4: warning TS6133: 'x' is declared but never used."
        );
    }

    #[test]
    fn python_and_swift_parsers_match_file_line_col_severity() {
        let root = Path::new("/tmp/project-diagnostics-parser-fixture");
        let parsed = parse_python("app/models.py:12:5: error: invalid syntax\n", root);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].file, "app/models.py");
        assert_eq!(parsed[0].line, 12);
        assert_eq!(parsed[0].column, Some(5));
        assert_eq!(parsed[0].severity, "error");
        assert_eq!(parsed[0].code, None);

        let swift = parse_swift(
            "Sources/App/main.swift:7:3: error: cannot find 'x' in scope\n",
            root,
        );
        assert_eq!(swift.len(), 1);
        assert_eq!(swift[0].severity, "error");
        // Swift parser ignores info lines (only error|warning).
        let info_only = parse_swift("Sources/App/main.swift:7:3: info: note here\n", root);
        assert!(info_only.is_empty());
    }
}
