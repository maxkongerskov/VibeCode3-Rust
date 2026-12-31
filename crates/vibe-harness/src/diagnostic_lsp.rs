//! Post-edit LSP diagnostics: spawn a language server over stdio, diff
//! its diagnostics before and after an edit, and surface the new ones.
//!
//! Port of the sidecar's `DiagnosticLSP.swift` plus the annotation seam
//! in `DeskTools.swift` (`annotated(_:documents:context:)`).
//!
//! One process per document comparison. Only the host selects an
//! executable — via the `VIBECODE2_LSP_<LANGUAGE>` environment variable
//! (a `VIBECODE3_LSP_<LANGUAGE>` mirror is honoured too, like the hook
//! env mirrors); neither project configuration nor tool arguments supply
//! launch commands. The file must sit inside the workspace and be
//! smaller than 1 MB, or no comparison happens at all.
//!
//! Flow (Swift `DiagnosticLSP.compare`): capture the pre-edit file
//! content when a `write_file` / `edit_file` / `apply_patch` dispatch
//! starts ([`capture`]); after a successful tool run, re-read the file,
//! open it in a fresh language-server session at version 1 with the
//! original text, take the published diagnostics, replay the file at
//! version 2 with the new text, take those diagnostics, and report the
//! issues that appeared — occurrences are matched by
//! `source:code:severity:message`, ignoring position changes caused by
//! inserted lines.
//!
//! Honesty guarantees: a missing or unlaunchable server is an explicit
//! error ([`DiagnosticLSP::compare`] returns `Err`), never a fabricated
//! clean result; a comparison failure drops the annotation silently
//! (Swift `try?` semantics) but never invents diagnostics; an unchanged
//! file skips the session entirely.
//!
//! Known gap versus Swift: `DeskToolPolicy.allowDiagnostics` also passes
//! the desk's remembered permission rules (and ShellApprovalGate's
//! per-command "always" grants) before launching the implicit language
//! server. The Rust `ToolRuntime` does not carry the desk's rule list,
//! so [`allow_diagnostics`] evaluates the mode/disabled/sandbox policy
//! through the same `authorize` used for `project_diagnostics` and can
//! still prompt via the interaction desk, but custom deny rules for
//! `project_diagnostics` do not gate this implicit launch yet.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio_util::sync::CancellationToken;
use vibe_protocol::{ApprovalDecision, ExecutionMode};

use crate::output_budget;
use crate::permissions::{
    authorize, canonical_for_confinement, resolve_path, PolicyDecision, PolicyInput,
    ToolPermissionKind,
};
use crate::tools::{ToolOutcome, ToolRuntime};

/// Swift `DiagnosticLSP` language map: extension → language id.
const LANGUAGES: &[(&str, &str)] = &[
    ("ts", "typescript"),
    ("js", "javascript"),
    ("swift", "swift"),
    ("py", "python"),
    ("rs", "rust"),
];

/// `DiagnosticLSP.capture`: at most 8 documents per tool call.
const MAX_DOCUMENTS: usize = 8;
/// `DiagnosticLSP.read`: files larger than 1 MB are skipped.
const MAX_FILE_BYTES: u64 = 1_000_000;
/// `DiagnosticSession`: whole-session deadline.
const SESSION_DEADLINE: Duration = Duration::from_secs(4);
/// `DiagnosticSession.diagnostics`: extra wait to batch notifications
/// after the first matching publish.
const PUBLISH_SETTLE: Duration = Duration::from_millis(60);
/// `DiagnosticSession.waitForExit`: grace period before SIGKILL.
const EXIT_GRACE: Duration = Duration::from_millis(150);
/// Session read buffer cap (Swift: 4 MiB).
const MAX_BUFFER: usize = 4_194_304;
/// `LSPFraming.maxContentLength`: a hostile/corrupt Content-Length
/// cannot pin the decoder waiting for absurd byte counts.
const MAX_CONTENT_LENGTH: usize = 64 * 1024 * 1024;

const DIAGNOSTICS_TOOL: &str = "project_diagnostics";

// ───────────────────────── capture ─────────────────────────────────────────

/// One captured document, ready for a post-edit comparison
/// (Swift `DiagnosticLSP`).
#[derive(Debug, Clone)]
pub struct DiagnosticLSP {
    file: PathBuf,
    language: String,
    executable: PathBuf,
    original: String,
}

/// Resolve the host-configured language-server executable for a language
/// (Swift: `VIBECODE2_LSP_<LANGUAGE>` must be an absolute executable
/// path; the `VIBECODE3_` spelling is the VibeCode3-native mirror).
fn lsp_executable(language: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let upper = language.to_ascii_uppercase();
    let raw = std::env::var_os(format!("VIBECODE2_LSP_{upper}"))
        .or_else(|| std::env::var_os(format!("VIBECODE3_LSP_{upper}")))?;
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return None;
    }
    let executable = fs::metadata(&path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false);
    executable.then_some(path)
}

