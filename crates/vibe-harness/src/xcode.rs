//! `xcode_build` and `xcode_project_editor` — AgentCore's Xcode tools.
//!
//! Port of `AgentCore/Tools/Builtins/XcodeBuildTool.swift` and
//! `XcodeProjectEditorTool.swift`:
//!
//! | Rust                                     | Swift                                       |
//! |------------------------------------------|---------------------------------------------|
//! | [`tool_xcode_build`]                     | `XcodeBuildTool` (six sub-actions)          |
//! | [`XcodeLauncher`] / `run_xcodebuild`     | `runXcodebuild` (`/usr/bin/xcodebuild`,     |
//! |                                          | falling back to `/usr/bin/xcrun`)           |
//! | [`BuildLogCache`] + `BUILD_LOG_CACHE`    | `BuildLogCache.shared` (process-wide,       |
//! |                                          | NSLock-guarded)                             |
//! | `summarise_build` / `summarise_tests`    | `summariseBuild` / `summariseTestRun`       |
//! | `pretty_json_sorted`                     | `JSONSerialization` pretty + sortedKeys      |
//! | [`tool_xcode_project_editor`]            | `XcodeProjectEditorTool`                    |
//! | `add_file_action`                        | `addFile` (pbxproj section editing)         |
//! | `append_to_group` /                      | `appendToGroup` / `injectIntoChildrenList` / |
//! | `append_to_first_sources_phase`          | `appendToFirstSourcesBuildPhase`             |
//! | `find_xcodeproj` / `auto_find`           | `findXcodeproj` / `autoFind` / `shallowFind`|
//! | `infer_file_type` / `quote_pbx_path`     | `inferFileType` / `quotePbxPath`            |
//!
//! **macOS-only.** Both tools gate at execute time: `xcode_build` drives
//! `/usr/bin/xcodebuild` (ships with Xcode), and the project editor edits
//! `.xcodeproj` bundles that only Xcode consumes. On any other platform
//! every action returns an explicit error instead of failing opaquely.
//! A Mac without Xcode gets an explicit "xcodebuild not available" error
//! too (Swift's `ShellRunner` would surface a raw launch failure instead —
//! the Rust port fails earlier and clearer, per the harness contract).
//!
//! **Offer semantics (VibeCode2 parity).** AgentCore registers both tools
//! `.core` in the catalog; `ToolSchemaAssembler` hides `xcode_build` only
//! while Xcode MCP tools are live (`ChatLoop.xcodeMCPSupersededBuiltins`).
//! VibeCode2's sidecar always runs with `xcodeMCPLive: false`, so both are
//! offered in every agent-mode schema assembly — the Rust harness has no
//! XcodeMCPBridge (dropped by user decision, ARCHITECTURE §12 entry 17), so
//! the same always-offered behavior is the port.
//!
//! **Adaptations**, each falling back to the harness's shared plumbing
//! rather than re-inventing it:
//!
//! - Process execution goes through `tools::run_bounded` (the harness's
//!   `ShellRunner` port) with the Swift's exact per-action timeouts
//!   (build 240s, test 600s, clean 60s, list_schemes 30s, swift_check
//!   60s). One divergence: a timed-out run reports exit code 124 with the
//!   output discarded, where the Swift keeps the partial log drained
//!   before SIGTERM — the shared `run_shell`/`project_diagnostics`
//!   convention. Cancellation still reports 130 like `ShellRunner`.
//! - `add_file` snapshots the `project.pbxproj` into the turn checkpoint
//!   (`CheckpointStore.snapshotToolNames` includes `xcode_project_editor`;
//!   Swift's central resolver snapshots the `file_path` argument, which
//!   the tool never mutates — the Rust harness snapshots the file the
//!   tool actually rewrites, matching every other mutating tool here).
//!   No diff-review card: the sidecar does not wrap this tool with the
//!   patch preview that `write_file`/`edit_file` get; approval is the
//!   generic Ask-mode card from the engine's permission gate.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::tools::{
    arg_opt_str, arg_str, confined_write, run_bounded, BoundedOutput, ToolOutcome, ToolRuntime,
};

use crate::permissions::{lexical_normalize, resolve_path};

/// Swift `XcodeBuildTool.outputCap`.
const OUTPUT_CAP: usize = 16_000;

/// The `xcodebuild` executable preference (Swift `runXcodebuild`):
/// `/usr/bin/xcodebuild` directly when present, else through
/// `/usr/bin/xcrun xcodebuild`.
#[derive(Debug, Clone)]
pub(crate) enum XcodeLauncher {
    Direct(PathBuf),
    ViaXcrun(PathBuf),
    Missing,
}

impl XcodeLauncher {
    pub(crate) fn resolve() -> Self {
        if Path::new("/usr/bin/xcodebuild").exists() {
            Self::Direct(PathBuf::from("/usr/bin/xcodebuild"))
        } else if Path::new("/usr/bin/xcrun").exists() {
            Self::ViaXcrun(PathBuf::from("/usr/bin/xcrun"))
        } else {
            Self::Missing
        }
    }
}

/// `/usr/bin/xcrun` when present (Swift's `swift_check` path).
pub(crate) fn resolve_xcrun() -> Option<PathBuf> {
    if Path::new("/usr/bin/xcrun").exists() {
        Some(PathBuf::from("/usr/bin/xcrun"))
    } else {
        None
    }
}

const XCODE_BUILD_MACOS_ONLY: &str = "Error: xcode_build is only available on macOS — it drives `/usr/bin/xcodebuild`, which ships with Xcode.";
const XCODE_EDITOR_MACOS_ONLY: &str = "Error: xcode_project_editor is only available on macOS — `.xcodeproj` bundles belong to Xcode on macOS.";
const XCODEBUILD_MISSING: &str = "Error: `xcodebuild` is not available — neither /usr/bin/xcodebuild nor /usr/bin/xcrun exists on this system. Install Xcode (or run `xcode-select --install`) and try again.";
const XCRUN_MISSING: &str = "Error: `xcrun` is not available at /usr/bin/xcrun — swift_check needs it to run `swiftc -typecheck`. Install Xcode's command line tools and try again.";

// ─────────────────────────────── xcode_build ───────────────────────────────

/// Dispatcher entry for `xcode_build` — resolves the real executables and
/// the process-wide log cache. Tests inject a mock launcher, a mock `xcrun`
/// and a fresh cache through [`execute_xcode_build`] instead.
pub(crate) async fn tool_xcode_build(
    runtime: &ToolRuntime,
    args: &Value,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let launcher = XcodeLauncher::resolve();
    let xcrun = resolve_xcrun();
    execute_xcode_build(
        runtime,
        args,
        &launcher,
        xcrun.as_deref(),
        &BUILD_LOG_CACHE,
        cancel,
    )
    .await
}

/// Process-wide port of Swift `BuildLogCache.shared`.
pub(crate) static BUILD_LOG_CACHE: Mutex<BuildLogCache> = Mutex::new(BuildLogCache::empty());

/// Port of Swift `BuildLogCache`: the raw output of the most recent
/// build/test, plus when it ran, so `get_log` can replay it after the
/// summarised result.
pub(crate) struct BuildLogCache {
    log: String,
    timestamp: Option<Instant>,
}

/// Swift's initial log text — what `get_log` returns before any build.
const NO_BUILD_LOG: &str =
    "(no build has run in this session yet — run `xcode_build` with action=build first)";

impl BuildLogCache {
    pub(crate) const fn empty() -> Self {
        Self {
            log: String::new(),
            timestamp: None,
        }
    }

    pub(crate) fn store(&mut self, output: &str) {
        self.log = output.to_string();
        self.timestamp = Some(Instant::now());
    }

    /// `(log, timestamp)` like Swift `snapshot()`. Before the first build
    /// the Swift cache holds `NO_BUILD_LOG` with a nil timestamp; the Rust
    /// equivalent returns the default text with `None`.
    pub(crate) fn snapshot(&self) -> (String, Option<Instant>) {
        match self.timestamp {
            Some(timestamp) => (self.log.clone(), Some(timestamp)),
            None => (NO_BUILD_LOG.to_string(), None),
        }
    }
}

pub(crate) async fn execute_xcode_build(
    runtime: &ToolRuntime,
    args: &Value,
    launcher: &XcodeLauncher,
    xcrun: Option<&Path>,
    log_cache: &Mutex<BuildLogCache>,
    cancel: &CancellationToken,
) -> ToolOutcome {
    if !cfg!(target_os = "macos") {
        return ToolOutcome::error(XCODE_BUILD_MACOS_ONLY);
    }
    let action = match arg_str(args, "action") {
        Ok(value) => value.to_lowercase(),
        Err(error) => return ToolOutcome::error(format!("xcode_build: {error}")),
    };
    match action.as_str() {
        "build" => build_action(runtime, args, launcher, log_cache, cancel).await,
        "test" => test_action(runtime, args, launcher, log_cache, cancel).await,
        "clean" => clean_action(runtime, args, launcher, cancel).await,
        "list_schemes" => list_schemes_action(runtime, args, launcher, cancel).await,
        "get_log" => get_log_action(args, log_cache),
        "swift_check" => swift_check_action(runtime, args, xcrun, cancel).await,
        _ => ToolOutcome::error(format!(
            "Unknown action '{action}'. Use build, test, clean, list_schemes, get_log, or swift_check."
        )),
    }
}

/// Swift `resolveDir`: empty/absent → the working directory; absolute → as
/// is; anything else joined under the working directory. (Like the Swift,
/// only leading-`/` paths skip the join — `~`-prefixed paths are treated
/// as relative literals here.)
fn resolve_dir(raw: Option<&str>, working_directory: &Path) -> String {
    match raw.map(str::trim).filter(|p| !p.is_empty()) {
        None => working_directory.to_string_lossy().into_owned(),
        Some(p) if p.starts_with('/') => p.to_string(),
        Some(p) => working_directory.join(p).to_string_lossy().into_owned(),
    }
}

/// Swift `shallowFind`: first directory entry ending in `.{ext}`.
fn shallow_find(ext: &str, dir: &str) -> Option<String> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(&format!(".{ext}")) {
            return Some(format!("{dir}/{name}"));
        }
    }
    None
}