/// Swift `SafeModeConfig.normalizePath`-based containment: resolves
/// symlinks through the deepest existing ancestor.
fn inside_workspace(path: &Path, root: &Path) -> bool {
    let target = canonical_for_confinement(path);
    let base = canonical_for_confinement(root);
    target == base || target.starts_with(&base)
}

/// Extract the file paths from a unified diff's `--- a/` / `+++ b/`
/// headers (Swift `UnifiedDiff.parse(...).map(\.path)`).
fn patch_file_paths(patch: &str) -> Vec<String> {
    let strip = |raw: &str| -> Option<String> {
        let raw = raw.trim().split('\t').next().unwrap_or("");
        if raw == "/dev/null" {
            return None;
        }
        Some(
            raw.strip_prefix("a/")
                .or_else(|| raw.strip_prefix("b/"))
                .unwrap_or(raw)
                .to_string(),
        )
    };
    let mut paths = Vec::new();
    let mut lines = patch.split('\n');
    while let Some(line) = lines.next() {
        if !line.starts_with("--- ") {
            continue;
        }
        let Some(next) = lines.next() else { break };
        if !next.starts_with("+++ ") {
            continue;
        }
        if let Some(path) = strip(&next[4..]).or_else(|| strip(&line[4..])) {
            paths.push(path);
        }
    }
    paths
}