/// Swift `autoFind`: shallow pass, then one level into each subdirectory —
/// covers projects at the root and the `~/Projects/MyApp/MyApp.xcodeproj`
/// layout. Workspace wins over project (caller's order).
fn auto_find(ext: &str, dir: &str) -> Option<String> {
    if let Some(found) = shallow_find(ext, dir) {
        return Some(found);
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let sub_path = entry.path();
        if sub_path.is_dir() {
            if let Some(found) = shallow_find(ext, &sub_path.to_string_lossy()) {
                return Some(found);
            }
        }
    }
    None
}

/// Swift `combinedOutput`: stdout, stderr, or both joined by a newline.
fn combined_output(result: &BoundedOutput) -> String {
    if result.stderr.is_empty() {
        return result.stdout.clone();
    }
    if result.stdout.is_empty() {
        return result.stderr.clone();
    }
    format!("{}\n{}", result.stdout, result.stderr)
}

/// Swift `truncate`: byte-budget check, character-count cut, and the
/// `[…truncated]` marker.
fn truncate_to_cap(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let cut: String = text.chars().take(max_bytes).collect();
    format!("{cut}\n[…truncated]")
}

/// Launch `xcodebuild` (Swift `runXcodebuild`) with the harness's shared
/// bounded runner. `None` = neither executable exists — the explicit
/// missing-toolkit error the Swift surfaces as an opaque launch failure.
async fn run_xcodebuild(
    launcher: &XcodeLauncher,
    args: &[String],
    working_directory: Option<&str>,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Option<BoundedOutput> {
    let mut command = match launcher {
        XcodeLauncher::Direct(exe) => {
            let mut command = Command::new(exe);
            command.args(args);
            command
        }
        XcodeLauncher::ViaXcrun(exe) => {
            let mut command = Command::new(exe);
            command.arg("xcodebuild").args(args);
            command
        }
        XcodeLauncher::Missing => return None,
    };
    if let Some(dir) = working_directory {
        command.current_dir(dir);
    }
    Some(run_bounded(command, timeout_secs, Some(cancel)).await)
}

/// The `-workspace`/`-project` prefix shared by build/test/clean (Swift's
/// inline `autoFind` blocks). Workspace preferred over project.
fn locate_project_args(dir: &str) -> Result<Vec<String>, ToolOutcome> {
    if let Some(workspace) = auto_find("xcworkspace", dir) {
        return Ok(vec!["-workspace".to_string(), workspace]);
    }
    if let Some(project) = auto_find("xcodeproj", dir) {
        return Ok(vec!["-project".to_string(), project]);
    }
    Err(ToolOutcome::error(format!(
        "Error: no .xcodeproj or .xcworkspace found in {dir}."
    )))
}

fn non_empty_arg(args: &Value, key: &str) -> Option<String> {
    arg_opt_str(args, key)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

async fn build_action(
    runtime: &ToolRuntime,
    args: &Value,
    launcher: &XcodeLauncher,
    log_cache: &Mutex<BuildLogCache>,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let dir = resolve_dir(arg_opt_str(args, "project_path"), &runtime.workspace);
    let mut argv = match locate_project_args(&dir) {
        Ok(argv) => argv,
        Err(missing) => return missing,
    };
    if let Some(scheme) = non_empty_arg(args, "scheme") {
        argv.extend(["-scheme".to_string(), scheme]);
    }
    if let Some(configuration) = non_empty_arg(args, "configuration") {
        argv.extend(["-configuration".to_string(), configuration]);
    }
    argv.push("build".to_string());

    let Some(result) = run_xcodebuild(launcher, &argv, Some(&dir), 240, cancel).await else {
        return ToolOutcome::error(XCODEBUILD_MISSING);
    };
    let combined = combined_output(&result);
    log_cache.lock().unwrap().store(&combined);
    let succeeded = result.exit_code == 0;
    let mut outcome = ToolOutcome {
        content: summarise_build(&combined, succeeded),
        is_error: !succeeded,
        ..ToolOutcome::default()
    };
    outcome.extras.insert("xcode_action".into(), "build".into());
    outcome.extras.insert("xcode_directory".into(), dir);
    outcome
        .extras
        .insert("xcode_exit_code".into(), result.exit_code.to_string());
    outcome
}

async fn test_action(
    runtime: &ToolRuntime,
    args: &Value,
    launcher: &XcodeLauncher,
    log_cache: &Mutex<BuildLogCache>,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let dir = resolve_dir(arg_opt_str(args, "project_path"), &runtime.workspace);
    let mut argv = match locate_project_args(&dir) {
        Ok(argv) => argv,
        Err(missing) => return missing,
    };
    if let Some(scheme) = non_empty_arg(args, "scheme") {
        argv.extend(["-scheme".to_string(), scheme]);
    }
    argv.extend(["-destination".to_string(), "platform=macOS".to_string()]);
    argv.push("test".to_string());
    if let Some(filter) = non_empty_arg(args, "filter") {
        argv.push(format!("-only-testing:{filter}"));
    }

    let Some(result) = run_xcodebuild(launcher, &argv, Some(&dir), 600, cancel).await else {
        return ToolOutcome::error(XCODEBUILD_MISSING);
    };
    let combined = combined_output(&result);
    log_cache.lock().unwrap().store(&combined);
    let summary = summarise_tests(&combined);
    // Swift's isError: nonzero exit OR a `Failed: N` line surviving into
    // the summary (a failed test case alone does NOT flag the result).
    let has_failures = FAILED_COLON_RE.is_match(&summary);
    let mut outcome = ToolOutcome {
        content: summary,
        is_error: result.exit_code != 0 || has_failures,
        ..ToolOutcome::default()
    };
    outcome.extras.insert("xcode_action".into(), "test".into());
    outcome.extras.insert("xcode_directory".into(), dir);
    outcome
        .extras
        .insert("xcode_exit_code".into(), result.exit_code.to_string());
    outcome.extras.insert(
        "xcode_filter".into(),
        arg_opt_str(args, "filter").unwrap_or("").to_string(),
    );
    outcome
}

async fn clean_action(
    runtime: &ToolRuntime,
    args: &Value,
    launcher: &XcodeLauncher,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let dir = resolve_dir(arg_opt_str(args, "project_path"), &runtime.workspace);
    let mut argv = match locate_project_args(&dir) {
        Ok(argv) => argv,
        Err(missing) => return missing,
    };
    if let Some(scheme) = non_empty_arg(args, "scheme") {
        argv.extend(["-scheme".to_string(), scheme]);
    }
    argv.push("clean".to_string());

    let Some(result) = run_xcodebuild(launcher, &argv, Some(&dir), 60, cancel).await else {
        return ToolOutcome::error(XCODEBUILD_MISSING);
    };
    if result.exit_code == 0 {
        return ToolOutcome::ok("xcodebuild clean OK.");
    }
    ToolOutcome::error(format!(
        "xcodebuild clean failed:\n{}",
        truncate_to_cap(&combined_output(&result), OUTPUT_CAP)
    ))
}

async fn list_schemes_action(
    runtime: &ToolRuntime,
    args: &Value,
    launcher: &XcodeLauncher,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let dir = resolve_dir(arg_opt_str(args, "project_path"), &runtime.workspace);
    let argv = vec!["-list".to_string(), "-json".to_string()];
    let Some(result) = run_xcodebuild(launcher, &argv, Some(&dir), 30, cancel).await else {
        return ToolOutcome::error(XCODEBUILD_MISSING);
    };
    if result.exit_code != 0 {
        // Swift concatenates stderr then stdout.
        return ToolOutcome::error(format!(
            "Error listing schemes:\n{}{}",
            result.stderr, result.stdout
        ));
    }
    match serde_json::from_str::<Value>(&result.stdout) {
        Ok(parsed) => ToolOutcome::ok(pretty_json_sorted(&parsed)),
        Err(_) => ToolOutcome::ok(result.stdout),
    }
}

fn get_log_action(args: &Value, log_cache: &Mutex<BuildLogCache>) -> ToolOutcome {
    let (log, timestamp) = log_cache.lock().unwrap().snapshot();
    let header = match timestamp {
        Some(instant) => format!("[Last build: {}s ago]\n\n", instant.elapsed().as_secs()),
        None => String::new(),
    };
    let mut body = log;
    if let Some(n) = crate::tools::arg_i64(args, "tail_lines").filter(|n| *n > 0) {
        let lines: Vec<&str> = body.split('\n').collect();
        let start = lines.len().saturating_sub(n as usize);
        body = lines[start..].join("\n");
    }
    if body.len() > OUTPUT_CAP {
        body = format!(
            "{}\n\n[…truncated by output cap, pass `tail_lines` to scope.]",
            truncate_to_cap(&body, OUTPUT_CAP)
        );
    }
    ToolOutcome::ok(format!("{header}{body}"))
}

async fn swift_check_action(
    runtime: &ToolRuntime,
    args: &Value,
    xcrun: Option<&Path>,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let Some(file) = non_empty_arg(args, "file") else {
        return ToolOutcome::error("Error: `file` is required for swift_check.");
    };
    let path = resolve_path(&file, &runtime.workspace);
    let path_text = path.to_string_lossy().into_owned();
    if !path.exists() {
        return ToolOutcome::error(format!("Error: file not found at {path_text}."));
    }
    let Some(xcrun) = xcrun else {
        return ToolOutcome::error(XCRUN_MISSING);
    };
    let mut command = Command::new(xcrun);
    command.arg("swiftc").arg("-typecheck").arg(&path_text);
    let result = run_bounded(command, 60, Some(cancel)).await;
    let combined = combined_output(&result).trim().to_string();
    if combined.is_empty() {
        return ToolOutcome::ok(format!("swift_check passed: {path_text} — no diagnostics."));
    }
    let mut errors = 0;
    let mut warnings = 0;
    for line in combined.split('\n') {
        if line.contains(": error:") {
            errors += 1;
        } else if line.contains(": warning:") {
            warnings += 1;
        }
    }
    let header = format!(
        "swift_check {path_text} — {} error{}, {} warning{}",
        errors,
        if errors == 1 { "" } else { "s" },
        warnings,
        if warnings == 1 { "" } else { "s" },
    );
    let body = truncate_to_cap(&combined, OUTPUT_CAP);
    ToolOutcome {
        content: format!("{header}\n\n{body}"),
        is_error: errors > 0,
        ..ToolOutcome::default()
    }
}

// ─────────────────────────── build/test summaries ───────────────────────────

/// `Test Case 'x' passed` / `failed` line matchers (Swift's `range(of:)`
/// regular-expression searches, applied to whitespace-trimmed lines).
static TEST_CASE_PASSED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Test Case '.*' passed").unwrap());
static TEST_CASE_FAILED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Test Case '.*' failed").unwrap());
static FAILED_COLON_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Failed:\s*[1-9]").unwrap());

fn trim_swift_whitespace(line: &str) -> &str {
    // Swift .whitespaces = space + tab only.
    line.trim_matches(|c| c == ' ' || c == '\t')
}

fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// Port of Swift `summariseBuild`. Quirk preserved verbatim: a
/// `** BUILD SUCCEEDED **` line is collected as an "error" line, so a
/// clean successful build reports `(1 error, 0 warnings)` — exactly what
/// the Swift does on real xcodebuild output.
fn summarise_build(output: &str, succeeded: bool) -> String {
    let mut error_lines: Vec<&str> = Vec::new();
    let mut warning_lines: Vec<&str> = Vec::new();
    for line in output.split('\n') {
        let trimmed = trim_swift_whitespace(line);
        if trimmed.contains(": error:")
            || trimmed.starts_with("error:")
            || trimmed.starts_with("** BUILD FAILED **")
        {
            error_lines.push(trimmed);
        } else if trimmed.contains(": warning:") {
            warning_lines.push(trimmed);
        } else if trimmed.starts_with("** BUILD SUCCEEDED **") {
            error_lines.push(trimmed);
        }
    }
    let header = if succeeded && !error_lines.iter().any(|l| l.contains("FAILED")) {
        "Build SUCCEEDED."
    } else {
        "Build FAILED."
    };
    let header = format!(
        "{header} ({} error{}, {} warning{})",
        error_lines.len(),
        plural(error_lines.len()),
        warning_lines.len(),
        plural(warning_lines.len())
    );
    let mut body = String::new();
    if !error_lines.is_empty() {
        body.push_str("\n\n## Errors\n");
        body.push_str(
            &error_lines
                .iter()
                .take(40)
                .copied()
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if !warning_lines.is_empty() {
        body.push_str("\n\n## Warnings (first 20)\n");
        body.push_str(
            &warning_lines
                .iter()
                .take(20)
                .copied()
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if error_lines.is_empty() && warning_lines.is_empty() && !succeeded {
        let lines: Vec<&str> = output.split('\n').collect();
        let start = lines.len().saturating_sub(40);
        body.push_str("\n\n## Raw output (tail)\n");
        body.push_str(&lines[start..].join("\n"));
    }
    truncate_to_cap(&format!("{header}{body}"), OUTPUT_CAP)
}

/// Port of Swift `summariseTestRun`.
fn summarise_tests(output: &str) -> String {
    let mut passed = 0;
    let mut failed = 0;
    let mut failures: Vec<&str> = Vec::new();
    for line in output.split('\n') {
        let trimmed = trim_swift_whitespace(line);
        if TEST_CASE_PASSED_RE.is_match(trimmed) {
            passed += 1;
        } else if TEST_CASE_FAILED_RE.is_match(trimmed) {
            failed += 1;
            failures.push(trimmed);
        } else if trimmed.contains(": error:") && trimmed.to_lowercase().contains("test") {
            failures.push(trimmed);
        }
    }
    let header = if failed == 0 && passed > 0 {
        format!("Tests PASSED — {passed} test{}.", plural(passed))
    } else if failed > 0 {
        format!("Tests FAILED — {passed} passed, {failed} failed.")
    } else {
        "No tests detected. Output (tail) follows.".to_string()
    };
    let mut body = String::new();
    if !failures.is_empty() {
        body.push_str("\n\n## Failures\n");
        body.push_str(
            &failures
                .iter()
                .take(30)
                .copied()
                .collect::<Vec<_>>()
                .join("\n"),
        );
    } else if passed == 0 {
        let lines: Vec<&str> = output.split('\n').collect();
        let start = lines.len().saturating_sub(30);
        body.push_str("\n\n## Output (tail)\n");
        body.push_str(&lines[start..].join("\n"));
    }
    truncate_to_cap(&format!("{header}{body}"), OUTPUT_CAP)
}

/// Byte-for-byte port of `JSONSerialization` with
/// `[.prettyPrinted, .sortedKeys]`: two-space indent, `"key" : value`
/// spacing, sorted keys, and the Foundation empty-container shape
/// (`{\n\n}` / `[\n\n]` at the container's indent).
fn pretty_json_sorted(value: &Value) -> String {
    fn render(value: &Value, indent: usize) -> String {
        let pad = "  ".repeat(indent);
        let pad_inner = "  ".repeat(indent + 1);
        match value {
            Value::Null => "null".to_string(),
            Value::Bool(flag) => flag.to_string(),
            Value::Number(number) => number.to_string(),
            Value::String(text) => serde_json::to_string(text).unwrap_or_default(),
            Value::Array(items) => {
                let body = items
                    .iter()
                    .map(|item| format!("{pad_inner}{}", render(item, indent + 1)))
                    .collect::<Vec<_>>()
                    .join(",\n");
                format!("[\n{body}\n{pad}]")
            }
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let body = keys
                    .iter()
                    .map(|key| {
                        format!(
                            "{pad_inner}{} : {}",
                            serde_json::to_string(key).unwrap_or_default(),
                            render(&map[*key], indent + 1)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(",\n");
                format!("{{\n{body}\n{pad}}}")
            }
        }
    }
    render(value, 0)
}

// ─────────────────────────── xcode_project_editor ───────────────────────────

pub(crate) async fn tool_xcode_project_editor(
    runtime: &ToolRuntime,
    args: &Value,
    _cancel: &CancellationToken,
) -> ToolOutcome {
    if !cfg!(target_os = "macos") {
        return ToolOutcome::error(XCODE_EDITOR_MACOS_ONLY);
    }
    let action = match arg_str(args, "action") {
        Ok(value) => value.to_lowercase(),
        Err(error) => return ToolOutcome::error(format!("xcode_project_editor: {error}")),
    };
    match action.as_str() {
        "add_file" => add_file_action(runtime, args).await,
        "find_xcodeproj" => find_xcodeproj_action(runtime, args),
        _ => ToolOutcome::error(format!(
            "Unknown action '{action}'. Use add_file or find_xcodeproj."
        )),
    }
}

/// Swift `findXcodeproj`: first `.xcodeproj` entry of the directory
/// listing (shallow only — no recursion, unlike `auto_find`).
fn find_xcodeproj(dir: &str) -> Option<String> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".xcodeproj") {
            return Some(format!("{dir}/{name}"));
        }
    }
    None
}

fn find_xcodeproj_action(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let base_dir = resolve_dir(arg_opt_str(args, "project_path"), &runtime.workspace);
    match find_xcodeproj(&base_dir) {
        Some(dir) => ToolOutcome::ok(dir),
        // Swift: not an error — the content is the parenthesised note.
        None => ToolOutcome::ok(format!("(no .xcodeproj found in {base_dir})")),
    }
}

/// Swift `(p as NSString).deletingLastPathComponent`.
fn deleting_last_component(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(position) => path[..position].to_string(),
        None => String::new(),
    }
}

/// NSString `standardizingPath` approximation: tilde expansion then lexical
/// normalization (`..`/`.` removal). No symlink resolution — the Swift
/// doesn't resolve symlinks here either.
fn standardizing_path(path: &str) -> String {
    let expanded = if path == "~" {
        std::env::var("HOME").unwrap_or_default()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("{}/{rest}", std::env::var("HOME").unwrap_or_default())
    } else {
        path.to_string()
    };
    lexical_normalize(Path::new(&expanded))
        .to_string_lossy()
        .into_owned()
}

/// Swift `makeRelativePath`: `f` under `b/` → the remainder; equal → `f`;
/// otherwise `None`.
fn make_relative_path(file: &str, base: &str) -> Option<String> {
    let file = standardizing_path(file);
    let base = standardizing_path(base);
    if let Some(rest) = file.strip_prefix(&format!("{base}/")) {
        return Some(rest.to_string());
    }
    if file == base {
        return Some(file);
    }
    None
}

/// Swift `generateXcodeUUID`: 24 uppercase hex characters.
fn generate_xcode_uuid() -> String {
    let raw = uuid::Uuid::new_v4().simple().to_string();
    raw[..24].to_uppercase()
}

/// Swift `inferFileType` → `(lastKnownFileType, isCompilable)`.
fn infer_file_type(name: &str) -> (&'static str, bool) {
    let ext = Path::new(name)
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "swift" => ("sourcecode.swift", true),
        "m" => ("sourcecode.c.objc", true),
        "mm" => ("sourcecode.cpp.objcpp", true),
        "c" => ("sourcecode.c.c", true),
        "cpp" | "cc" | "cxx" => ("sourcecode.cpp.cpp", true),
        "h" => ("sourcecode.c.h", false),
        "hpp" | "hh" => ("sourcecode.cpp.h", false),
        "plist" => ("text.plist.xml", false),
        "json" => ("text.json", false),
        "xib" => ("file.xib", false),
        "storyboard" => ("file.storyboard", false),
        "xcassets" => ("folder.assetcatalog", false),
        "md" => ("net.daringfireball.markdown", false),
        _ => ("text", false),
    }
}

/// Swift `quotePbxPath`: OpenStep tokens with only alphanumerics and
/// `. _ / -` go unquoted; anything else is backslash-escaped and quoted.
fn quote_pbx_path(path: &str) -> String {
    let unquoted_ok = !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'));
    if unquoted_ok {
        return path.to_string();
    }
    let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Swift `insertBefore`: `line\n` spliced immediately before the first
/// occurrence of `marker`.
fn insert_before(source: &str, marker: &str, line: &str) -> Option<String> {
    let position = source.find(marker)?;
    let mut out = String::with_capacity(source.len() + line.len() + 1);
    out.push_str(&source[..position]);
    out.push_str(line);
    out.push('\n');
    out.push_str(&source[position..]);
    Some(out)
}

static PBX_GROUP_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"isa = PBXGroup;[\s\S]*?\}").unwrap());
static PBX_SOURCES_PHASE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"isa = PBXSourcesBuildPhase;[\s\S]*?\}").unwrap());

/// Swift `appendToGroup` → `(updated source, chosen group name)`.
/// Prefers the group whose block matches the file's parent path
/// components (closest first); falls back to the first group with a
/// `children = (` list.
fn append_to_group(source: &str, candidates: &[String], entry: &str) -> Option<(String, String)> {
    let matches: Vec<std::ops::Range<usize>> = PBX_GROUP_BLOCK_RE
        .find_iter(source)
        .map(|m| m.range())
        .collect();
    for candidate in candidates.iter().filter(|c| !c.is_empty()) {
        for block_range in &matches {
            let block = &source[block_range.clone()];
            if block.contains(&format!("path = {candidate};"))
                || block.contains(&format!("path = \"{candidate}\";"))
            {
                if let Some(updated) = inject_into_list(source, block_range, "children = (", entry)
                {
                    return Some((updated, candidate.clone()));
                }
            }
        }
    }
    for block_range in &matches {
        let block = &source[block_range.clone()];
        if block.contains("children = (") {
            if let Some(updated) = inject_into_list(source, block_range, "children = (", entry) {
                return Some((updated, "(main group / fallback)".to_string()));
            }
        }
    }
    None
}

/// Swift `appendToFirstSourcesBuildPhase` → updated source.
fn append_to_first_sources_phase(source: &str, entry: &str) -> Option<String> {
    let block_range = PBX_SOURCES_PHASE_RE.find(source)?.range();
    let block = &source[block_range.clone()];
    if !block.contains("files = (") {
        return None;
    }
    inject_into_list(source, &block_range, "files = (", entry)
}