/// Read a regular ≤ 1 MB UTF-8 file (Swift `DiagnosticLSP.read`).
fn read_file_text(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

/// Capture the pre-edit state for a mutating tool call
/// (Swift `DiagnosticLSP.capture`). Returns nothing in Plan mode, when
/// `project_diagnostics` is disabled, for tools that do not edit code
/// files, or when no executable server is configured for the file's
/// language.
pub fn capture(tool: &str, args: &Value, runtime: &ToolRuntime) -> Vec<DiagnosticLSP> {
    if runtime.permission == ExecutionMode::Plan {
        return Vec::new();
    }
    if runtime.disabled_tools.contains(DIAGNOSTICS_TOOL) {
        return Vec::new();
    }
    let paths: Vec<String> = match tool {
        "write_file" | "edit_file" => vec![args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()],
        "apply_patch" => patch_file_paths(args.get("patch").and_then(Value::as_str).unwrap_or("")),
        _ => return Vec::new(),
    };
    paths
        .iter()
        .take(MAX_DOCUMENTS)
        .filter_map(|path| {
            let file = resolve_path(path, &runtime.workspace);
            let extension = file.extension()?.to_ascii_lowercase();
            let language = LANGUAGES
                .iter()
                .find(|(ext, _)| *ext == extension)
                .map(|(_, language)| language.to_string())?;
            let executable = lsp_executable(&language)?;
            if !inside_workspace(&file, &runtime.workspace) {
                return None;
            }
            // Missing files (a tool about to create them) capture an empty
            // original; unreadable or oversized ones drop the comparison.
            let original = match fs::metadata(&file) {
                Err(_) => String::new(),
                Ok(_) => read_file_text(&file)?,
            };
            Some(DiagnosticLSP {
                file,
                language,
                executable,
                original,
            })
        })
        .collect()
}

// ───────────────────────── comparison ─────────────────────────────────────

impl DiagnosticLSP {
    /// Re-read the file and diff the language server's diagnostics for
    /// the old and new text (Swift `DiagnosticLSP.compare`). An
    /// unchanged, missing or unreadable file produces no comparison and
    /// spawns nothing.
    pub async fn compare(
        &self,
        root: &Path,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, String> {
        let Some(text) = read_file_text(&self.file) else {
            return Ok(Vec::new());
        };
        if text == self.original {
            return Ok(Vec::new());
        }
        let mut session = DiagnosticSession::spawn(&self.executable, root)?;
        session
            .send(
                "initialize",
                Some(1),
                json!({
                    "processId": std::process::id(),
                    "rootUri": dir_uri(root),
                    "capabilities": {
                        "textDocument": {"publishDiagnostics": {"versionSupport": true}}
                    }
                }),
            )
            .await?;
        session.response(1).await?;
        session.send("initialized", None, json!({})).await?;
        let uri = file_uri(&self.file);
        session
            .send(
                "textDocument/didOpen",
                None,
                json!({
                    "textDocument": {
                        "uri": uri, "languageId": self.language,
                        "version": 1, "text": self.original
                    }
                }),
            )
            .await?;
        let before = session.diagnostics(&uri, 1).await?;
        session
            .send(
                "textDocument/didChange",
                None,
                json!({
                    "textDocument": {"uri": uri, "version": 2},
                    "contentChanges": [{"text": text}]
                }),
            )
            .await?;
        let after = session.diagnostics(&uri, 2).await?;
        // Graceful teardown is best-effort (Swift `try?`); the process is
        // killed regardless after the bounded grace period.
        let _ = session.send("shutdown", Some(2), json!({})).await;
        let _ = session.response(2).await;
        let _ = session.send("exit", None, json!({})).await;
        session.wait_for_exit(cancel).await;
        Ok(diff_new_issues(&self.file, &before, &after))
    }
}

/// Match occurrences by key, ignoring position changes caused by
/// inserted lines; report the issues that appeared (Swift `compare`'s
/// compactMap).
fn diff_new_issues(file: &Path, before: &[Issue], after: &[Issue]) -> Vec<String> {
    let mut counts: HashMap<&str, i64> = HashMap::new();
    for issue in before {
        *counts.entry(issue.key.as_str()).or_insert(0) += 1;
    }
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| file.to_string_lossy().to_string());
    after
        .iter()
        .filter_map(|issue| match counts.get_mut(issue.key.as_str()) {
            Some(count) if *count > 0 => {
                *count -= 1;
                None
            }
            _ => Some(format!(
                "{}:{}:{}: {}",
                name, issue.line, issue.column, issue.message
            )),
        })
        .collect()
}

fn file_uri(path: &Path) -> String {
    format!("file://{}", path.to_string_lossy())
}

fn dir_uri(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text.ends_with('/') {
        format!("file://{text}")
    } else {
        format!("file://{text}/")
    }
}

// ───────────────────────── session ─────────────────────────────────────────

/// One stdio LSP session with a shared deadline
/// (Swift `DiagnosticSession`).
struct DiagnosticSession {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    buffer: Vec<u8>,
    pending: VecDeque<Vec<u8>>,
    deadline: Instant,
}

impl DiagnosticSession {
    /// Spawn the server with stderr discarded (Swift: nullDevice).
    fn spawn(executable: &Path, root: &Path) -> Result<DiagnosticSession, String> {
        let mut command = tokio::process::Command::new(executable);
        command
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            format!(
                "Could not start language server `{}`: {error}",
                executable.display()
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Could not start language server: stdin was not piped".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Could not start language server: stdout was not piped".to_string())?;
        Ok(DiagnosticSession {
            child,
            stdin,
            stdout,
            buffer: Vec::new(),
            pending: VecDeque::new(),
            deadline: Instant::now() + SESSION_DEADLINE,
        })
    }

    /// Write one framed JSON-RPC message; Swift checks the shared
    /// deadline on every poll.
    async fn send(&mut self, method: &str, id: Option<i64>, params: Value) -> Result<(), String> {
        let mut message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if let Some(id) = id {
            message["id"] = json!(id);
        }
        let body = serde_json::to_vec(&message)
            .map_err(|_| "Language server connection failed".to_string())?;
        let frame = encode_frame(&body);
        let write = self.stdin.write_all(&frame);
        tokio::select! {
            biased;
            result = write => {
                result.map_err(|_| "Language server connection failed".to_string())?;
                Ok(())
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(self.deadline)) => {
                Err("Language server write timed out".into())
            }
        }
    }

    /// Pull the next complete message, or `None` once `end` passes.
    /// EOF, oversize buffers and unparseable bodies are errors (Swift
    /// throws `Failure.unavailable` for all three).
    async fn next(&mut self, end: Instant) -> Result<Option<Value>, String> {
        let mut chunk = vec![0u8; 16384];
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return match serde_json::from_slice::<Value>(&frame) {
                    Ok(value) => Ok(Some(value)),
                    Err(_) => Err("Language server sent an unparseable message".into()),
                };
            }
            if Instant::now() >= end {
                return Ok(None);
            }
            let read = self.stdout.read(&mut chunk);
            let n = tokio::select! {
                biased;
                result = read => {
                    result.map_err(|_| "Language server connection failed".to_string())?
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(end)) => {
                    return Ok(None);
                }
            };
            if n == 0 {
                return Err("Language server closed the connection".into());
            }
            if self.buffer.len() + n > MAX_BUFFER {
                return Err("Language server output exceeded 4 MiB".into());
            }
            self.buffer.extend_from_slice(&chunk[..n]);
            for frame in decode_frames(&mut self.buffer) {
                self.pending.push_back(frame);
            }
        }
    }

    /// Wait for the response to a request id (Swift `response(_:)`).
    /// Notifications interleave and are skipped; a JSON `null` result
    /// still satisfies the response (Swift `message["result"] != nil`).
    async fn response(&mut self, id: i64) -> Result<(), String> {
        while let Some(message) = self.next(self.deadline).await? {
            let matches = message.get("id").and_then(Value::as_i64) == Some(id)
                && message.get("result").is_some();
            if matches {
                return Ok(());
            }
        }
        Err(format!("Language server did not answer request {id}"))
    }

    /// Collect the latest `textDocument/publishDiagnostics` for one uri
    /// and version, batching 60 ms after the first matching publish
    /// (Swift `diagnostics(_:version:)`).
    async fn diagnostics(&mut self, uri: &str, version: i64) -> Result<Vec<Issue>, String> {
        let mut latest: Option<Vec<Issue>> = None;
        let mut end = self.deadline;
        while let Some(message) = self.next(end).await? {
            let params = message.get("params").filter(|_| {
                message.get("method").and_then(Value::as_str)
                    == Some("textDocument/publishDiagnostics")
            });
            let Some(params) = params else { continue };
            let matches = params.get("uri").and_then(Value::as_str) == Some(uri)
                && params.get("version").and_then(Value::as_i64) == Some(version)
                && params
                    .get("diagnostics")
                    .and_then(Value::as_array)
                    .is_some();
            if !matches {
                continue;
            }
            latest = Some(
                params["diagnostics"]
                    .as_array()
                    .expect("checked above")
                    .iter()
                    .filter_map(Issue::parse)
                    .collect(),
            );
            end = self.deadline.min(Instant::now() + PUBLISH_SETTLE);
        }
        latest.ok_or_else(|| {
            format!("Language server published no diagnostics for {uri} (version {version})")
        })
    }

    /// Give the process a bounded grace period, then kill it
    /// (Swift `waitForExit` + `close`).
    async fn wait_for_exit(&mut self, cancel: &CancellationToken) {
        let end = Instant::now() + EXIT_GRACE;
        while Instant::now() < end && !cancel.is_cancelled() {
            if tokio::time::timeout(EXIT_GRACE, self.child.wait())
                .await
                .is_ok()
            {
                return;
            }
        }
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

// ───────────────────────── issues & framing ────────────────────────────────

/// One parsed LSP diagnostic (Swift `DiagnosticSession.Issue`).
struct Issue {
    line: i64,
    column: i64,
    message: String,
    /// `source:code:severity:message` — matches occurrences regardless
    /// of where the text moved.
    key: String,
}

impl Issue {
    fn parse(value: &Value) -> Option<Issue> {
        let start = value.get("range")?.get("start")?;
        let row = start.get("line").and_then(Value::as_i64)?;
        let column = start.get("character").and_then(Value::as_i64)?;
        if row < 0 || column < 0 {
            return None;
        }
        let text = value.get("message").and_then(Value::as_str)?;
        let message = text
            .split(['\n', '\r'])
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let key = format!(
            "{}:{}:{}:{message}",
            describe(value.get("source")),
            describe(value.get("code")),
            describe(value.get("severity"))
        );
        Some(Issue {
            line: row + 1,
            column: column + 1,
            message,
            key,
        })
    }
}

/// Swift `String(describing: value[$0] ?? "")`: missing/null → "",
/// numbers render as digits, strings as themselves.
fn describe(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

/// `Content-Length: N\r\n\r\n` framing (Swift `LSPFraming.encode`).
fn encode_frame(body: &[u8]) -> Vec<u8> {
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(body);
    frame
}

/// Decode zero or more complete framed bodies from a buffer, leaving the
/// incomplete tail in place (Swift `LSPFraming.decode`). Invalid or
/// absurd Content-Length headers are stripped so the decoder never
/// stalls waiting for bytes that will never come.
fn decode_frames(buffer: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let mut messages = Vec::new();
    while let Some(header_end) = find_header_end(buffer) {
        if std::str::from_utf8(&buffer[..header_end]).is_err() {
            // Corrupt header — drop a byte and continue; the drain cannot
            // loop forever and the decoder never stalls.
            buffer.remove(0);
            continue;
        }
        let header = std::str::from_utf8(&buffer[..header_end]).unwrap_or_default();
        let mut content_length: Option<usize> = None;
        for line in header.split("\r\n") {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
        let body_start = header_end + 4;
        match content_length {
            Some(length) if length <= MAX_CONTENT_LENGTH => {}
            // Invalid, unparseable, or absurd Content-Length: strip the
            // header so we do not wait forever / overflow.
            _ => {
                buffer.drain(..body_start);
                continue;
            }
        }
        let body_end = body_start + content_length.unwrap_or(0);
        if body_end > buffer.len() {
            break;
        }
        messages.push(buffer[body_start..body_end].to_vec());
        buffer.drain(..body_end);
    }
    messages
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

// ───────────────────────── annotation seam ────────────────────────────────

/// Swift `DeskToolPolicy.allowDiagnostics`: an internal diagnostics
/// call has no preceding tool approval, so both policy layers are
/// re-resolved before launching the configured process. Runs through
/// the same `authorize` the `project_diagnostics` tool uses; modes that
/// would ask prompt through the interaction desk.
async fn allow_diagnostics(
    executable: &Path,
    runtime: &ToolRuntime,
    cancel: &CancellationToken,
) -> bool {
    if runtime.permission == ExecutionMode::Plan {
        return false;
    }
    if runtime.disabled_tools.contains(DIAGNOSTICS_TOOL) {
        return false;
    }
    let args = json!({"command": executable.to_string_lossy()});
    match authorize(&PolicyInput {
        tool: DIAGNOSTICS_TOOL,
        permission: ToolPermissionKind::Executes,
        args: &args,
        mode: runtime.permission,
        sandbox_on: runtime.sandbox_on,
        workspace: &runtime.workspace,
        // The desk's rule list lives on the engine turn snapshot, not on
        // ToolRuntime — see the module docs for this bounded gap.
        rules: &[],
        disabled_tools: &runtime.disabled_tools,
    }) {
        PolicyDecision::Allow => true,
        PolicyDecision::Deny(_) => false,
        PolicyDecision::Ask { reason, command } => {
            let worktree_root = if runtime.workspace != runtime.project_root {
                Some(runtime.workspace.as_path())
            } else {
                None
            };
            matches!(
                runtime
                    .interaction
                    .wait_approval(
                        runtime.sink.as_ref(),
                        cancel,
                        crate::interaction::ApprovalPrompt {
                            tool_name: DIAGNOSTICS_TOOL,
                            reason: &reason,
                            command,
                            detail: "VibeCode3 — post-edit language server",
                            project_root: &runtime.project_root,
                            worktree_root,
                            permission_request_already_evaluated: false,
                        },
                    )
                    .await,
                crate::interaction::ApprovalSettle::Decision(
                    ApprovalDecision::Once | ApprovalDecision::Always
                )
            )
        }
    }
}

/// Append `[auto diagnostics]` lines for documents the tool actually
/// changed (Swift `DeskToolPolicy.annotated`). Error results, cancelled
/// turns and failed comparisons change nothing; at most 5 issue lines
/// are appended, trimmed to 1500 bytes.
pub(crate) async fn annotate(
    mut outcome: ToolOutcome,
    documents: &[DiagnosticLSP],
    runtime: &ToolRuntime,
    cancel: &CancellationToken,
) -> ToolOutcome {
    if outcome.is_error || documents.is_empty() {
        return outcome;
    }
    let root = runtime.workspace.clone();
    let mut lines: Vec<String> = Vec::new();
    for doc in documents {
        if lines.len() >= 5 {
            break;
        }
        if cancel.is_cancelled() {
            break;
        }
        let touched = outcome
            .mutated_paths
            .iter()
            .any(|path| resolve_path(path, &runtime.workspace) == doc.file);
        if !touched {
            continue;
        }
        if !inside_workspace(&doc.file, &root) {
            continue;
        }
        if !allow_diagnostics(&doc.executable, runtime, cancel).await {
            continue;
        }
        match doc.compare(&root, cancel).await {
            Ok(issues) => {
                for issue in issues {
                    if lines.len() >= 5 {
                        break;
                    }
                    lines.push(issue);
                }
            }
            // A failed comparison never fabricates diagnostics.
            Err(_) => continue,
        }
    }
    if lines.is_empty() {
        return outcome;
    }
    let body = output_budget::trim(&lines.join("\n"), 1500);
    outcome.content.push_str("\n\n[auto diagnostics]\n");
    outcome.content.push_str(&body);
    outcome
}

// ───────────────────────── tests ──────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::execute_tool;
    use crate::tools::test_support::harness;
    use serde_json::json;
    use std::io::Write;
    use std::sync::Arc;

    /// A mock language server: answers `initialize`, publishes one
    /// diagnostic on didOpen, two on didChange (one new), and handles
    /// the shutdown handshake. The "new" diagnostic embeds a newline to
    /// pin the flattening, and numeric severities to pin the key shape.
    const MOCK_LSP_PY: &str = r##"#!/usr/bin/env python3
import json
import sys

def read_message():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        name, _, value = line.decode("utf-8", "replace").partition(":")
        headers[name.strip().lower()] = value.strip()
    length = int(headers.get("content-length", "0"))
    body = sys.stdin.buffer.read(length)
    return json.loads(body or b"{}")

def send(obj):
    body = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body))
    sys.stdout.buffer.write(body)
    sys.stdout.buffer.flush()

OLD = {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
       "message": "old error", "severity": 1, "code": "E1", "source": "mock"}
NEW = {"range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 3}},
       "message": "new\nerror", "severity": 2, "code": "E2", "source": "mock"}

while True:
    try:
        message = read_message()
    except Exception:
        break
    if message is None:
        break
    method = message.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": message.get("id"), "result": {"capabilities": {}}})
    elif method == "textDocument/didOpen":
        doc = message["params"]["textDocument"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": {"uri": doc["uri"], "version": doc["version"],
                         "diagnostics": [OLD]}})
    elif method == "textDocument/didChange":
        doc = message["params"]["textDocument"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": {"uri": doc["uri"], "version": doc["version"],
                         "diagnostics": [OLD, NEW]}})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": message.get("id"), "result": None})
    elif method == "exit":
        break