/// Swift `injectIntoChildrenList`: find `open`, find the next `);` after
/// it, and replace that `);` with `entry\n\t\t\t);`.
fn inject_into_list(
    source: &str,
    block_range: &std::ops::Range<usize>,
    open_marker: &str,
    entry: &str,
) -> Option<String> {
    let block = &source[block_range.clone()];
    let open = block.find(open_marker)?;
    let after_open = open + open_marker.len();
    let close = after_open + block[after_open..].find(");")?;
    let mut new_block = block.to_string();
    new_block.replace_range(close..close + 2, &format!("{entry}\n\t\t\t);"));
    let mut out = source.to_string();
    out.replace_range(block_range.clone(), &new_block);
    Some(out)
}

/// Swift's atomic `write(toFile:atomically:)`: temp file in the same
/// directory, then rename over the target.
fn atomic_write(path: &Path, content: &str) -> std::io::Result<()> {
    let temp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        uuid::Uuid::new_v4().simple()
    ));
    fs::write(&temp, content)?;
    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

async fn add_file_action(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let base = runtime.workspace.clone();
    let Some(file_path) = non_empty_arg(args, "file_path") else {
        return ToolOutcome::error("Error: `file_path` is required for add_file.");
    };
    let resolved_file = resolve_path(&file_path, &base);
    let resolved_file_text = resolved_file.to_string_lossy().into_owned();
    if !resolved_file.exists() {
        return ToolOutcome::error(format!(
            "Error: file does not exist at {resolved_file_text}. Create it with write_file before adding it to the project."
        ));
    }
    let file_name = resolved_file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| resolved_file_text.clone());

    let base_dir = resolve_dir(arg_opt_str(args, "project_path"), &base);
    let Some(xcodeproj_dir) = find_xcodeproj(&base_dir) else {
        return ToolOutcome::error(format!(
            "Error: no .xcodeproj found in {base_dir}. Pass project_path explicitly if the project lives elsewhere."
        ));
    };
    let pbxproj_path = format!("{xcodeproj_dir}/project.pbxproj");
    let original = match fs::read_to_string(&pbxproj_path) {
        Ok(text) => text,
        Err(_) => return ToolOutcome::error(format!("Error: cannot read {pbxproj_path}.")),
    };
    let mut pbxproj = original.clone();

    if pbxproj.contains(&format!("/* {file_name} */")) {
        return ToolOutcome::error(format!(
            "Error: a reference to {file_name} already exists in the project. Refusing to add a duplicate."
        ));
    }

    let build_file_uuid = generate_xcode_uuid();
    let file_ref_uuid = generate_xcode_uuid();
    let (file_type, is_compilable) = infer_file_type(&file_name);

    let project_dir = deleting_last_component(&xcodeproj_dir);
    let rel_path =
        make_relative_path(&resolved_file_text, &project_dir).unwrap_or_else(|| file_name.clone());

    if is_compilable {
        let build_line = format!(
            "\t\t{build_file_uuid} /* {file_name} in Sources */ = {{isa = PBXBuildFile; fileRef = {file_ref_uuid} /* {file_name} */; }};"
        );
        pbxproj = match insert_before(&pbxproj, "/* End PBXBuildFile section */", &build_line) {
            Some(updated) => updated,
            None => {
                return ToolOutcome::error(
                    "Error: could not find the PBXBuildFile section in pbxproj.",
                )
            }
        };
    }

    let ref_line = format!(
        "\t\t{file_ref_uuid} /* {file_name} */ = {{isa = PBXFileReference; lastKnownFileType = {file_type}; path = {}; sourceTree = \"<group>\"; }};",
        quote_pbx_path(&rel_path)
    );
    pbxproj = match insert_before(&pbxproj, "/* End PBXFileReference section */", &ref_line) {
        Some(updated) => updated,
        None => {
            return ToolOutcome::error(
                "Error: could not find the PBXFileReference section in pbxproj.",
            )
        }
    };

    let mut candidates: Vec<String> = deleting_last_component(&rel_path)
        .split('/')
        .filter(|component| !component.is_empty())
        .map(str::to_string)
        .collect();
    candidates.reverse();
    let group_child_entry = format!("\t\t\t\t{file_ref_uuid} /* {file_name} */,");
    let Some((updated, chosen_group)) = append_to_group(&pbxproj, &candidates, &group_child_entry)
    else {
        return ToolOutcome::error(
            "Error: could not find a PBXGroup to add the file reference to.",
        );
    };
    pbxproj = updated;

    if is_compilable {
        let build_phase_entry = format!("\t\t\t\t{build_file_uuid} /* {file_name} in Sources */,");
        pbxproj = match append_to_first_sources_phase(&pbxproj, &build_phase_entry) {
            Some(updated) => updated,
            None => {
                return ToolOutcome::error(
                    "Error: could not find a PBXSourcesBuildPhase to add the build file to.",
                )
            }
        };
    }

    // Harness confinement for the discovered write target (Swift's
    // PathConfinement covers the same ground through the argument paths:
    // `file_path` and `project_path`).
    if let Err(error) = confined_write(runtime, &pbxproj_path, Path::new(&pbxproj_path)) {
        return ToolOutcome::error(format!("xcode_project_editor: {error}"));
    }
    // Turn checkpoint: snapshot the pbxproj pre-state (the registry does
    // this centrally in AgentCore; every mutating Rust tool does it inline).
    // T13: a failed capture refuses the mutation (Swift parity —
    // ToolRegistry "Checkpoint persistence failed before mutation … No
    // changes were made.").
    if !runtime
        .checkpoints
        .capture_before(&runtime.turn_id, Path::new(&pbxproj_path))
    {
        return ToolOutcome::error(format!(
            "xcode_project_editor: checkpoint persistence failed before mutation: the pre-mutation snapshot of {pbxproj_path} could not be saved. No changes were made."
        ));
    }
    if let Err(error) = atomic_write(Path::new(&pbxproj_path), &pbxproj) {
        return ToolOutcome::error(format!("Error writing pbxproj: {error}"));
    }

    let target = match arg_opt_str(args, "target_name") {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => "(first compilable target)".to_string(),
    };
    let build_file_part = if is_compilable {
        format!(", buildFileUUID={build_file_uuid}")
    } else {
        String::new()
    };
    let mutated_rel = make_relative_path(&pbxproj_path, &base.to_string_lossy())
        .unwrap_or_else(|| pbxproj_path.clone());
    let mut outcome = ToolOutcome::ok(format!(
        "Added {file_name} to {xcodeproj_dir}. group={chosen_group}, target={target}, fileRefUUID={file_ref_uuid}{build_file_part} — run xcodebuild to verify the file compiles. If the group looks wrong in Xcode's navigator, you can drag it manually."
    ));
    outcome.mutated_paths.push(mutated_rel);
    outcome
}

// ───────────────────────────────── tests ─────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::{authorize, PolicyInput, ToolPermissionKind};
    use crate::tools::all_registered_schemas;
    use crate::tools::{execute_tool, test_support, tool_catalog, tool_category, tool_schemas};
    use std::io::Write;
    use vibe_protocol::ExecutionMode;

    const MINIMAL_PBXPROJ: &str = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	objectVersion = 56;
	objects = {

/* Begin PBXBuildFile section */
		AAAAAAAAAAAAAAAAAAAAAAAA /* main.swift in Sources */ = {isa = PBXBuildFile; fileRef = BBBBBBBBBBBBBBBBBBBBBBBB /* main.swift */; };
/* End PBXBuildFile section */

/* Begin PBXFileReference section */
		BBBBBBBBBBBBBBBBBBBBBBBB /* main.swift */ = {isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = main.swift; sourceTree = "<group>"; };
/* End PBXFileReference section */

/* Begin PBXGroup section */
		CCCCCCCCCCCCCCCCCCCCCCCC = {
			isa = PBXGroup;
			children = (
				BBBBBBBBBBBBBBBBBBBBBBBB /* main.swift */,
			);
			path = Root;
			sourceTree = "<group>";
		};
		EEEEEEEEEEEEEEEEEEEEEEEE = {
			isa = PBXGroup;
			children = (
				CCCCCCCCCCCCCCCCCCCCCCCC /* Root */,
			);
			sourceTree = "<group>";
		};
/* End PBXGroup section */

/* Begin PBXSourcesBuildPhase section */
		DDDDDDDDDDDDDDDDDDDDDDDD /* Sources */ = {
			isa = PBXSourcesBuildPhase;
			buildActionMask = 2147483647;
			files = (
				AAAAAAAAAAAAAAAAAAAAAAAA /* main.swift in Sources */,
			);
			runOnlyForDeploymentPostprocessing = 0;
		};
/* End PBXSourcesBuildPhase section */
	};
	rootObject = FFFFFFFFFFFFFFFFFFFFFFFF;
}
"#;

    /// A scratch .xcodeproj workspace: `<root>/Fake.xcodeproj/project.pbxproj`.
    fn xcodeproj_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let pbxproj_dir = dir.path().join("Fake.xcodeproj");
        fs::create_dir_all(&pbxproj_dir).unwrap();
        fs::write(pbxproj_dir.join("project.pbxproj"), MINIMAL_PBXPROJ).unwrap();
        dir
    }

    /// Executable mock script. `body` is shell lines appended to `#!/bin/sh`.
    fn mock_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        let mut file = fs::File::create(&path).unwrap();
        write!(file, "#!/bin/sh\n{body}\n").unwrap();
        drop(file);
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A mock xcodebuild that records `pwd -P` plus one argv entry per
    /// line into `record`, then emits `output` lines and exits `exit`.
    fn recording_mock(dir: &Path, record: &Path, output: &str, exit: i32) -> PathBuf {
        let record = record.display().to_string();
        let body = format!(
            "pwd -P >> '{record}'\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{record}'; done\n{output}\nexit {exit}"
        );
        mock_script(dir, "mock-xcodebuild", &body)
    }

    fn fresh_cache() -> Mutex<BuildLogCache> {
        Mutex::new(BuildLogCache::empty())
    }

    fn build_outcome<'a>(
        runtime: &'a ToolRuntime,
        args: &'a Value,
        launcher: &'a XcodeLauncher,
        cache: &'a Mutex<BuildLogCache>,
        cancel: &'a CancellationToken,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolOutcome> + Send + 'a>> {
        Box::pin(execute_xcode_build(
            runtime, args, launcher, None, cache, cancel,
        ))
    }

    // ── xcode_build: argument construction ──────────────────────────────

    #[tokio::test]
    async fn xcode_build_constructs_exact_build_arguments_and_summarises() {
        let dir = xcodeproj_workspace();
        let record = dir.path().join("argv.txt");
        let mock = recording_mock(dir.path(), &record, "echo 'CompileSwift normal'", 0);
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();

        let args: Value = serde_json::json!({
            "action": "build",
            "scheme": "FakeScheme",
            "configuration": "Release"
        });
        let launcher = XcodeLauncher::Direct(mock);
        let outcome = build_outcome(&env.runtime, &args, &launcher, &fresh_cache(), &cancel).await;

        assert!(!outcome.is_error, "{}", outcome.content);
        // Quirk parity: the `** BUILD SUCCEEDED **` line the mock omits —
        // but a marker line counts as an error line in the Swift summary.
        // This mock emits none, so 0 errors/0 warnings.
        assert!(outcome
            .content
            .starts_with("Build SUCCEEDED. (0 errors, 0 warnings)"));
        // Exact argv: -project auto-located, scheme, configuration, build.
        let workspace = dir.path().to_string_lossy().into_owned();
        let expected = format!(
            "{}\n-project\n{workspace}/Fake.xcodeproj\n-scheme\nFakeScheme\n-configuration\nRelease\nbuild\n",
            fs::canonicalize(dir.path()).unwrap().to_string_lossy()
        );
        assert_eq!(fs::read_to_string(&record).unwrap(), expected);
        assert_eq!(
            outcome.extras.get("xcode_action").map(String::as_str),
            Some("build")
        );
        assert_eq!(
            outcome.extras.get("xcode_directory").map(String::as_str),
            Some(workspace.as_str())
        );
        assert_eq!(
            outcome.extras.get("xcode_exit_code").map(String::as_str),
            Some("0")
        );
    }

    #[tokio::test]
    async fn xcode_build_success_marker_counts_as_error_line_swift_quirk() {
        let dir = xcodeproj_workspace();
        let mock = recording_mock(
            dir.path(),
            &dir.path().join("argv.txt"),
            "echo '** BUILD SUCCEEDED **'",
            0,
        );
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "build"});
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error);
        // The Swift collects `** BUILD SUCCEEDED **` into errorLines, so a
        // clean build reports one "error" — ported verbatim.
        assert_eq!(
            outcome.content,
            "Build SUCCEEDED. (1 error, 0 warnings)\n\n## Errors\n** BUILD SUCCEEDED **"
        );
    }

    #[tokio::test]
    async fn xcode_build_failure_summary_lists_errors_and_warnings() {
        let dir = xcodeproj_workspace();
        let mock = recording_mock(
            dir.path(),
            &dir.path().join("argv.txt"),
            "echo '/tmp/Fake/main.swift:12:3: error: use of undeclared identifier x'\n\
             echo '/tmp/Fake/main.swift:12:3: error: cannot find type'\n\
             echo '/tmp/Fake/other.swift:1:1: warning: unused variable'\n\
             echo '** BUILD FAILED **'",
            1,
        );
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "build"});
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert!(outcome
            .content
            .starts_with("Build FAILED. (3 errors, 1 warning)"));
        assert!(outcome.content.contains("## Errors"));
        assert!(outcome.content.contains("use of undeclared identifier x"));
        assert!(outcome.content.contains(
            "## Warnings (first 20)\n/tmp/Fake/other.swift:1:1: warning: unused variable"
        ));
        assert_eq!(
            outcome.extras.get("xcode_exit_code").map(String::as_str),
            Some("1")
        );
    }

    #[tokio::test]
    async fn xcode_build_test_arguments_filter_and_summary() {
        let dir = xcodeproj_workspace();
        let record = dir.path().join("argv.txt");
        let mock = recording_mock(
            dir.path(),
            &record,
            "echo \"Test Case 'FakeTests.testOne' passed (0.1 seconds).\"\n\
             echo \"Test Case 'FakeTests.testTwo' failed (0.2 seconds).\"",
            0,
        );
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({
            "action": "test",
            "scheme": "FakeScheme",
            "filter": "FakeTests/testTwo"
        });
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        let workspace = dir.path().to_string_lossy().into_owned();
        let expected = format!(
            "{}\n-project\n{workspace}/Fake.xcodeproj\n-scheme\nFakeScheme\n-destination\nplatform=macOS\ntest\n-only-testing:FakeTests/testTwo\n",
            fs::canonicalize(dir.path()).unwrap().to_string_lossy()
        );
        assert_eq!(fs::read_to_string(&record).unwrap(), expected);
        // Exit 0 + failed cases but no `Failed: N` line: the Swift leaves
        // isError FALSE here — ported verbatim (exit code drives it).
        assert!(!outcome.is_error);
        assert!(outcome
            .content
            .starts_with("Tests FAILED — 1 passed, 1 failed."));
        assert!(outcome
            .content
            .contains("## Failures\nTest Case 'FakeTests.testTwo' failed (0.2 seconds)."));
        assert_eq!(
            outcome.extras.get("xcode_filter").map(String::as_str),
            Some("FakeTests/testTwo")
        );
    }

    #[tokio::test]
    async fn xcode_build_test_failed_colon_line_flags_error_despite_exit_zero() {
        let dir = xcodeproj_workspace();
        let mock = recording_mock(
            dir.path(),
            &dir.path().join("argv.txt"),
            "echo 'FakeTests: error: Failed: 3 tests did not pass'",
            0,
        );
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "test"});
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        // `Failed:\s*[1-9]` inside the summary flips isError even at exit 0.
        assert!(outcome.is_error);
        assert!(outcome
            .content
            .contains("FakeTests: error: Failed: 3 tests did not pass"));
    }

    #[tokio::test]
    async fn xcode_build_no_tests_detected_tail() {
        let dir = xcodeproj_workspace();
        let mock = recording_mock(
            dir.path(),
            &dir.path().join("argv.txt"),
            "echo 'Testing started'\necho 'nothing ran'",
            1,
        );
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "test"});
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert!(outcome
            .content
            .starts_with("No tests detected. Output (tail) follows."));
        assert!(outcome
            .content
            .contains("## Output (tail)\nTesting started\nnothing ran"));
    }

    #[tokio::test]
    async fn xcode_build_clean_ok_and_failure() {
        let dir = xcodeproj_workspace();
        let record = dir.path().join("argv.txt");
        let ok_mock = recording_mock(dir.path(), &record, "echo done", 0);
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "clean", "scheme": "S"});
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(ok_mock.clone()),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error);
        assert_eq!(outcome.content, "xcodebuild clean OK.");
        let workspace = dir.path().to_string_lossy().into_owned();
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            format!(
                "{}\n-project\n{workspace}/Fake.xcodeproj\n-scheme\nS\nclean\n",
                fs::canonicalize(dir.path()).unwrap().to_string_lossy()
            )
        );

        let failing = mock_script(
            dir.path(),
            "mock-clean-fail",
            "echo 'xcodebuild: error: clean failed' 1>&2\nexit 65",
        );
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(failing),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            "xcodebuild clean failed:\nxcodebuild: error: clean failed\n"
        );
    }

    #[tokio::test]
    async fn xcode_build_workspace_preferred_and_one_level_deep_discovery() {
        // Both containers at the root: the .xcworkspace wins.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("App.xcworkspace")).unwrap();
        let record = dir.path().join("argv.txt");
        let mock = recording_mock(dir.path(), &record, "true", 0);
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "clean"});
        build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        let contents = fs::read_to_string(&record).unwrap();
        assert!(contents.contains("-workspace"), "{contents}");
        assert!(contents.contains("/App.xcworkspace"), "{contents}");

        // Project one level down (workspace arg points at a clean root).
        let outer = tempfile::tempdir().unwrap();
        let nested = outer.path().join("MyApp");
        fs::create_dir_all(nested.join("MyApp.xcodeproj")).unwrap();
        let record2 = outer.path().join("argv2.txt");
        let mock2 = recording_mock(outer.path(), &record2, "true", 0);
        let env2 = test_support::harness(outer.path());
        let outcome = build_outcome(
            &env2.runtime,
            &args,
            &XcodeLauncher::Direct(mock2),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error);
        let contents = fs::read_to_string(&record2).unwrap();
        assert!(contents.contains("-project"), "{contents}");
        assert!(contents.contains("/MyApp/MyApp.xcodeproj"), "{contents}");
    }

    #[tokio::test]
    async fn xcode_build_without_project_reports_error() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "build"});
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(PathBuf::from("/usr/bin/xcodebuild")),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            format!(
                "Error: no .xcodeproj or .xcworkspace found in {}.",
                dir.path().to_string_lossy()
            )
        );
    }

    #[tokio::test]
    async fn xcode_build_list_schemes_pretty_prints_json_and_reports_failure() {
        let dir = tempfile::tempdir().unwrap();
        let json = r#"{"project":{"name":"MyProj"},"schemes":["App","Tests"],"empty":[]}"#;
        let mock = recording_mock(
            dir.path(),
            &dir.path().join("argv.txt"),
            &format!("printf '%s\\n' '{json}'"),
            0,
        );
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "list_schemes"});
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        // Foundation JSONSerialization [.prettyPrinted, .sortedKeys] shape:
        // two-space indent, `"key" : value`, sorted keys, Foundation's
        // empty-container form.
        assert_eq!(
            outcome.content,
            "{\n  \"empty\" : [\n\n  ],\n  \"project\" : {\n    \"name\" : \"MyProj\"\n  },\n  \"schemes\" : [\n    \"App\",\n    \"Tests\"\n  ]\n}"
        );

        // Non-JSON stdout falls back to the raw text.
        let raw_mock = mock_script(dir.path(), "mock-raw", "printf '%s\\n' 'not json at all'");
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(raw_mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error);
        assert_eq!(outcome.content, "not json at all\n");

        // Failure: stderr then stdout, exactly as the Swift concatenates.
        let fail_mock = mock_script(
            dir.path(),
            "mock-fail",
            "echo 'xcodebuild: error: no scheme' 1>&2\necho 'partial'\nexit 1",
        );
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(fail_mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            "Error listing schemes:\nxcodebuild: error: no scheme\npartial\n"
        );
    }

    #[tokio::test]
    async fn xcode_build_get_log_default_tail_and_cap() {
        let dir = xcodeproj_workspace();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "get_log"});
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Missing,
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error);
        // Before any build: the Swift default text, no timestamp header.
        assert_eq!(
            outcome.content,
            "(no build has run in this session yet — run `xcode_build` with action=build first)"
        );

        // Store a log via a build, then read it back with the header.
        let mock = recording_mock(
            dir.path(),
            &dir.path().join("argv.txt"),
            "echo 'line one'\necho 'line two'\necho 'line three'",
            0,
        );
        let build_args: Value = serde_json::json!({"action": "build"});
        let cache = fresh_cache();
        build_outcome(
            &env.runtime,
            &build_args,
            &XcodeLauncher::Direct(mock),
            &cache,
            &cancel,
        )
        .await;
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Missing,
            &cache,
            &cancel,
        )
        .await;
        // Header then the stored log verbatim. The elapsed counter is
        // "0s" in practice; allow 1s of scheduler jitter on loaded CI.
        let header_end = outcome.content.find("\n\n").unwrap();
        let header = &outcome.content[..header_end];
        assert!(
            header == "[Last build: 0s ago]" || header == "[Last build: 1s ago]",
            "unexpected header: {header}"
        );
        assert_eq!(
            &outcome.content[header_end..],
            "\n\nline one\nline two\nline three\n"
        );

        // tail_lines keeps only the last N components (Swift splits on
        // "\n", so the trailing empty component after the final newline
        // counts — suffix(2) of [one, two, three, ""] is [three, ""]).
        let tail_args: Value = serde_json::json!({"action": "get_log", "tail_lines": 2});
        let outcome = build_outcome(
            &env.runtime,
            &tail_args,
            &XcodeLauncher::Missing,
            &cache,
            &cancel,
        )
        .await;
        let (header, body) = outcome.content.split_once("\n\n").unwrap();
        assert!(
            header == "[Last build: 0s ago]" || header == "[Last build: 1s ago]",
            "unexpected header: {header}"
        );
        assert_eq!(body, "line three\n");

        // Over-cap log gets the truncation suffix.
        let long_line = "x".repeat(20_000);
        cache.lock().unwrap().store(&long_line);
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Missing,
            &cache,
            &cancel,
        )
        .await;
        assert!(outcome
            .content
            .ends_with("\n\n[…truncated by output cap, pass `tail_lines` to scope.]"));
    }

    #[tokio::test]
    async fn xcode_build_swift_check_paths_diagnostics_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Snippet.swift"), "let x = 1\n").unwrap();
        let record = dir.path().join("xcrun-argv.txt");
        let xcrun_mock = mock_script(
            dir.path(),
            "mock-xcrun",
            &format!(
                "for a in \"$@\"; do printf '%s\\n' \"$a\" >> '{}'; done\n\
                 echo '/tmp/Fake/Snippet.swift:1:5: error: cannot find foo in scope'\n\
                 echo '/tmp/Fake/Snippet.swift:2:1: warning: unused result'",
                record.display()
            ),
        );
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "swift_check", "file": "Snippet.swift"});
        let resolved = env.runtime.workspace.join("Snippet.swift");
        let outcome = execute_xcode_build(
            &env.runtime,
            &args,
            &XcodeLauncher::Missing,
            Some(&xcrun_mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            format!(
                "swift_check {} — 1 error, 1 warning\n\n/tmp/Fake/Snippet.swift:1:5: error: cannot find foo in scope\n/tmp/Fake/Snippet.swift:2:1: warning: unused result",
                resolved.to_string_lossy()
            )
        );
        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            format!("swiftc\n-typecheck\n{}\n", resolved.to_string_lossy())
        );

        // Clean typecheck: no output → the passed text.
        let quiet = mock_script(dir.path(), "mock-xcrun-quiet", "true");
        let outcome = execute_xcode_build(
            &env.runtime,
            &args,
            &XcodeLauncher::Missing,
            Some(&quiet),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error);
        assert_eq!(
            outcome.content,
            format!(
                "swift_check passed: {} — no diagnostics.",
                resolved.to_string_lossy()
            )
        );

        // Missing file / missing argument / missing xcrun.
        let missing_file: Value =
            serde_json::json!({"action": "swift_check", "file": "Nope.swift"});
        let outcome = execute_xcode_build(
            &env.runtime,
            &missing_file,
            &XcodeLauncher::Missing,
            Some(&quiet),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            format!(
                "Error: file not found at {}.",
                env.runtime.workspace.join("Nope.swift").to_string_lossy()
            )
        );
        let no_file: Value = serde_json::json!({"action": "swift_check"});
        let outcome = execute_xcode_build(
            &env.runtime,
            &no_file,
            &XcodeLauncher::Missing,
            Some(&quiet),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert_eq!(
            outcome.content,
            "Error: `file` is required for swift_check."
        );
        let outcome = execute_xcode_build(
            &env.runtime,
            &args,
            &XcodeLauncher::Missing,
            None,
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert_eq!(outcome.content, XCRUN_MISSING);
    }

    #[tokio::test]
    async fn xcode_build_missing_toolkit_and_xcrun_fallback_are_explicit() {
        // A real project layout: discovery succeeds, so the missing
        // toolkit is what surfaces (Swift discovers before it launches).
        let dir = xcodeproj_workspace();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let args: Value = serde_json::json!({"action": "build"});
        // Neither /usr/bin/xcodebuild nor /usr/bin/xcrun: explicit error.
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Missing,
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert_eq!(outcome.content, XCODEBUILD_MISSING);

        // ViaXcrun prepends the `xcodebuild` argument (Swift fallback
        // path). list_schemes needs no project discovery, so the argv is
        // exactly ["xcodebuild", "-list", "-json"].
        let record = dir.path().join("argv.txt");
        let mock = recording_mock(dir.path(), &record, "true", 0);
        let list_args: Value = serde_json::json!({"action": "list_schemes"});
        let outcome = build_outcome(
            &env.runtime,
            &list_args,
            &XcodeLauncher::ViaXcrun(mock),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error);
        let contents = fs::read_to_string(&record).unwrap();
        // First line is the recorded `pwd -P`; the argv follows with the
        // `xcodebuild` argument prepended (Swift fallback path).
        let lines: Vec<&str> = contents.split('\n').collect();
        assert_eq!(lines[1], "xcodebuild");
        assert_eq!(lines[2], "-list");
        assert_eq!(lines[3], "-json");
    }

    #[tokio::test]
    async fn xcode_build_argument_and_unknown_action_errors() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool("xcode_build", "{}", &env.runtime, &cancel).await;
        assert!(outcome.is_error);
        assert!(outcome.content.contains("Missing string 'action'"));

        let args: Value = serde_json::json!({"action": "archive"});
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Direct(PathBuf::from("/usr/bin/xcodebuild")),
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert_eq!(
            outcome.content,
            "Unknown action 'archive'. Use build, test, clean, list_schemes, get_log, or swift_check."
        );

        // Case-insensitive action discriminator (Swift lowercases).
        let args: Value = serde_json::json!({"action": "GET_LOG"});
        let outcome = build_outcome(
            &env.runtime,
            &args,
            &XcodeLauncher::Missing,
            &fresh_cache(),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error);
        assert!(outcome
            .content
            .contains("no build has run in this session yet"));
    }

    #[tokio::test]
    async fn xcode_build_launcher_resolution_prefers_direct_xcodebuild() {
        // On this Mac xcodebuild (or at least xcrun) exists, so resolve
        // never reports Missing; Direct wins when xcodebuild is present.
        match XcodeLauncher::resolve() {
            XcodeLauncher::Direct(path) => assert_eq!(path, PathBuf::from("/usr/bin/xcodebuild")),
            XcodeLauncher::ViaXcrun(path) => assert_eq!(path, PathBuf::from("/usr/bin/xcrun")),
            XcodeLauncher::Missing => panic!("macOS test host must have xcodebuild or xcrun"),
        }
    }

    // ── xcode_project_editor ────────────────────────────────────────────

    #[tokio::test]
    async fn xcode_project_editor_find_xcodeproj() {
        let dir = xcodeproj_workspace();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"find_xcodeproj"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!outcome.is_error);
        assert_eq!(
            outcome.content,
            format!("{}/Fake.xcodeproj", dir.path().to_string_lossy())
        );

        let empty = tempfile::tempdir().unwrap();
        let env = test_support::harness(empty.path());
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"find_xcodeproj"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!outcome.is_error);
        assert_eq!(
            outcome.content,
            format!(
                "(no .xcodeproj found in {})",
                empty.path().to_string_lossy()
            )
        );
    }

    #[tokio::test]
    async fn xcode_project_editor_add_file_registers_swift_source_end_to_end() {
        let dir = xcodeproj_workspace();
        fs::write(
            dir.path().join("NewFeature.swift"),
            "struct NewFeature {}\n",
        )
        .unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();

        let original =
            fs::read_to_string(dir.path().join("Fake.xcodeproj/project.pbxproj")).unwrap();
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"NewFeature.swift","target_name":"FakeApp"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        let workspace = dir.path().to_string_lossy().into_owned();
        let expected = format!(
            "Added NewFeature.swift to {workspace}/Fake.xcodeproj. group=(main group / fallback), target=FakeApp, fileRefUUID="
        );
        // Result carries the generated UUIDs; parse them out for pbxproj asserts.
        let (file_ref, build_file) = {
            let rest = outcome.content.strip_prefix(&expected).unwrap();
            let file_ref: String = rest.chars().take(24).collect();
            let rest = &rest[24..];
            assert!(rest.starts_with(", buildFileUUID="), "{rest}");
            let build_file: String = rest[", buildFileUUID=".len()..].chars().take(24).collect();
            (file_ref, build_file)
        };
        let suffix = " — run xcodebuild to verify the file compiles. If the group looks wrong in Xcode's navigator, you can drag it manually.";
        assert!(outcome.content.ends_with(&format!("{build_file}{suffix}")));
        assert_eq!(
            outcome.mutated_paths,
            vec!["Fake.xcodeproj/project.pbxproj".to_string()]
        );

        // All four registrations landed in the pbxproj.
        let updated =
            fs::read_to_string(dir.path().join("Fake.xcodeproj/project.pbxproj")).unwrap();
        let build_line = format!(
            "\t\t{build_file} /* NewFeature.swift in Sources */ = {{isa = PBXBuildFile; fileRef = {file_ref} /* NewFeature.swift */; }};"
        );
        assert!(updated.contains(&build_line));
        let ref_line = format!(
            "\t\t{file_ref} /* NewFeature.swift */ = {{isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = NewFeature.swift; sourceTree = \"<group>\"; }};"
        );
        assert!(updated.contains(&ref_line));
        // Group child entry: appended inside the first children list.
        assert!(updated.contains(&format!("\t\t\t\t{file_ref} /* NewFeature.swift */,")));
        // Sources phase entry.
        assert!(updated.contains(&format!(
            "\t\t\t\t{build_file} /* NewFeature.swift in Sources */,"
        )));

        // UUID shape: 24 uppercase hex characters.
        for uuid in [&file_ref, &build_file] {
            assert_eq!(uuid.len(), 24);
            assert!(
                uuid.chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_digit()
                        || matches!(c, '0'..='9' | 'A'..='F')),
                "{uuid}"
            );
        }

        // Mutating tool: the pre-state snapshot restores the original.
        let restored = execute_tool("restore_checkpoint", "{}", &env.runtime, &cancel).await;
        assert!(!restored.is_error, "{}", restored.content);
        assert!(restored.content.contains("restored 1 file(s)"));
        assert_eq!(
            fs::read_to_string(dir.path().join("Fake.xcodeproj/project.pbxproj")).unwrap(),
            original
        );
    }

    #[tokio::test]
    async fn xcode_project_editor_add_file_prefers_matching_group_and_relative_path() {
        let dir = xcodeproj_workspace();
        // Group blocks: the fixture has `path = Root;` first, then a
        // Sources group. A file under Sources/ prefers the Sources group.
        let pbxproj_path = dir.path().join("Fake.xcodeproj/project.pbxproj");
        let mut pbxproj = fs::read_to_string(&pbxproj_path).unwrap();
        let sources_group_id = "515151515151515151515151";
        let sources_group = format!(
            "\
/* extra group */
\t\t{sources_group_id} = {{
\t\t\tisa = PBXGroup;
\t\t\tchildren = (
\t\t\t);
\t\t\tpath = Sources;
\t\t\tsourceTree = \"<group>\";
\t\t}};
"
        );
        pbxproj = pbxproj.replace(
            "/* End PBXGroup section */",
            &format!("{sources_group}/* End PBXGroup section */"),
        );
        fs::write(&pbxproj_path, &pbxproj).unwrap();
        fs::create_dir_all(dir.path().join("Sources")).unwrap();
        fs::write(
            dir.path().join("Sources/Feature.swift"),
            "struct Feature {}\n",
        )
        .unwrap();

        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"Sources/Feature.swift"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome
            .content
            .contains("group=Sources, target=(first compilable target)"));
        let updated = fs::read_to_string(&pbxproj_path).unwrap();
        // The child entry landed inside the Sources group block (the one
        // with `path = Sources;`), before its closing `);`.
        let sources_block_start = updated.find(&format!("{sources_group_id} = {{")).unwrap();
        let block_end = updated[sources_block_start..]
            .find("};")
            .map(|end| sources_block_start + end + 2)
            .unwrap();
        let sources_block = &updated[sources_block_start..block_end];
        assert!(sources_block.contains("/* Feature.swift */,"));
        assert!(sources_block.contains("path = Sources;"));
        // File reference keeps the Sources/-prefixed relative path.
        assert!(updated.contains("path = Sources/Feature.swift;"));
    }

    #[tokio::test]
    async fn xcode_project_editor_add_header_registers_reference_without_build_phase() {
        let dir = xcodeproj_workspace();
        fs::write(
            dir.path().join("Types.h"),
            "#import <Foundation/Foundation.h>\n",
        )
        .unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"Types.h"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        // No buildFileUUID for non-compilable types.
        assert!(!outcome.content.contains("buildFileUUID"));
        let updated =
            fs::read_to_string(dir.path().join("Fake.xcodeproj/project.pbxproj")).unwrap();
        assert!(updated.contains("lastKnownFileType = sourcecode.c.h;"));
        assert!(!updated.contains("/* Types.h in Sources */,"));
    }

    #[tokio::test]
    async fn xcode_project_editor_refuses_duplicates_and_missing_inputs() {
        let dir = xcodeproj_workspace();
        fs::write(dir.path().join("main.swift"), "print(1)\n").unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();

        // Duplicate: the fixture already references main.swift.
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"main.swift"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            "Error: a reference to main.swift already exists in the project. Refusing to add a duplicate."
        );

        // Missing file_path argument.
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            outcome.content,
            "Error: `file_path` is required for add_file."
        );

        // File that does not exist.
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"Ghost.swift"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            outcome.content,
            format!(
                "Error: file does not exist at {}. Create it with write_file before adding it to the project.",
                env.runtime.workspace.join("Ghost.swift").to_string_lossy()
            )
        );

        // No .xcodeproj in the base directory.
        let empty = tempfile::tempdir().unwrap();
        fs::write(empty.path().join("New.swift"), "struct New {}\n").unwrap();
        let env2 = test_support::harness(empty.path());
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"New.swift"}"#,
            &env2.runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            outcome.content,
            format!(
                "Error: no .xcodeproj found in {}. Pass project_path explicitly if the project lives elsewhere.",
                empty.path().to_string_lossy()
            )
        );
        // Unknown action.
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"rename"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            outcome.content,
            "Unknown action 'rename'. Use add_file or find_xcodeproj."
        );
    }

    #[tokio::test]
    async fn xcode_project_editor_missing_sections_error_without_touching_disk() {
        // Compilable file, but the pbxproj lacks the BuildFile section:
        // error, and nothing is written.
        let dir = xcodeproj_workspace();
        fs::write(dir.path().join("New.swift"), "struct New {}\n").unwrap();
        let pbxproj_path = dir.path().join("Fake.xcodeproj/project.pbxproj");
        let original = fs::read_to_string(&pbxproj_path).unwrap();
        let mut broken = original.replace("/* End PBXBuildFile section */", "/* gone */");
        broken = broken.replace("/* End PBXFileReference section */", "/* gone too */");
        fs::write(&pbxproj_path, &broken).unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"New.swift"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            outcome.content,
            "Error: could not find the PBXBuildFile section in pbxproj."
        );
        assert!(outcome.mutated_paths.is_empty());
        assert_eq!(fs::read_to_string(&pbxproj_path).unwrap(), broken);

        // FileReference section missing (non-compilable file skips the
        // BuildFile section and hits this one).
        let header_only = tempfile::tempdir().unwrap();
        let pbxproj_dir = header_only.path().join("H.xcodeproj");
        fs::create_dir_all(&pbxproj_dir).unwrap();
        fs::write(
            pbxproj_dir.join("project.pbxproj"),
            MINIMAL_PBXPROJ.replace("/* End PBXFileReference section */", "/* gone */"),
        )
        .unwrap();
        fs::write(
            header_only.path().join("Types.h"),
            "#import <Foundation/Foundation.h>\n",
        )
        .unwrap();
        let env = test_support::harness(header_only.path());
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"Types.h"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            outcome.content,
            "Error: could not find the PBXFileReference section in pbxproj."
        );

        // Sources build phase missing: compilable file fails late, and the
        // disk copy is still untouched (single write at the end).
        let no_phase = tempfile::tempdir().unwrap();
        let pbxproj_dir = no_phase.path().join("P.xcodeproj");
        fs::create_dir_all(&pbxproj_dir).unwrap();
        let phaseless = MINIMAL_PBXPROJ
            .replace(
                "/* Begin PBXSourcesBuildPhase section */",
                "/* Begin nothing */",
            )
            .replace(
                "/* End PBXSourcesBuildPhase section */",
                "/* End nothing */",
            )
            .replace("isa = PBXSourcesBuildPhase;", "isa = Nothing;");
        fs::write(pbxproj_dir.join("project.pbxproj"), &phaseless).unwrap();
        fs::write(no_phase.path().join("New.swift"), "struct New {}\n").unwrap();
        let env = test_support::harness(no_phase.path());
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"New.swift"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            outcome.content,
            "Error: could not find a PBXSourcesBuildPhase to add the build file to."
        );
        // Nothing was written: the on-disk file keeps its original shape.
        assert_eq!(
            fs::read_to_string(pbxproj_dir.join("project.pbxproj")).unwrap(),
            phaseless
        );
    }

    #[tokio::test]
    async fn xcode_project_editor_quotes_paths_with_spaces() {
        let dir = xcodeproj_workspace();
        fs::create_dir_all(dir.path().join("My Files")).unwrap();
        fs::write(
            dir.path().join("My Files/My File.swift"),
            "struct MyFile {}\n",
        )
        .unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"My Files/My File.swift"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        let updated =
            fs::read_to_string(dir.path().join("Fake.xcodeproj/project.pbxproj")).unwrap();
        assert!(updated.contains("path = \"My Files/My File.swift\";"));
    }

    #[tokio::test]
    async fn xcode_project_editor_confines_writes_to_the_workspace() {
        // Full access in test_support, so flip the mode: an out-of-tree
        // pbxproj (project_path pointing elsewhere) is refused.
        let inside = xcodeproj_workspace();
        let outside = tempfile::tempdir().unwrap();
        let outside_proj = outside.path().join("Elsewhere.xcodeproj");
        fs::create_dir_all(&outside_proj).unwrap();
        fs::write(outside_proj.join("project.pbxproj"), MINIMAL_PBXPROJ).unwrap();
        fs::write(inside.path().join("New.swift"), "struct New {}\n").unwrap();
        let mut env = test_support::harness(inside.path());
        env.runtime.permission = ExecutionMode::Ask;
        let cancel = CancellationToken::new();
        let args = format!(
            r#"{{"action":"add_file","file_path":"New.swift","project_path":"{}"}}"#,
            outside.path().to_string_lossy()
        );
        let outcome = execute_tool("xcode_project_editor", &args, &env.runtime, &cancel).await;
        assert!(outcome.is_error);
        assert!(outcome
            .content
            .contains("is outside the project/worktree root"));
        // Nothing written to the outside project.
        assert_eq!(
            fs::read_to_string(outside_proj.join("project.pbxproj")).unwrap(),
            MINIMAL_PBXPROJ
        );
    }

    // ── catalog / schema / permission wiring ────────────────────────────

    #[test]
    fn xcode_tools_in_catalog_with_swift_permissions_and_categories() {
        use crate::tools::permission_for;
        assert_eq!(
            permission_for("xcode_build"),
            Some(ToolPermissionKind::Executes)
        );
        assert_eq!(
            permission_for("xcode_project_editor"),
            Some(ToolPermissionKind::Mutates)
        );
        assert_eq!(tool_category("xcode_build"), "build");
        assert_eq!(tool_category("xcode_project_editor"), "filesystem");
        // Core availability (AgentCore registers both .core) → offered
        // in every schema assembly like VibeCode2 does with the Xcode
        // MCP bridge disabled.
        let core = tool_schemas();
        for name in ["xcode_build", "xcode_project_editor"] {
            assert!(
                core.iter().any(|schema| schema.name == name),
                "{name} missing from core schemas"
            );
            assert!(crate::tools::tool_availability(name) == crate::tools::ToolAvailability::Core);
            assert!(
                tool_catalog().iter().any(|(tool, _, _)| *tool == name),
                "{name} missing from catalog"
            );
        }
    }

    #[test]
    fn xcode_schemas_match_the_swift_declarations() {
        let registered = all_registered_schemas();
        let build = registered
            .iter()
            .find(|schema| schema.name == "xcode_build")
            .unwrap();
        assert!(build
            .description
            .contains("Run Xcode build/test commands and return summarised output."));
        assert!(build.description.contains("swift_check"));
        let params = build.parameters.as_object().unwrap();
        let action = params.get("properties").unwrap().get("action").unwrap();
        assert_eq!(
            action.get("enum").unwrap(),
            &serde_json::json!([
                "build",
                "test",
                "clean",
                "list_schemes",
                "get_log",
                "swift_check"
            ])
        );
        for key in [
            "scheme",
            "configuration",
            "filter",
            "project_path",
            "file",
            "tail_lines",
        ] {
            assert!(
                params.get("properties").unwrap().get(key).is_some(),
                "xcode_build schema missing {key}"
            );
        }
        assert_eq!(
            params.get("required").unwrap(),
            &serde_json::json!(["action"])
        );

        let editor = registered
            .iter()
            .find(|schema| schema.name == "xcode_project_editor")
            .unwrap();
        assert!(editor
            .description
            .contains("Edit an Xcode project (`.xcodeproj/project.pbxproj`)."));
        let params = editor.parameters.as_object().unwrap();
        let action = params.get("properties").unwrap().get("action").unwrap();
        assert_eq!(
            action.get("enum").unwrap(),
            &serde_json::json!(["add_file", "find_xcodeproj"])
        );
        for key in ["file_path", "project_path", "target_name"] {
            assert!(
                params.get("properties").unwrap().get(key).is_some(),
                "xcode_project_editor schema missing {key}"
            );
        }
        assert_eq!(
            params.get("required").unwrap(),
            &serde_json::json!(["action"])
        );
    }

    #[test]
    fn xcode_project_editor_is_gated_by_the_permission_modes() {
        let workspace = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"action": "add_file", "file_path": "New.swift"});
        let disabled: std::collections::HashSet<String> = Default::default();
        let input = PolicyInput {
            tool: "xcode_project_editor",
            permission: ToolPermissionKind::Mutates,
            args: &args,
            mode: ExecutionMode::Plan,
            sandbox_on: true,
            workspace: workspace.path(),
            rules: &[],
            disabled_tools: &disabled,
        };
        // Plan mode: mutating tool is denied with the plan copy.
        let decision = authorize(&input);
        assert!(matches!(
            decision,
            crate::permissions::PolicyDecision::Deny(ref text)
                if text.contains("Plan mode is read-only")
        ));
        // Full access: allowed.
        let full = PolicyInput {
            mode: ExecutionMode::Full,
            ..input
        };
        let decision = authorize(&full);
        assert!(matches!(
            decision,
            crate::permissions::PolicyDecision::Allow
        ));
    }

    // ── helpers ─────────────────────────────────────────────────────────

    #[test]
    fn pbxproj_helpers_match_swift_semantics() {
        assert_eq!(infer_file_type("a.Swift"), ("sourcecode.swift", true));
        assert_eq!(infer_file_type("a.mm"), ("sourcecode.cpp.objcpp", true));
        assert_eq!(infer_file_type("a.hpp"), ("sourcecode.cpp.h", false));
        assert_eq!(
            infer_file_type("a.xcassets"),
            ("folder.assetcatalog", false)
        );
        assert_eq!(
            infer_file_type("a.md"),
            ("net.daringfireball.markdown", false)
        );
        assert_eq!(infer_file_type("a.unknown"), ("text", false));
        assert_eq!(infer_file_type("noext"), ("text", false));

        assert_eq!(quote_pbx_path("Sources/New.swift"), "Sources/New.swift");
        assert_eq!(
            quote_pbx_path("My Files/My File.swift"),
            "\"My Files/My File.swift\""
        );
        assert_eq!(quote_pbx_path("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_pbx_path(""), "\"\"");

        assert_eq!(
            make_relative_path("/a/b/Foo.xcodeproj/project.pbxproj", "/a/b"),
            Some("Foo.xcodeproj/project.pbxproj".to_string())
        );
        assert_eq!(make_relative_path("/a/b", "/a/b"), Some("/a/b".to_string()));
        assert_eq!(make_relative_path("/a/c", "/a/b"), None);

        assert_eq!(deleting_last_component("/a/b/c"), "/a/b");
        assert_eq!(deleting_last_component("/c"), "/");
        assert_eq!(deleting_last_component("c"), "");

        let uuid = generate_xcode_uuid();
        assert_eq!(uuid.len(), 24);
        assert!(uuid.chars().all(|c| matches!(c, '0'..='9' | 'A'..='F')));
    }

    // ── non-macOS guards (compiled away on this host) ───────────────────

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn xcode_tools_refuse_off_macos_with_explicit_errors() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();
        let build = execute_tool(
            "xcode_build",
            r#"{"action":"build"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert_eq!(build.content, XCODE_BUILD_MACOS_ONLY);
        let editor = execute_tool(
            "xcode_project_editor",
            r#"{"action":"find_xcodeproj"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert_eq!(editor.content, XCODE_EDITOR_MACOS_ONLY);
    }

    // ── T13: a failed checkpoint capture refuses the pbxproj mutation ──

    #[tokio::test]
    async fn xcode_project_editor_refuses_the_mutation_when_the_capture_fails() {
        // AgentCore ToolRegistry (~204-212) fails closed: "Checkpoint
        // persistence failed before mutation … No changes were made." The
        // pbxproj edit must be refused the same way when its pre-state
        // snapshot cannot be persisted.
        let dir = xcodeproj_workspace();
        fs::write(
            dir.path().join("NewFeature.swift"),
            "struct NewFeature {}\n",
        )
        .unwrap();
        let mut env = test_support::harness(dir.path());
        env.runtime.turn_id = "bad turn/id".into();
        let cancel = CancellationToken::new();
        let original =
            fs::read_to_string(dir.path().join("Fake.xcodeproj/project.pbxproj")).unwrap();

        let outcome = execute_tool(
            "xcode_project_editor",
            r#"{"action":"add_file","file_path":"NewFeature.swift","target_name":"FakeApp"}"#,
            &env.runtime,
            &cancel,
        )
        .await;

        assert!(outcome.is_error);
        assert!(
            outcome
                .content
                .contains("checkpoint persistence failed before mutation"),
            "{}",
            outcome.content
        );
        assert!(
            outcome.content.contains("No changes were made"),
            "{}",
            outcome.content
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("Fake.xcodeproj/project.pbxproj")).unwrap(),
            original,
            "the pbxproj mutation must be refused"
        );
    }
}