"##;

    /// A mock that answers `initialize` and then goes silent, to pin the
    /// explicit error when a server never publishes diagnostics.
    const SILENT_LSP_PY: &str = r#"#!/usr/bin/env python3
import json
import sys

def read_message():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        name, _, value = line.decode("utf-8", "replace").partition(":")
        headers[name.strip().lower()] = value.strip()
    length = int(headers.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(length) or b"{}")

def send(obj):
    body = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body))
    sys.stdout.buffer.write(body)
    sys.stdout.buffer.flush()

while True:
    try:
        message = read_message()
    except Exception:
        break
    if message is None:
        break
    if message.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": message.get("id"), "result": {"capabilities": {}}})
"#;

    fn make_executable_script(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = fs::File::create(path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn lsp_round_trip_reports_only_new_issues() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let server = root.join("mock-lsp.py");
        make_executable_script(&server, MOCK_LSP_PY);
        let file = root.join("a.rs");
        fs::write(&file, "let a = 1\nlet b = bad(\n").unwrap();

        let doc = DiagnosticLSP {
            file: file.clone(),
            language: "rust".into(),
            executable: server,
            original: "let a = 1\n".to_string(),
        };
        let cancel = CancellationToken::new();
        let issues = doc.compare(root, &cancel).await.expect("comparison runs");
        assert_eq!(
            issues,
            vec!["a.rs:2:3: new error".to_string()],
            "only the new issue is reported; positions are 1-based and the message is flattened"
        );
    }

    #[tokio::test]
    async fn lsp_missing_server_is_explicit_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("a.rs");
        fs::write(&file, "let a = 2\n").unwrap();
        let doc = DiagnosticLSP {
            file: file.clone(),
            language: "rust".into(),
            executable: root.join("definitely-not-here"),
            original: "let a = 1\n".to_string(),
        };
        let cancel = CancellationToken::new();
        let result = doc.compare(root, &cancel).await;
        let error = result.expect_err("a missing server must be an explicit error");
        assert!(
            error.contains("Could not start language server"),
            "error: {error}"
        );

        // Unchanged file: no comparison, no spawn — proven by pointing at
        // the same missing executable, which would error if launched.
        fs::write(&file, "let a = 1\n").unwrap();
        let issues = doc
            .compare(root, &cancel)
            .await
            .expect("skips when unchanged");
        assert!(issues.is_empty());

        // Deleted file: read fails, no comparison either.
        fs::remove_file(&file).unwrap();
        let issues = doc
            .compare(root, &cancel)
            .await
            .expect("missing file skips comparison");
        assert!(issues.is_empty());
    }

    #[tokio::test]
    async fn lsp_silent_server_is_explicit_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let server = root.join("silent-lsp.py");
        make_executable_script(&server, SILENT_LSP_PY);
        let file = root.join("a.rs");
        fs::write(&file, "let a = 2\n").unwrap();
        let doc = DiagnosticLSP {
            file,
            language: "rust".into(),
            executable: server,
            original: "let a = 1\n".to_string(),
        };
        let cancel = CancellationToken::new();
        let result = doc.compare(root, &cancel).await;
        let error = result.expect_err("a server that never publishes must be an error");
        assert!(error.contains("published no diagnostics"), "error: {error}");
    }

    #[test]
    fn lsp_capture_gates_on_language_environment_and_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let server = root.join("mock-lsp.py");
        make_executable_script(&server, MOCK_LSP_PY);
        let env = harness(root);
        // This test owns VIBECODE2_LSP_PYTHON so it cannot race the other
        // LSP tests (each pins a different language variable).
        std::env::set_var("VIBECODE2_LSP_PYTHON", &server);

        // A .py write captures the pre-edit original.
        fs::write(root.join("code.py"), "x = 1\n").unwrap();
        let docs = capture(
            "write_file",
            &json!({"path": "code.py", "content": "x = 2\n"}),
            &env.runtime,
        );
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].original, "x = 1\n");
        assert_eq!(docs[0].language, "python");

        // The VIBECODE3 mirror works when the VIBECODE2 key is absent.
        std::env::remove_var("VIBECODE2_LSP_PYTHON");
        std::env::set_var("VIBECODE3_LSP_PYTHON", &server);
        assert_eq!(
            capture(
                "edit_file",
                &json!({"path": "code.py", "edits": "x"}),
                &env.runtime
            )
            .len(),
            1
        );
        std::env::remove_var("VIBECODE3_LSP_PYTHON");

        // No executable configured: nothing captured.
        assert!(capture(
            "write_file",
            &json!({"path": "code.py", "content": "x = 2\n"}),
            &env.runtime
        )
        .is_empty());

        // Non-executable or relative values are ignored.
        let plain = root.join("plain.txt");
        fs::write(&plain, "x").unwrap();
        std::env::set_var("VIBECODE2_LSP_PYTHON", &plain);
        assert!(capture(
            "write_file",
            &json!({"path": "code.py", "content": "x = 2\n"}),
            &env.runtime
        )
        .is_empty());
        std::env::set_var("VIBECODE2_LSP_PYTHON", "mock-lsp.py");
        assert!(capture(
            "write_file",
            &json!({"path": "code.py", "content": "x = 2\n"}),
            &env.runtime
        )
        .is_empty());
        std::env::remove_var("VIBECODE2_LSP_PYTHON");

        // Unknown extensions and unknown tools capture nothing.
        std::env::set_var("VIBECODE2_LSP_PYTHON", &server);
        assert!(capture(
            "write_file",
            &json!({"path": "notes.txt", "content": "x"}),
            &env.runtime
        )
        .is_empty());
        assert!(capture("run_shell", &json!({"command": "ls"}), &env.runtime).is_empty());

        // Plan mode and a disabled project_diagnostics both opt out.
        let mut plan_env = harness(root);
        plan_env.runtime.permission = ExecutionMode::Plan;
        assert!(capture(
            "write_file",
            &json!({"path": "code.py", "content": "x"}),
            &plan_env.runtime
        )
        .is_empty());
        let mut disabled_env = harness(root);
        let mut disabled = std::collections::HashSet::new();
        disabled.insert("project_diagnostics".to_string());
        disabled_env.runtime.disabled_tools = Arc::new(disabled);
        assert!(capture(
            "write_file",
            &json!({"path": "code.py", "content": "x"}),
            &disabled_env.runtime
        )
        .is_empty());

        // Files outside the workspace are never compared: the workspace is
        // the fresh `ws` subfolder, the file sits next to it.
        let mut escaped = harness(root);
        escaped.runtime.workspace = root.join("ws");
        fs::create_dir_all(root.join("ws")).unwrap();
        assert!(capture(
            "write_file",
            &json!({"path": root.join("code.py").to_string_lossy(), "content": "x"}),
            &escaped.runtime
        )
        .is_empty());

        // A file that does not exist yet still captures (empty original)
        // — a tool about to create it.
        let docs = capture(
            "write_file",
            &json!({"path": "fresh.py", "content": "x = 1\n"}),
            &env.runtime,
        );
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].original, "");

        // apply_patch captures at most 8 files from the diff headers.
        let mut headers = String::new();
        for i in 0..10 {
            headers.push_str(&format!(
                "--- a/f{i}.py\n+++ b/f{i}.py\n@@ -1 +1 @@\n-x\n+y\n"
            ));
        }
        let docs = capture("apply_patch", &json!({"patch": headers}), &env.runtime);
        assert_eq!(docs.len(), 8, "patch paths are capped at 8");

        std::env::remove_var("VIBECODE2_LSP_PYTHON");
    }

    #[tokio::test]
    async fn lsp_annotation_appends_after_a_successful_edit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let server = root.join("mock-lsp.py");
        make_executable_script(&server, MOCK_LSP_PY);
        std::env::set_var("VIBECODE2_LSP_RUST", &server);
        fs::write(root.join("a.rs"), "let a = 1\n").unwrap();

        let env = harness(root);
        let cancel = CancellationToken::new();
        // read-before-edit gate for edit_file.
        let read = execute_tool("read_file", r#"{"path": "a.rs"}"#, &env.runtime, &cancel).await;
        assert!(!read.is_error, "read: {}", read.content);
        let outcome = execute_tool(
            "edit_file",
            r#"{"path": "a.rs", "edits": "<<<<<<< SEARCH\nlet a = 1\n=======\nlet a = 2\n>>>>>>> REPLACE"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        std::env::remove_var("VIBECODE2_LSP_RUST");
        assert!(!outcome.is_error, "edit: {}", outcome.content);
        assert!(
            outcome.content.contains("[auto diagnostics]"),
            "content: {}",
            outcome.content
        );
        assert!(
            outcome.content.contains("a.rs:2:3: new error"),
            "content: {}",
            outcome.content
        );
        assert!(
            !outcome.content.contains("old error"),
            "pre-existing diagnostics are suppressed, content: {}",
            outcome.content
        );
    }

    #[tokio::test]
    async fn lsp_annotation_skips_errors_and_unrelated_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let server = root.join("mock-lsp.py");
        make_executable_script(&server, MOCK_LSP_PY);
        // Owns VIBECODE2_LSP_SWIFT so it cannot race the .rust annotation
        // test running in parallel.
        std::env::set_var("VIBECODE2_LSP_SWIFT", &server);
        fs::write(root.join("a.swift"), "let a = 1\n").unwrap();
        fs::write(root.join("b.txt"), "text\n").unwrap();

        let env = harness(root);
        let cancel = CancellationToken::new();
        // A failed edit annotates nothing even though the file is captured.
        let failed = execute_tool(
            "edit_file",
            r#"{"path": "a.swift", "edits": "<<<<<<< SEARCH\nno such line\n=======\nx\n>>>>>>> REPLACE"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(failed.is_error);
        assert!(
            !failed.content.contains("[auto diagnostics]"),
            "content: {}",
            failed.content
        );

        // An edit that touches no captured document appends nothing: the
        // capture only matched a.swift, the edit rewrote b.txt.
        let read = execute_tool("read_file", r#"{"path": "b.txt"}"#, &env.runtime, &cancel).await;
        assert!(!read.is_error);
        let outcome = execute_tool(
            "edit_file",
            r#"{"path": "b.txt", "edits": "<<<<<<< SEARCH\ntext\n=======\nother text\n>>>>>>> REPLACE"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "edit: {}", outcome.content);
        assert!(
            !outcome.content.contains("[auto diagnostics]"),
            "content: {}",
            outcome.content
        );
        std::env::remove_var("VIBECODE2_LSP_SWIFT");
    }

    // ── pure parsing tests ──

    #[test]
    fn framing_round_trips_and_holds_partial_frames() {
        let one = encode_frame(br#"{"a":1}"#);
        let two = encode_frame(br#"{"b":2}"#);
        let mut buffer = one.clone();
        buffer.extend_from_slice(&two[..12]); // partial second frame
        let messages = decode_frames(&mut buffer);
        assert_eq!(messages, vec![b"{\"a\":1}".to_vec()]);
        assert_eq!(&buffer[..], &two[..12], "partial tail stays buffered");
        buffer.extend_from_slice(&two[12..]);
        let messages = decode_frames(&mut buffer);
        assert_eq!(messages, vec![b"{\"b\":2}".to_vec()]);
        assert!(buffer.is_empty());
    }

    #[test]
    fn framing_strips_invalid_headers_and_caps_absurd_lengths() {
        // No Content-Length at all: header is stripped, not awaited.
        let mut buffer = b"Content-Type: bogus\r\n\r\nrest".to_vec();
        assert!(decode_frames(&mut buffer).is_empty());
        assert_eq!(&buffer[..], b"rest");

        // Absurd Content-Length must not pin the decoder.
        let mut buffer = b"Content-Length: 99999999999999\r\n\r\n".to_vec();
        assert!(decode_frames(&mut buffer).is_empty());
        assert!(buffer.is_empty());

        // Negative / non-numeric lengths are invalid too.
        let mut buffer = b"Content-Length: -5\r\n\r\n".to_vec();
        assert!(decode_frames(&mut buffer).is_empty());
        assert!(buffer.is_empty());
    }

    #[test]
    fn issue_keys_flatten_messages_and_describe_fields() {
        let value = json!({
            "range": {"start": {"line": 3, "character": 7}, "end": {"line": 3, "character": 9}},
            "message": "multi\nline\nmessage",
            "severity": 1,
            "code": "E42",
            "source": "mock"
        });
        let issue = Issue::parse(&value).expect("parses");
        assert_eq!(issue.line, 4);
        assert_eq!(issue.column, 8);
        assert_eq!(issue.message, "multi line message");
        assert_eq!(issue.key, "mock:E42:1:multi line message");

        // Missing source/code/severity describe as empty strings; a
        // message-less diagnostic does not parse.
        let bare = json!({
            "range": {"start": {"line": 0, "character": 0}},
            "message": "m"
        });
        let issue = Issue::parse(&bare).expect("parses");
        assert_eq!(issue.key, ":::m");
        assert!(Issue::parse(&json!({
            "range": {"start": {"line": 0, "character": 0}}
        }))
        .is_none());
        // Negative positions are refused (Swift guards row/col >= 0).
        let negative = json!({
            "range": {"start": {"line": -1, "character": 0}},
            "message": "m"
        });
        assert!(Issue::parse(&negative).is_none());
    }

    #[test]
    fn diff_matches_occurrences_not_positions() {
        let before = [Issue {
            line: 1,
            column: 1,
            message: "moved".into(),
            key: "s:c:1:moved".into(),
        }];
        let after = [
            Issue {
                line: 10,
                column: 4,
                message: "moved".into(),
                key: "s:c:1:moved".into(),
            },
            Issue {
                line: 12,
                column: 2,
                message: "extra".into(),
                key: "s:c:2:extra".into(),
            },
        ];
        let out = diff_new_issues(Path::new("/w/file.ts"), &before, &after);
        // The moved occurrence is suppressed; only the new one is left,
        // reported against the file's basename with 1-based positions.
        assert_eq!(out, vec!["file.ts:12:2: extra".to_string()]);
    }
}
