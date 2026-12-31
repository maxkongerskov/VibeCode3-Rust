//! Long-running MCP tool tasks (`tools/call` with `task:{ttl}` →
//! `tasks/get` / `tasks/result` / `tasks/cancel` polling), ported from
//! VibeCode2's `src/main/mcp-tasks.ts` (the `mcp:task:*` IPC surface the
//! Settings → MCP "Long-running tasks" panel drives).
//!
//! The TS feature ran each task against its **own** MCP connection — a
//! spawned stdio child or a streamable-HTTP endpoint — independent of
//! the engine session's per-turn MCP pool. This port keeps that shape: a
//! registry of task records, one runner per task, `mcp:task:update`
//! records pushed through a caller-supplied sink (the shell forwards
//! them to the renderer), and the TS semantics verbatim:
//!
//! | behaviour                                  | TS (mcp-tasks.ts)       |
//! |--------------------------------------------|--------------------------|
//! | registry prune target (checked pre-insert) | `MAX_TASKS = 30`        |
//! | stdio task-acceptance deadline             | `INITIAL_TIMEOUT_MS`    |
//! | background polling window                  | `MAX_POLL_MS`           |
//! | poll interval                              | `POLL_INTERVAL_MS`      |
//! | stdio per-request timeout (inline `8000`)  | 8 s                      |
//! | cancel grace on an unresponsive server      | 1.2 s (inline)          |
//! | `tools/call` task TTL sent to the server   | `task: {ttl: 300_000}`  |
//! | stdio request ids start at                 | `4`                      |
//! | http request ids start at                  | `1`                      |
//!
//! Deviations, each noted at its site:
//! - JS `Date.now()` stamps become `SystemTime` ms; poll windows use
//!   `tokio::time::Instant` (monotonic — and lets tests shrink them;
//!   see [`TaskTiming`]).
//! - Node's `child.kill()` sends SIGTERM; tokio's `start_kill()` sends
//!   SIGKILL. Either way the child is terminated and its exit is
//!   reported through the same watcher.
//! - Node's fetch has no explicit timeout (undici's 300 s headers/body
//!   default applies); the HTTP transport pins the same 300 s.
//! - The TS `authorizationHeader` option refreshed stale tokens using
//!   the TS token file's stored token endpoint. The Swift-format
//!   credential the harness stores has no endpoints (see `mcp_oauth`),
//!   so the shell-provided header callback serves fresh tokens only —
//!   the same limitation `mcp:oauth:status` already documents.
//! - The TS stdio `setInterval` poll could overlap a slow `tasks/get`
//!   with the next tick; the port polls sequentially (request, then the
//!   interval sleep), which yields the same observable sequence whenever
//!   requests answer inside the interval.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

// ───────────────────── TS constants (src/main/mcp-tasks.ts) ─────────────────────

/// TS `MAX_TASKS` — the registry prune target. The TS pruned **before**
/// inserting the new record (`emit(record); prune(); start…`), so the
/// registry holds at most `MAX_TASKS + 1` entries.
pub const MAX_TASKS: usize = 30;

/// TS `INITIAL_TIMEOUT_MS` — stdio: how long the server has to accept
/// the task (initialize → tools/call → task id) before the start fails.
const INITIAL_TIMEOUT_MS: u64 = 15_000;

/// TS `MAX_POLL_MS` — the background `tasks/get` polling window.
const MAX_POLL_MS: u64 = 120_000;

/// TS `POLL_INTERVAL_MS` — delay between `tasks/get` polls.
const POLL_INTERVAL_MS: u64 = 700;

/// TS stdio `request()` inline timeout — `setTimeout(..., 8000)`.
const REQUEST_TIMEOUT_MS: u64 = 8_000;

/// TS stdio `control.cancel` inline guard — `setTimeout(..., 1200)`.
const CANCEL_GRACE_MS: u64 = 1_200;

/// Node fetch (undici) default headers/body timeout — the TS HTTP
/// transport set no explicit per-request timeout, so 300 s applies.
const HTTP_REQUEST_TIMEOUT_MS: u64 = 300_000;

/// TS `tools/call` `task.ttl` — the 300 000 ms (five minutes) of
/// server-side task lifetime the runner asks for.
const TASK_TTL_MS: u64 = 300_000;

/// TS `randomBytes(6).toString('hex')` — the record id random part.
const RECORD_ID_RANDOM_BYTES: usize = 6;

/// TS `statusMessage` clamp — `.slice(0, 500)`.
const STATUS_MESSAGE_MAX_CHARS: usize = 500;

/// TS `contentToText` clamp — `.slice(0, 8000)`.
const CONTENT_TEXT_MAX_CHARS: usize = 8_000;

/// The TS `initialize` handshake body. mcp-tasks.ts sent its own client
/// info — not the harness-wide `CLIENT_NAME`.
fn initialize_params() -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": {"name": "VibeCode2", "version": "0.0.1"}
    })
}

// ───────────────────────────── types ─────────────────────────────

/// TS `McpTaskStatus` — `'running' | 'completed' | 'failed' | 'cancelled'`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpTaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl McpTaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// TS `McpTaskRecord` / renderer `McpTaskView`: what the registry keeps
/// and every `mcp:task:update` event carries. Optional fields are
/// omitted (not null) when unset, matching the TS spread of `undefined`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTaskRecord {
    pub id: String,
    pub server_id: String,
    pub tool: String,
    pub status: McpTaskStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub started_at: u64,
    pub updated_at: u64,
}

/// TS `McpTaskStartResult` — the `mcp:task:start` reply. The TS included
/// `task` whenever the runner produced a record view and `error` only
/// when one existed.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTaskStartResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<McpTaskRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl McpTaskStartResult {
    fn err(error: String) -> Self {
        Self {
            ok: false,
            task: None,
            error: Some(error),
        }
    }
}

/// The validated `McpTaskServer` a start request carries — the TS
/// handler rebuilt the renderer's spec (string-only args, ≤64 of them;
/// string-pair env, ≤40) before touching a transport.
#[derive(Debug, Clone)]
pub struct McpTaskServer {
    pub id: String,
    pub transport: McpTaskTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTaskTransport {
    Stdio,
    Http,
}

/// Where `mcp:task:update` records go — the shell forwards them to the
/// renderer; tests collect them.
pub type TaskEventSink = Arc<dyn Fn(&McpTaskRecord) + Send + Sync>;

/// TS `options.authorizationHeader(serverId, url)`: the bearer header
/// for an HTTP server, resolved by the shell from the OAuth token store.
/// Sync here because the shell's read is a local file lookup (the TS
/// version could also refresh over the network — see the module doc).
pub type TaskAuthorizationHeader = Arc<dyn Fn(&str, Option<&str>) -> Option<String> + Send + Sync>;

/// The runner's deadlines. Production uses the TS values verbatim;
/// tests inject tighter ones so 120 s windows do not stall CI. This is
/// a timing seam only — no behaviour branch reads it differently.
#[derive(Debug, Clone, Copy)]
struct TaskTiming {
    request_timeout_ms: u64,
    initial_timeout_ms: u64,
    poll_interval_ms: u64,
    max_poll_ms: u64,
    cancel_grace_ms: u64,
}

impl Default for TaskTiming {
    fn default() -> Self {
        Self {
            request_timeout_ms: REQUEST_TIMEOUT_MS,
            initial_timeout_ms: INITIAL_TIMEOUT_MS,
            poll_interval_ms: POLL_INTERVAL_MS,
            max_poll_ms: MAX_POLL_MS,
            cancel_grace_ms: CANCEL_GRACE_MS,
        }
    }
}

// ───────────────────── pure helpers (TS module scope) ─────────────────────

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// TS `randomBytes(6).toString('hex')` — the `mcptask-` id suffix.
fn new_record_id() -> String {
    let mut bytes = [0u8; RECORD_ID_RANDOM_BYTES];
    let _ = getrandom::getrandom(&mut bytes);
    format!("mcptask-{}", hex::encode(bytes))
}

/// JS `String.prototype.slice(0, n)`: bounded by characters (JS slices
/// UTF-16 code units; chars never split what JS would keep whole for
/// BMP text, and the bound is about size).
fn clamp_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// TS `contentToText`: join a tool result's text parts, fall back to
/// the serialized `structuredContent`, cap at 8000.
pub fn content_to_text(result: Option<&Value>) -> String {
    let Some(value) = result else {
        return String::new();
    };
    if !value.is_object() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(content) = value.get("content").and_then(Value::as_array) {
        for item in content {
            // TS: `typeof item?.text === 'string' ? item.text :
            // item?.type ? `[${item.type}]` : ''` then `.filter(Boolean)`
            // — empty strings drop out.
            if let Some(text) = item.get("text").and_then(|value| value.as_str()) {
                if !text.is_empty() {
                    parts.push(text.to_string());
                }
                continue;
            }
            match item.get("type") {
                Some(Value::String(kind)) if !kind.is_empty() => {
                    parts.push(format!("[{kind}]"));
                }
                // `${item.type}` of a JSON number/true interpolates the
                // same way; false/null are falsy and drop out.
                Some(Value::Number(number)) => parts.push(format!("[{number}]")),
                Some(Value::Bool(true)) => parts.push("[true]".to_string()),
                Some(Value::Object(_)) => parts.push("[object Object]".to_string()),
                _ => {}
            }
        }
    }
    if !parts.is_empty() {
        return clamp_chars(&parts.join("\n"), CONTENT_TEXT_MAX_CHARS);
    }
    if let Some(structured) = value.get("structuredContent") {
        // TS checks `!== undefined`; in JSON a present key (even null)
        // passes, and JSON.stringify(null) is "null".
        return clamp_chars(
            &serde_json::to_string(structured).unwrap_or_default(),
            CONTENT_TEXT_MAX_CHARS,
        );
    }
    String::new()
}

/// TS `rpcError(response)`: `error.message` when the JSON-RPC response
/// carries an error, else nothing. (The TS also handled `undefined` —
/// "MCP server did not answer." — but every ported request path
/// resolves a value, including the "stopped" and "timed out" fills.)
fn rpc_error(response: &Value) -> Option<String> {
    response.get("error").map(|error| {
        error
            .get("message")
            .and_then(|value| value.as_str())
            .unwrap_or("MCP error.")
            .to_string()
    })
}

/// One `update(record, patch)` — TS spread objects where a missing key
/// meant "keep the old value". `clear_error` models the one site that
/// assigns `error: undefined` (finishing cancelled at accept time).
#[derive(Default)]
struct Patch {
    task_id: Option<String>,
    progress: Option<f64>,
    status_message: Option<String>,
    result: Option<String>,
    error: Option<String>,
    clear_error: bool,
}

impl Patch {
    fn apply(&self, record: &mut McpTaskRecord) {
        if let Some(task_id) = &self.task_id {
            record.task_id = Some(task_id.clone());
        }
        if let Some(progress) = self.progress {
            record.progress = Some(progress);
        }
        if let Some(message) = &self.status_message {
            record.status_message = Some(message.clone());
        }
        if let Some(result) = &self.result {
            record.result = Some(result.clone());
        }
        if let Some(error) = &self.error {
            record.error = Some(error.clone());
        }
        if self.clear_error {
            record.error = None;
        }
    }

    /// The patch a `tasks/get` status body contributes — progress when
    /// the transport's check accepts it, statusMessage clamped to 500.
    fn from_task_status(task: &Value, require_finite_progress: bool) -> Self {
        let mut patch = Self::default();
        if let Some(progress) = task.get("progress").and_then(Value::as_f64) {
            // stdio polls check Number.isFinite; the http loop only
            // typeof === 'number' — both preserved.
            if !require_finite_progress || progress.is_finite() {
                patch.progress = Some(progress);
            }
        }
        if let Some(message) = task.get("statusMessage").and_then(|value| value.as_str()) {
            patch.status_message = Some(clamp_chars(message, STATUS_MESSAGE_MAX_CHARS));
        }
        patch
    }
}

// ─────────────────── start-request validation (TS handler) ───────────────────

/// The TS `mcp:task:start` argument validation, error messages
/// verbatim, in the TS order: non-object server → "No MCP server
/// selected."; missing id/transport → "Choose a valid MCP server.";
/// empty or over-long tool → "Enter a tool name."; stdio without a
/// command → "That stdio server has no command."; non-http(s) URL →
/// "That server has no http(s) URL."; sse → "Task runner supports
/// stdio and streamable HTTP servers."; bad args → "Tool arguments
/// must be valid JSON." / "Tool arguments must be a JSON object.".
pub fn parse_start_request(
    raw_server: Option<&Value>,
    raw_tool: Option<&Value>,
    raw_args: Option<&Value>,
) -> Result<(McpTaskServer, String, serde_json::Map<String, Value>), String> {
    let Some(candidate) = raw_server.and_then(Value::as_object) else {
        return Err("No MCP server selected.".to_string());
    };
    let id = candidate
        .get("id")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .unwrap_or_default();
    let transport = match candidate.get("transport").and_then(|value| value.as_str()) {
        Some("stdio") => Some(McpTaskTransport::Stdio),
        Some("http") | Some("sse") => Some(McpTaskTransport::Http),
        _ => None,
    };
    let tool = raw_tool
        .and_then(|value| value.as_str())
        .map(str::trim)
        .unwrap_or_default();
    if id.is_empty() || transport.is_none() {
        return Err("Choose a valid MCP server.".to_string());
    }
    if tool.is_empty() || tool.chars().count() > 200 {
        return Err("Enter a tool name.".to_string());
    }
    let command = candidate.get("command").and_then(|value| value.as_str());
    let url = candidate.get("url").and_then(|value| value.as_str());
    match transport {
        Some(McpTaskTransport::Stdio) => {
            if command.map(str::trim).unwrap_or_default().is_empty() {
                return Err("That stdio server has no command.".to_string());
            }
        }
        Some(McpTaskTransport::Http) => {
            let url = url.unwrap_or_default();
            let lower = url.to_ascii_lowercase();
            if !lower.starts_with("http://") && !lower.starts_with("https://") {
                return Err("That server has no http(s) URL.".to_string());
            }
        }
        None => unreachable!("transport checked above"),
    }
    // TS rejects sse explicitly, after the URL check.
    if candidate.get("transport").and_then(|value| value.as_str()) == Some("sse") {
        return Err("Task runner supports stdio and streamable HTTP servers.".to_string());
    }
    let mut arguments = serde_json::Map::new();
    match raw_args {
        None | Some(Value::Null) => {}
        Some(Value::String(raw)) if raw.is_empty() => {}
        Some(Value::String(raw)) => {
            let parsed: Value = serde_json::from_str(raw)
                .map_err(|_| "Tool arguments must be valid JSON.".to_string())?;
            if !parsed.is_object() {
                return Err("Tool arguments must be a JSON object.".to_string());
            }
            arguments = parsed.as_object().cloned().unwrap_or_default();
        }
        Some(value) => {
            if !value.is_object() {
                return Err("Tool arguments must be a JSON object.".to_string());
            }
            arguments = value.as_object().cloned().unwrap_or_default();
        }
    }
    let env: Vec<(String, String)> = candidate
        .get("env")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let object = entry.as_object()?;
                    let name = object.get("name").and_then(|value| value.as_str())?;
                    let value = object.get("value").and_then(|value| value.as_str())?;
                    Some((name.to_string(), value.to_string()))
                })
                .take(40)
                .collect()
        })
        .unwrap_or_default();
    let args: Vec<String> = candidate
        .get("args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .take(64)
                .collect()
        })
        .unwrap_or_default();
    Ok((
        McpTaskServer {
            id: id.to_string(),
            transport: transport.unwrap_or(McpTaskTransport::Stdio),
            command: command.map(str::to_string),
            args,
            url: url.map(str::to_string),
            env,
        },
        tool.to_string(),
        arguments,
    ))
}

// ───────────────────────────── registry ─────────────────────────────

/// One registered task: its record plus the live control handle while a
/// runner owns it. (The TS kept the control in the map forever; its
/// `cancel` was only reachable through the running check, so leaving
/// the handle in place is equivalent.) `seq` is the insertion order —
/// JS `Map` iteration kept it, so `list` uses it as the
/// `startedAt` tiebreak exactly like V8's stable sort over Map values.
struct TaskEntry {
    record: Mutex<McpTaskRecord>,
    control: Mutex<Option<Control>>,
    seq: u64,
}

fn next_entry_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::SeqCst)
}

impl TaskEntry {
    fn new(record: McpTaskRecord) -> Arc<Self> {
        Arc::new(Self {
            record: Mutex::new(record),
            control: Mutex::new(None),
            seq: next_entry_seq(),
        })
    }

    fn with_record<R>(&self, apply: impl FnOnce(&mut McpTaskRecord) -> R) -> R {
        let mut record = self.record.lock().unwrap();
        apply(&mut record)
    }

    fn status(&self) -> McpTaskStatus {
        self.with_record(|record| record.status)
    }
}

#[derive(Clone)]
enum Control {
    Stdio(Arc<StdioShared>),
    Http(Arc<HttpShared>),
}

impl Control {
    /// TS `TaskControl.cancel()` — transport-specific; the IPC cancel
    /// wraps this with the running check and its own status update.
    fn cancel(&self) {
        match self {
            Self::Stdio(shared) => cancel_stdio(Arc::clone(shared)),
            Self::Http(shared) => cancel_http(Arc::clone(shared)),
        }
    }
}

/// The task registry — the TS `registerMcpTaskIpc` closure state: the
/// `tasks` map, the window event sink and the OAuth header hook.
pub struct McpTaskRunner {
    http: reqwest::Client,
    emit: TaskEventSink,
    authorization_header: TaskAuthorizationHeader,
    tasks: Mutex<HashMap<String, Arc<TaskEntry>>>,
    timing: TaskTiming,
}

impl McpTaskRunner {
    /// Production construction — TS timings.
    pub fn new(
        http: reqwest::Client,
        emit: TaskEventSink,
        authorization_header: TaskAuthorizationHeader,
    ) -> Arc<Self> {
        Arc::new(Self {
            http,
            emit,
            authorization_header,
            tasks: Mutex::new(HashMap::new()),
            timing: TaskTiming::default(),
        })
    }

    /// Test construction with shrunken deadlines (see [`TaskTiming`]).
    #[cfg(test)]
    fn new_with_timing(
        http: reqwest::Client,
        emit: TaskEventSink,
        authorization_header: TaskAuthorizationHeader,
        timing: TaskTiming,
    ) -> Arc<Self> {
        Arc::new(Self {
            http,
            emit,
            authorization_header,
            tasks: Mutex::new(HashMap::new()),
            timing,
        })
    }

    /// TS `mcp:task:start` — validate, create the record, emit it,
    /// prune, then hand off to the transport runner. The returned
    /// future resolves like the TS start promise: at task acceptance
    /// (`{ok: true, task}`), or at the terminal status when the task
    /// ends before acceptance.
    pub async fn start(
        runner: &Arc<Self>,
        raw_server: Option<&Value>,
        raw_tool: Option<&Value>,
        raw_args: Option<&Value>,
    ) -> McpTaskStartResult {
        let (server, tool, arguments) = match parse_start_request(raw_server, raw_tool, raw_args) {
            Ok(parsed) => parsed,
            Err(error) => return McpTaskStartResult::err(error),
        };
        let now = now_ms();
        let record = McpTaskRecord {
            id: new_record_id(),
            server_id: server.id.clone(),
            tool: tool.clone(),
            status: McpTaskStatus::Running,
            task_id: None,
            progress: None,
            status_message: None,
            result: None,
            error: None,
            started_at: now,
            updated_at: now,
        };
        (runner.emit)(&record);
        runner.prune();
        match server.transport {
            McpTaskTransport::Stdio => start_stdio(runner, server, tool, arguments, record).await,
            McpTaskTransport::Http => start_http(runner, server, tool, arguments, record).await,
        }
    }

    /// TS `mcp:task:cancel`: false for unknown ids or tasks no longer
    /// running; otherwise cancel, set the status, emit, true.
    pub fn cancel(&self, raw_id: Option<&str>) -> bool {
        let id = raw_id.unwrap_or_default();
        let entry = {
            let tasks = self.tasks.lock().unwrap();
            match tasks.get(id) {
                Some(entry) => Arc::clone(entry),
                None => return false,
            }
        };
        if entry.status() != McpTaskStatus::Running {
            return false;
        }
        let control = entry.control.lock().unwrap().clone();
        // TS: `control.cancel(); update(control.record, {status:'cancelled'})`
        // — the stdio control's own finish lands after this update, so
        // cancelled is emitted before (and possibly again after) the
        // server-side cancel settles, exactly like the TS.
        if let Some(control) = control {
            control.cancel();
        }
        self.update_entry(&entry, |record| {
            record.status = McpTaskStatus::Cancelled;
        });
        true
    }

    /// TS `mcp:task:list` — records sorted by `startedAt` descending,
    /// insertion order breaking `startedAt` ties (JS Map iteration +
    /// V8's stable sort).
    pub fn list(&self) -> Vec<McpTaskRecord> {
        let tasks = self.tasks.lock().unwrap();
        let mut records: Vec<(u64, McpTaskRecord)> = tasks
            .values()
            .map(|entry| (entry.seq, entry.with_record(|record| record.clone())))
            .collect();
        records.sort_by(|(seq_a, a), (seq_b, b)| {
            b.started_at.cmp(&a.started_at).then(seq_a.cmp(seq_b))
        });
        records.into_iter().map(|(_, record)| record).collect()
    }

    /// TS `mcp:task:clear` — drop finished records, keep running ones,
    /// always true.
    pub fn clear(&self) -> bool {
        let mut tasks = self.tasks.lock().unwrap();
        tasks.retain(|_, entry| entry.status() == McpTaskStatus::Running);
        true
    }

    /// TS `dispose()`'s cancel sweep (the shell calls this when the main
    /// window goes away): cancel every still-running task so stdio
    /// children are stopped and their servers see `tasks/cancel`.
    pub fn cancel_all(&self) {
        let entries: Vec<Arc<TaskEntry>> = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .values()
                .filter(|entry| entry.status() == McpTaskStatus::Running)
                .map(Arc::clone)
                .collect()
        };
        for entry in entries {
            let control = entry.control.lock().unwrap().clone();
            if let Some(control) = control {
                control.cancel();
            }
        }
    }

    /// TS `update(record, patch)` — apply, stamp `updatedAt`, emit.
    fn update_entry(&self, entry: &Arc<TaskEntry>, apply: impl FnOnce(&mut McpTaskRecord)) {
        let record = entry.with_record(|record| {
            apply(record);
            record.updated_at = now_ms();
            record.clone()
        });
        (self.emit)(&record);
    }

    /// TS `prune()` — while over `MAX_TASKS`, drop finished records
    /// oldest-updated-first. Called before the new record is inserted,
    /// exactly like the TS order (`emit(record); prune(); start…` — the
    /// record only enters the map inside the transport runner).
    fn prune(&self) {
        let mut tasks = self.tasks.lock().unwrap();
        if tasks.len() <= MAX_TASKS {
            return;
        }
        let mut finished: Vec<(String, u64)> = tasks
            .iter()
            .filter(|(_, entry)| entry.status() != McpTaskStatus::Running)
            .map(|(id, entry)| (id.clone(), entry.with_record(|record| record.updated_at)))
            .collect();
        finished.sort_by_key(|(_, updated_at)| *updated_at);
        let mut victim = finished.into_iter();
        while tasks.len() > MAX_TASKS {
            let Some((id, _)) = victim.next() else {
                break;
            };
            tasks.remove(&id);
        }
    }

    fn insert_entry(&self, entry: &Arc<TaskEntry>) {
        let id = entry.with_record(|record| record.id.clone());
        self.tasks.lock().unwrap().insert(id, Arc::clone(entry));
    }
}

// ───────────────────────── stdio transport ─────────────────────────
//
// TS `startStdio`: one spawned child per task, newline-delimited
// JSON-RPC on stdin/stdout, a pending-request map with an 8 s timeout,
// a 15 s acceptance timer, a 1.2 s cancel grace and an exit watcher.

struct StdioShared {
    runner: Arc<McpTaskRunner>,
    entry: Arc<TaskEntry>,
    child: AsyncMutex<Option<Child>>,
    stdin: AsyncMutex<Option<ChildStdin>>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    next_id: AtomicI64,
    settled: AtomicBool,
    start_resolved: AtomicBool,
    start_tx: AsyncMutex<Option<oneshot::Sender<McpTaskStartResult>>>,
    initial_timer: AsyncMutex<Option<tokio::task::AbortHandle>>,
    poll_started_at: Mutex<Option<tokio::time::Instant>>,
}

impl StdioShared {
    /// TS `request(method, params)`: id from the counter (starting at 4),
    /// the 8 s timeout fill, pending-map resolution by the stdout reader.
    async fn request(&self, method: &str, params: Value) -> Value {
        let request_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(request_id, tx);
        let pending = Arc::clone(&self.pending);
        let timeout_ms = self.runner.timing.request_timeout_ms;
        let timeout_fill = json!({"error": {"message": format!("MCP {method} timed out.")}});
        let timeout_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
            if let Some(sender) = pending.lock().unwrap().remove(&request_id) {
                let _ = sender.send(timeout_fill);
            }
        });
        let payload = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
            "params": params
        });
        let write_result = {
            let mut stdin = self.stdin.lock().await;
            match stdin.as_mut() {
                Some(stdin) => match stdin
                    .write_all(format!("{}\n", payload).as_bytes())
                    .await
                {
                    Ok(()) => stdin.flush().await,
                    Err(error) => Err(error),
                },
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "MCP server is not accepting input.",
                )),
            }
        };
        if write_result.is_err() {
            // TS: clear the timer, drop the pending entry, answer with
            // the "not accepting input" fill.
            timeout_task.abort();
            self.pending.lock().unwrap().remove(&request_id);
            return json!({"error": {"message": "MCP server is not accepting input."}});
        }
        // The reader (or a stop/timeout) resolves the oneshot; the timer
        // is cleared on resolution like the TS clearTimeout.
        let response = rx.await;
        timeout_task.abort();
        response.unwrap_or_else(|_| json!({"error": {"message": "MCP server stopped."}}))
    }

    /// TS `finishStart(result)` — resolve the start promise once and
    /// clear the initial timer.
    async fn finish_start(&self, result: McpTaskStartResult) {
        if self.start_resolved.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(handle) = self.initial_timer.lock().await.take() {
            handle.abort();
        }
        if let Some(sender) = self.start_tx.lock().await.take() {
            let _ = sender.send(result);
        }
    }

    /// TS `finish(status, patch)` — settle, update, stop the child,
    /// resolve start.
    async fn finish(&self, status: McpTaskStatus, patch: Patch) {
        if self.settled.swap(true, Ordering::SeqCst) {
            return;
        }
        self.runner.update_entry(&self.entry, |record| {
            patch.apply(record);
            record.status = status;
        });
        self.stop_child().await;
        let view = self.entry.with_record(|record| record.clone());
        let error = view.error.clone();
        self.finish_start(McpTaskStartResult {
            ok: status == McpTaskStatus::Completed,
            task: Some(view),
            error,
        })
        .await;
    }

    /// TS `stopChild()` — clear the initial timer, fail pending
    /// requests with the "stopped" fill, close stdin, kill the child
    /// (best effort).
    async fn stop_child(&self) {
        if let Some(handle) = self.initial_timer.lock().await.take() {
            handle.abort();
        }
        let stopped = json!({"error": {"message": "MCP server stopped."}});
        let senders: Vec<oneshot::Sender<Value>> = {
            let mut pending = self.pending.lock().unwrap();
            pending.drain().map(|(_, sender)| sender).collect()
        };
        for sender in senders {
            let _ = sender.send(stopped.clone());
        }
        self.stdin.lock().await.take();
        if let Some(mut child) = self.child.lock().await.take() {
            // Node's kill() sends SIGTERM; tokio's start_kill() sends
            // SIGKILL. Either way the child is terminated and its exit
            // is observable through the same watcher.
            let _ = child.start_kill();
        }
    }
}

/// TS `control.cancel` — fire `tasks/cancel` at the server (with the
/// task id or the empty string when the server never issued one), finish
/// cancelled when it answers or after the 1.2 s grace, whichever first
/// (`finish` is settled-guarded).
fn cancel_stdio(shared: Arc<StdioShared>) {
    if shared.settled.load(Ordering::SeqCst) {
        return;
    }
    let task_id = shared
        .entry
        .with_record(|record| record.task_id.clone())
        .unwrap_or_default();
    let grace_ms = shared.runner.timing.cancel_grace_ms;
    let canceler = Arc::clone(&shared);
    tokio::spawn(async move {
        let _ = canceler
            .request("tasks/cancel", json!({"taskId": task_id}))
            .await;
        canceler.finish(McpTaskStatus::Cancelled, Patch::default()).await;
    });
    let grace = Arc::clone(&shared);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(grace_ms)).await;
        grace.finish(McpTaskStatus::Cancelled, Patch::default()).await;
    });
}

async fn start_stdio(
    runner: &Arc<McpTaskRunner>,
    server: McpTaskServer,
    tool: String,
    arguments: serde_json::Map<String, Value>,
    record: McpTaskRecord,
) -> McpTaskStartResult {
    let entry = TaskEntry::new(record);
    let shared = Arc::new(StdioShared {
        runner: Arc::clone(runner),
        entry: Arc::clone(&entry),
        child: AsyncMutex::new(None),
        stdin: AsyncMutex::new(None),
        pending: Arc::new(Mutex::new(HashMap::new())),
        next_id: AtomicI64::new(4),
        settled: AtomicBool::new(false),
        start_resolved: AtomicBool::new(false),
        start_tx: AsyncMutex::new(None),
        initial_timer: AsyncMutex::new(None),
        poll_started_at: Mutex::new(None),
    });
    let (start_tx, start_rx) = oneshot::channel::<McpTaskStartResult>();
    *shared.start_tx.lock().await = Some(start_tx);

    // Spawn with `{...process.env, CUA_DRIVER_RS_TELEMETRY_ENABLED: '0',
    // ...server.env}` — the TS telemetry opt-out so an MCP server
    // wrapping cua-driver does not report.
    let mut command = Command::new(server.command.clone().unwrap_or_default());
    command
        .args(&server.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env_clear()
        .envs(std::env::vars())
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
        .kill_on_drop(true);
    for (name, value) in &server.env {
        command.env(name, value);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            // TS: `update(record, {status:'failed', error})` — with the
            // raw spawn error as the message (Node: "spawn … ENOENT";
            // here the io::Error Display) — and the record never enters
            // the registry (spawn failed before `tasks.set`).
            let message = error.to_string();
            runner.update_entry(&entry, |record| {
                record.status = McpTaskStatus::Failed;
                record.error = Some(message.clone());
            });
            return McpTaskStartResult::err(message);
        }
    };
    // stderr is piped but unread in the TS too; draining it keeps a
    // chatty child from blocking on the pipe (the harness stdio client
    // does the same).
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut stderr = stderr;
            let mut sink = [0u8; 4096];
            loop {
                match tokio::io::AsyncReadExt::read(&mut stderr, &mut sink).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
    }
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    *shared.child.lock().await = Some(child);
    *shared.stdin.lock().await = stdin;
    *entry.control.lock().unwrap() = Some(Control::Stdio(Arc::clone(&shared)));
    runner.insert_entry(&entry);

    if let Some(stdout) = stdout {
        let reader_shared = Arc::clone(&shared);
        tokio::spawn(async move {
            read_stdio_output(stdout, reader_shared).await;
        });
    }
    // Initial timer: 15 s to accept the task.
    {
        let timer_shared = Arc::clone(&shared);
        let timeout_ms = runner.timing.initial_timeout_ms;
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
            if !timer_shared.settled.load(Ordering::SeqCst) {
                timer_shared
                    .finish(
                        McpTaskStatus::Failed,
                        Patch {
                            error: Some("MCP server did not accept the task in time.".into()),
                            ..Patch::default()
                        },
                    )
                    .await;
            }
        })
        .abort_handle();
        *shared.initial_timer.lock().await = Some(handle);
    }

    // The linear driver — the TS async IIFE: initialize →
    // notifications/initialized → tools/call → poll loop. It keeps
    // running after start resolves (the poll tail), so detach it.
    let driver_shared = Arc::clone(&shared);
    tokio::spawn(async move {
        drive_stdio(driver_shared, tool, arguments).await;
    });

    match start_rx.await {
        Ok(result) => result,
        // The driver resolves start on every path through finishStart;
        // a dropped sender means it panicked or was torn down.
        Err(_) => McpTaskStartResult::err("MCP task runner stopped.".to_string()),
    }
}

/// TS `child.stdout.on('data')`: line-buffer, parse JSON, resolve the
/// pending request by id; ignore noise. On EOF the child is gone —
/// report the exit like Node's 'exit' event ("MCP server exited
/// (code).") if nothing settled first.
async fn read_stdio_output(stdout: ChildStdout, shared: Arc<StdioShared>) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            continue; // noisy non-JSON server output is ignored
        };
        if let Some(id) = message.get("id").and_then(Value::as_i64) {
            if let Some(sender) = shared.pending.lock().unwrap().remove(&id) {
                let _ = sender.send(message);
            }
        }
    }
    if shared.settled.load(Ordering::SeqCst) {
        return;
    }
    // EOF: reap the exit code if it lands within a second, then fail
    // the task like Node's exit handler.
    let mut detail = "MCP server exited.".to_string();
    for _ in 0..40 {
        let code = {
            let mut child_guard = shared.child.lock().await;
            match child_guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => Some(status.code()),
                    Ok(None) => None,
                    Err(_) => Some(None),
                },
                None => Some(None),
            }
        };
        if let Some(code) = code {
            if let Some(code) = code {
                detail = format!("MCP server exited ({code}).");
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    shared
        .finish(
            McpTaskStatus::Failed,
            Patch {
                error: Some(detail),
                ..Patch::default()
            },
        )
        .await;
}

/// The stdio driver — the TS async IIFE (initialize →
/// notifications/initialized → tools/call) plus the poll `setInterval`,
/// with the TS checkpoint order.
async fn drive_stdio(shared: Arc<StdioShared>, tool: String, arguments: serde_json::Map<String, Value>) {
    let init = shared.request("initialize", initialize_params()).await;
    if shared.settled.load(Ordering::SeqCst) {
        return;
    }
    if let Some(error) = rpc_error(&init) {
        shared
            .finish(McpTaskStatus::Failed, Patch {
                error: Some(error),
                ..Patch::default()
            })
            .await;
        return;
    }
    {
        // Best effort — a failure here surfaces through the request below.
        let mut stdin = shared.stdin.lock().await;
        if let Some(stdin) = stdin.as_mut() {
            let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            let _ = stdin
                .write_all(format!("{}\n", notification).as_bytes())
                .await;
        }
    }
    let call = shared
        .request(
            "tools/call",
            json!({
                "name": tool,
                "arguments": Value::Object(arguments),
                "task": {"ttl": TASK_TTL_MS}
            }),
        )
        .await;
    if shared.settled.load(Ordering::SeqCst) {
        return;
    }
    if let Some(error) = rpc_error(&call) {
        shared
            .finish(McpTaskStatus::Failed, Patch {
                error: Some(error),
                ..Patch::default()
            })
            .await;
        return;
    }
    let result = call.get("result").cloned().unwrap_or(json!({}));
    let task = result.get("task");
    let task_id = result
        .get("task")
        .and_then(|task| task.get("taskId"))
        .and_then(|value| value.as_str());
    let Some(task_id) = task_id else {
        // No task handle: a plain tool result — completed immediately.
        shared
            .finish(McpTaskStatus::Completed, Patch {
                result: Some(content_to_text(Some(&result))),
                progress: Some(1.0),
                ..Patch::default()
            })
            .await;
        return;
    };
    let status_message = task
        .and_then(|task| task.get("statusMessage"))
        .and_then(|value| value.as_str())
        .map(|message| clamp_chars(message, STATUS_MESSAGE_MAX_CHARS));
    shared.runner.update_entry(&shared.entry, |record| {
        record.task_id = Some(task_id.to_string());
        if let Some(message) = &status_message {
            record.status_message = Some(message.clone());
        }
    });
    let status = task
        .and_then(|task| task.get("status"))
        .and_then(|value| value.as_str())
        .unwrap_or("working");
    if status == "completed" {
        let result_response = shared.request("tasks/result", json!({"taskId": task_id})).await;
        match rpc_error(&result_response) {
            Some(error) => {
                shared
                    .finish(McpTaskStatus::Failed, Patch {
                        error: Some(error),
                        ..Patch::default()
                    })
                    .await;
            }
            None => {
                // TS finishes this path without progress: 1 (only the
                // poll path sets it).
                shared
                    .finish(McpTaskStatus::Completed, Patch {
                        result: Some(content_to_text(result_response.get("result"))),
                        ..Patch::default()
                    })
                    .await;
            }
        }
        return;
    }
    if status == "failed" || status == "cancelled" || status == "canceled" {
        let mut patch = Patch::default();
        if status == "failed" {
            patch.error = Some("MCP task failed.".into());
        } else {
            patch.clear_error = true; // TS assigns `error: undefined`
        }
        shared
            .finish(
                if status == "failed" {
                    McpTaskStatus::Failed
                } else {
                    McpTaskStatus::Cancelled
                },
                patch,
            )
            .await;
        return;
    }
    // Working (or unknown): the task is accepted — resolve start, poll.
    let view = shared.entry.with_record(|record| record.clone());
    shared
        .finish_start(McpTaskStartResult {
            ok: true,
            task: Some(view),
            error: None,
        })
        .await;
    *shared.poll_started_at.lock().unwrap() = Some(tokio::time::Instant::now());
    poll_stdio(Arc::clone(&shared), task_id.to_string()).await;
}

/// TS `poll(taskId)` + `setInterval(poll, 700)`: immediate first poll,
/// then every 700 ms until a terminal status, a `tasks/get` error, or
/// the 120 s background window closes.
async fn poll_stdio(shared: Arc<StdioShared>, task_id: String) {
    let interval = Duration::from_millis(shared.runner.timing.poll_interval_ms);
    let window = Duration::from_millis(shared.runner.timing.max_poll_ms);
    loop {
        if shared.settled.load(Ordering::SeqCst) {
            return;
        }
        let expired = shared
            .poll_started_at
            .lock()
            .unwrap()
            .map(|started_at| started_at.elapsed() > window);
        if expired == Some(true) {
            shared
                .finish(McpTaskStatus::Failed, Patch {
                    error: Some("MCP task exceeded the background time limit.".into()),
                    ..Patch::default()
                })
                .await;
            return;
        }
        let response = shared.request("tasks/get", json!({"taskId": task_id})).await;
        if shared.settled.load(Ordering::SeqCst) {
            return;
        }
        if let Some(error) = rpc_error(&response) {
            shared
                .finish(McpTaskStatus::Failed, Patch {
                    error: Some(error),
                    ..Patch::default()
                })
                .await;
            return;
        }
        let task = response.get("result").cloned().unwrap_or(json!({}));
        let status = task.get("status").and_then(|value| value.as_str()).unwrap_or("working");
        let patch = Patch::from_task_status(&task, true);
        match status {
            "completed" => {
                let result_response =
                    shared.request("tasks/result", json!({"taskId": task_id})).await;
                if shared.settled.load(Ordering::SeqCst) {
                    return;
                }
                match rpc_error(&result_response) {
                    Some(error) => {
                        let mut patch = patch;
                        patch.error = Some(error);
                        shared.finish(McpTaskStatus::Failed, patch).await;
                    }
                    None => {
                        let mut patch = patch;
                        patch.progress = Some(1.0);
                        patch.result = Some(content_to_text(result_response.get("result")));
                        shared.finish(McpTaskStatus::Completed, patch).await;
                    }
                }
                return;
            }
            "failed" => {
                let mut patch = patch;
                patch.error = Some(
                    task.get("error")
                        .and_then(|value| value.as_str())
                        .unwrap_or("MCP task failed.")
                        .to_string(),
                );
                shared.finish(McpTaskStatus::Failed, patch).await;
                return;
            }
            "cancelled" | "canceled" => {
                shared.finish(McpTaskStatus::Cancelled, patch).await;
                return;
            }
            _ => {
                let record_patch = patch;
                shared.runner.update_entry(&shared.entry, |record| {
                    record_patch.apply(record);
                });
            }
        }
        tokio::time::sleep(interval).await;
    }
}

// ───────────────────────── http transport ─────────────────────────
//
// TS `startHttp`: streamable-HTTP JSON-RPC (one POST per request),
// optional bearer header, SSE-aware response parsing, poll loop in a
// detached task; the start promise resolves as soon as `tools/call` is
// answered.

struct HttpShared {
    runner: Arc<McpTaskRunner>,
    entry: Arc<TaskEntry>,
    server: McpTaskServer,
    next_id: AtomicI64,
    cancelled: AtomicBool,
    aborted: AtomicBool,
}

impl HttpShared {
    /// TS `request` — `httpRequest` wrapped so transport failures come
    /// back as the TS `{error: {message}}` fill.
    async fn request(&self, method: &str, params: Value) -> Value {
        let request_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
            "params": params
        });
        match self.http_request(&payload).await {
            Ok(response) => response,
            Err(error) => json!({"error": {"message": error}}),
        }
    }

    /// TS `httpRequest` — one JSON-RPC POST. Headers: content-type +
    /// accept first, then the server's env pairs (they may override,
    /// including an `authorization` of their own), then the OAuth
    /// header only when no authorization is set.
    async fn http_request(&self, payload: &Value) -> Result<Value, String> {
        let url = self.server.url.clone().unwrap_or_default();
        let mut request = self
            .runner
            .http
            .post(&url)
            .timeout(Duration::from_millis(HTTP_REQUEST_TIMEOUT_MS))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        let mut has_authorization = false;
        for (name, value) in &self.server.env {
            if name.eq_ignore_ascii_case("authorization") {
                has_authorization = true;
            }
            request = request.header(name, value);
        }
        if !has_authorization {
            if let Some(auth) =
                (self.runner.authorization_header)(&self.server.id, self.server.url.as_deref())
            {
                request = request.header("Authorization", auth);
            }
        }
        let response = request
            .json(payload)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        if !(200..=299).contains(&status) {
            return Err(format!("MCP HTTP {status}"));
        }
        if status == 202 {
            return Ok(json!({}));
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        if content_type.contains("text/event-stream") {
            let text = response.text().await.map_err(|error| error.to_string())?;
            let mut last: Option<Value> = None;
            for line in text.split('\n') {
                let trimmed = line.trim();
                if !trimmed.starts_with("data:") {
                    continue;
                }
                let data = trimmed[5..].trim();
                match serde_json::from_str::<Value>(data) {
                    Ok(parsed) => {
                        if payload.get("id").is_some() && parsed.get("id") == payload.get("id") {
                            return Ok(parsed);
                        }
                        last = Some(parsed);
                    }
                    Err(_) => {} // ignore keepalives/non-JSON data
                }
            }
            return Ok(last.unwrap_or(json!({})));
        }
        response.json::<Value>().await.map_err(|error| error.to_string())
    }
}

/// TS http `control.cancel`: set both flags, best-effort `tasks/cancel`
/// when the server issued a task id, mark the record cancelled.
fn cancel_http(shared: Arc<HttpShared>) {
    shared.cancelled.store(true, Ordering::SeqCst);
    shared.aborted.store(true, Ordering::SeqCst);
    if let Some(task_id) = shared.entry.with_record(|record| record.task_id.clone()) {
        let canceler = Arc::clone(&shared);
        tokio::spawn(async move {
            let _ = canceler.request("tasks/cancel", json!({"taskId": task_id})).await;
        });
    }
    shared.runner.update_entry(&shared.entry, |record| {
        record.status = McpTaskStatus::Cancelled;
    });
}

async fn start_http(
    runner: &Arc<McpTaskRunner>,
    server: McpTaskServer,
    tool: String,
    arguments: serde_json::Map<String, Value>,
    record: McpTaskRecord,
) -> McpTaskStartResult {
    let entry = TaskEntry::new(record);
    let shared = Arc::new(HttpShared {
        runner: Arc::clone(runner),
        entry: Arc::clone(&entry),
        server,
        next_id: AtomicI64::new(1),
        cancelled: AtomicBool::new(false),
        aborted: AtomicBool::new(false),
    });
    *entry.control.lock().unwrap() = Some(Control::Http(Arc::clone(&shared)));
    runner.insert_entry(&entry);

    let init = shared.request("initialize", initialize_params()).await;
    if let Some(error) = rpc_error(&init) {
        runner.update_entry(&entry, |record| {
            record.status = McpTaskStatus::Failed;
            record.error = Some(error.clone());
        });
        return McpTaskStartResult::err(error);
    }
    let call = shared
        .request(
            "tools/call",
            json!({
                "name": tool,
                "arguments": Value::Object(arguments),
                "task": {"ttl": TASK_TTL_MS}
            }),
        )
        .await;
    if let Some(error) = rpc_error(&call) {
        runner.update_entry(&entry, |record| {
            record.status = McpTaskStatus::Failed;
            record.error = Some(error.clone());
        });
        return McpTaskStartResult::err(error);
    }
    let result = call.get("result").cloned().unwrap_or(json!({}));
    let task = result.get("task");
    let task_id = result
        .get("task")
        .and_then(|task| task.get("taskId"))
        .and_then(|value| value.as_str());
    if let Some(task_id) = task_id {
        let task_id = task_id.to_string();
        let status_message = task
            .and_then(|task| task.get("statusMessage"))
            .and_then(|value| value.as_str())
            .map(|message| clamp_chars(message, STATUS_MESSAGE_MAX_CHARS));
        runner.update_entry(&entry, |record| {
            record.task_id = Some(task_id.clone());
            if let Some(message) = &status_message {
                record.status_message = Some(message.clone());
            }
        });
        // Poll in the background; the start promise resolves now — the
        // TS `void (async () => {…})(); return {ok: true, …}` shape.
        let poller = Arc::clone(&shared);
        tokio::spawn(async move {
            poll_http(poller, task_id).await;
        });
        let view = entry.with_record(|record| record.clone());
        return McpTaskStartResult {
            ok: true,
            task: Some(view),
            error: None,
        };
    }
    if shared.cancelled.load(Ordering::SeqCst) {
        let view = entry.with_record(|record| record.clone());
        return McpTaskStartResult {
            ok: true,
            task: Some(view),
            error: None,
        };
    }
    runner.update_entry(&entry, |record| {
        record.status = McpTaskStatus::Completed;
        record.progress = Some(1.0);
        record.result = Some(content_to_text(Some(&result)));
    });
    let view = entry.with_record(|record| record.clone());
    McpTaskStartResult {
        ok: true,
        task: Some(view),
        error: None,
    }
}

/// TS startHttp's detached poll loop: sleep first, then `tasks/get`,
/// until a terminal status or the 120 s window closes; a `tasks/get`
/// error, a failed/cancelled status or the window ending all stop it.
async fn poll_http(shared: Arc<HttpShared>, task_id: String) {
    let started_at = tokio::time::Instant::now();
    let interval = Duration::from_millis(shared.runner.timing.poll_interval_ms);
    let window = Duration::from_millis(shared.runner.timing.max_poll_ms);
    while !shared.aborted.load(Ordering::SeqCst) && started_at.elapsed() < window {
        tokio::time::sleep(interval).await;
        if shared.aborted.load(Ordering::SeqCst) {
            return;
        }
        let got = shared.request("tasks/get", json!({"taskId": task_id})).await;
        if let Some(error) = rpc_error(&got) {
            shared.runner.update_entry(&shared.entry, |record| {
                record.status = McpTaskStatus::Failed;
                record.error = Some(error);
            });
            return;
        }
        let task = got.get("result").cloned().unwrap_or(json!({}));
        let status = task.get("status").and_then(|value| value.as_str()).unwrap_or("working");
        // TS http: only `typeof === 'number'` (no isFinite, unlike stdio).
        let patch = Patch::from_task_status(&task, false);
        match status {
            "completed" => {
                let final_response = shared.request("tasks/result", json!({"taskId": task_id})).await;
                match rpc_error(&final_response) {
                    Some(error) => {
                        let mut patch = patch;
                        patch.error = Some(error);
                        shared.runner.update_entry(&shared.entry, |record| {
                            patch.apply(record);
                            record.status = McpTaskStatus::Failed;
                        });
                    }
                    None => {
                        let mut patch = patch;
                        patch.progress = Some(1.0);
                        patch.result = Some(content_to_text(final_response.get("result")));
                        shared.runner.update_entry(&shared.entry, |record| {
                            patch.apply(record);
                            record.status = McpTaskStatus::Completed;
                        });
                    }
                }
                return;
            }
            "failed" | "cancelled" | "canceled" => {
                let terminal = if status == "failed" {
                    McpTaskStatus::Failed
                } else {
                    McpTaskStatus::Cancelled
                };
                shared.runner.update_entry(&shared.entry, |record| {
                    patch.apply(record);
                    record.status = terminal;
                });
                return;
            }
            _ => {
                let record_patch = patch;
                shared.runner.update_entry(&shared.entry, |record| {
                    record_patch.apply(record);
                });
            }
        }
    }
    if !shared.aborted.load(Ordering::SeqCst) {
        shared.runner.update_entry(&shared.entry, |record| {
            record.status = McpTaskStatus::Failed;
            record.error = Some("MCP task exceeded the background time limit.".into());
        });
    }
}

// ───────────────────────────── tests ─────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    // ── shared fixtures ──

    /// Tight deadlines so 120 s windows never stall the suite; the
    /// production runner keeps the TS values (see [`TaskTiming`]).
    fn test_timing() -> TaskTiming {
        TaskTiming {
            request_timeout_ms: 1_500,
            initial_timeout_ms: 2_000,
            poll_interval_ms: 40,
            max_poll_ms: 700,
            cancel_grace_ms: 400,
        }
    }

    fn runner_with_sink() -> (Arc<McpTaskRunner>, UnboundedReceiver<McpTaskRecord>) {
        runner_with_sink_and_auth(Arc::new(|_id, _url| None))
    }

    fn runner_with_sink_and_auth(
        auth: TaskAuthorizationHeader,
    ) -> (Arc<McpTaskRunner>, UnboundedReceiver<McpTaskRecord>) {
        let (tx, rx) = unbounded_channel();
        let runner = McpTaskRunner::new_with_timing(
            reqwest::Client::new(),
            Arc::new(move |record| {
                let _ = tx.send(record.clone());
            }),
            auth,
            test_timing(),
        );
        (runner, rx)
    }

    /// Drain events until a record leaves `running` (or panic on the
    /// deadline) — the renderer's `onMcpTaskUpdate` fold.
    async fn await_terminal(
        rx: &mut UnboundedReceiver<McpTaskRecord>,
        label: &str,
    ) -> McpTaskRecord {
        let deadline = Duration::from_secs(20);
        let record = tokio::time::timeout(deadline, async {
            loop {
                match rx.recv().await {
                    Some(record) if record.status != McpTaskStatus::Running => return record,
                    Some(_) => continue,
                    None => panic!("event channel closed: {label}"),
                }
            }
        })
        .await;
        record.unwrap_or_else(|_| panic!("no terminal task event: {label}"))
    }

    // ── pure helpers ──

    #[test]
    fn content_to_text_matches_the_ts_rules() {
        // Text parts join with newlines; empty ones drop out (filter(Boolean)).
        let value = json!({"content": [
            {"type": "text", "text": "first"},
            {"type": "text", "text": ""},
            {"type": "image"}
        ]});
        assert_eq!(content_to_text(Some(&value)), "first\n[image]");
        // Non-text types interpolate `[${item.type}]`.
        let numbered = json!({"content": [{"type": 5}, {"type": true}]});
        assert_eq!(content_to_text(Some(&numbered)), "[5]\n[true]");
        // structuredContent only when no content parts survived.
        let structured = json!({"structuredContent": {"a": 1}});
        assert_eq!(content_to_text(Some(&structured)), "{\"a\":1}");
        // Content wins over structuredContent.
        let both = json!({"content": [{"type": "text", "text": "win"}], "structuredContent": {"a": 1}});
        assert_eq!(content_to_text(Some(&both)), "win");
        // The 8000 clamp.
        let long = json!({"content": [{"type": "text", "text": "x".repeat(9_000)}]});
        assert_eq!(content_to_text(Some(&long)).chars().count(), 8_000);
        // Non-objects (and missing results) are empty.
        assert_eq!(content_to_text(Some(&json!("plain"))), "");
        assert_eq!(content_to_text(Some(&Value::Null)), "");
        assert_eq!(content_to_text(None), "");
    }

    #[test]
    fn record_and_start_result_serialize_the_renderer_contract() {
        // The McpTaskView shape: camelCase, optionals omitted — never null.
        let record = McpTaskRecord {
            id: "mcptask-abc123def456".into(),
            server_id: "srv".into(),
            tool: "long_tool".into(),
            status: McpTaskStatus::Completed,
            task_id: Some("t-1".into()),
            progress: Some(1.0),
            status_message: None,
            result: Some("done".into()),
            error: None,
            started_at: 1,
            updated_at: 2,
        };
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            json!({
                "id": "mcptask-abc123def456",
                "serverId": "srv",
                "tool": "long_tool",
                "status": "completed",
                "taskId": "t-1",
                "progress": 1.0,
                "result": "done",
                "startedAt": 1,
                "updatedAt": 2
            })
        );
        // The McpTaskStartView shape.
        let start = McpTaskStartResult {
            ok: false,
            task: None,
            error: Some("Enter a tool name.".into()),
        };
        assert_eq!(
            serde_json::to_value(&start).unwrap(),
            json!({"ok": false, "error": "Enter a tool name."})
        );
        let start_ok = McpTaskStartResult {
            ok: true,
            task: Some(record),
            error: None,
        };
        let encoded = serde_json::to_value(&start_ok).unwrap();
        assert_eq!(encoded["ok"], json!(true));
        assert_eq!(encoded["task"]["status"], json!("completed"));
        assert!(encoded.get("error").is_none(), "absent error omits the key");
    }

    // ── start-request validation (TS error wording) ──

    #[test]
    fn parse_start_request_rejects_like_the_ts_handler() {
        let server = |value: Value| Some(value);
        let tool = || Some(json!("t"));
        let args = || Some(json!({}));
        let cases: Vec<(Option<Value>, Option<Value>, Option<Value>, &str)> = vec![
            (None, tool(), args(), "No MCP server selected."),
            (Some(json!(null)), tool(), args(), "No MCP server selected."),
            (Some(json!("string")), tool(), args(), "No MCP server selected."),
            (server(json!({})), tool(), args(), "Choose a valid MCP server."),
            (server(json!({"id": "", "transport": "stdio"})), tool(), args(), "Choose a valid MCP server."),
            (server(json!({"id": "s", "transport": "websocket"})), tool(), args(), "Choose a valid MCP server."),
            (server(json!({"id": "s", "transport": "stdio"})), None, args(), "Enter a tool name."),
            (server(json!({"id": "s", "transport": "stdio"})), Some(json!("   ")), args(), "Enter a tool name."),
            (server(json!({"id": "s", "transport": "stdio"})), Some(json!("a".repeat(201))), args(), "Enter a tool name."),
            (
                server(json!({"id": "s", "transport": "stdio", "url": "http://x"})),
                tool(),
                args(),
                "That stdio server has no command.",
            ),
            (
                server(json!({"id": "s", "transport": "http"})),
                tool(),
                args(),
                "That server has no http(s) URL.",
            ),
            (
                server(json!({"id": "s", "transport": "http", "url": "ftp://x"})),
                tool(),
                args(),
                "That server has no http(s) URL.",
            ),
            (
                server(json!({"id": "s", "transport": "sse", "url": "http://x"})),
                tool(),
                args(),
                "Task runner supports stdio and streamable HTTP servers.",
            ),
            (
                server(json!({"id": "s", "transport": "stdio", "command": "c"})),
                tool(),
                Some(json!("{broken")),
                "Tool arguments must be valid JSON.",
            ),
            (
                server(json!({"id": "s", "transport": "stdio", "command": "c"})),
                tool(),
                Some(json!([])),
                "Tool arguments must be a JSON object.",
            ),
            (
                server(json!({"id": "s", "transport": "stdio", "command": "c"})),
                tool(),
                Some(json!("[1]")),
                "Tool arguments must be a JSON object.",
            ),
        ];
        for (raw_server, raw_tool, raw_args, expected) in cases {
            let error = parse_start_request(
                raw_server.as_ref(),
                raw_tool.as_ref(),
                raw_args.as_ref(),
            )
            .expect_err("expected a rejection");
            assert_eq!(error, expected, "case {raw_server:?}");
        }
    }

    #[test]
    fn parse_start_request_accepts_and_rebuilds_like_the_ts_handler() {
        // String arguments parse as JSON, the tool is trimmed.
        let (server, parsed_tool, arguments) = parse_start_request(
            Some(&json!({"id": "  srv ", "transport": "stdio", "command": " cmd "})),
            Some(&json!("  worker  ")),
            Some(&json!("{\"depth\": 2}")),
        )
        .expect("valid start");
        assert_eq!(server.id, "srv");
        assert_eq!(parsed_tool, "worker");
        assert_eq!(arguments, json!({"depth": 2}).as_object().unwrap().clone());
        assert_eq!(server.command.as_deref(), Some(" cmd "));
        // null / '' / absent arguments mean an empty object.
        for empty in [None, Some(json!(null)), Some(json!(""))] {
            let (_, _, arguments) = parse_start_request(
                Some(&json!({"id": "s", "transport": "stdio", "command": "c"})),
                Some(&json!("t")),
                empty.as_ref(),
            )
            .expect("valid start");
            assert!(arguments.is_empty());
        }
        // Non-string args drop out; at most 64 survive.
        let (server, _, _) = parse_start_request(
            Some(&json!({
                "id": "s", "transport": "stdio", "command": "c",
                "args": [json!("one"), json!(2), json!("three"), json!(4)]
            })),
            Some(&json!("t")),
            None,
        )
        .expect("valid start");
        assert_eq!(server.args, vec!["one".to_string(), "three".to_string()]);
        let many: Vec<Value> = (0..70).map(|index| json!(format!("a{index}"))).collect();
        let (server, _, _) = parse_start_request(
            Some(&json!({"id": "s", "transport": "stdio", "command": "c", "args": many})),
            Some(&json!("t")),
            None,
        )
        .expect("valid start");
        assert_eq!(server.args.len(), 64);
        // Env keeps only string pairs; at most 40 survive.
        let env: Vec<Value> = (0..45)
            .map(|index| json!({"name": format!("n{index}"), "value": format!("v{index}")}))
            .chain(std::iter::once(json!({"name": "bad"})))
            .chain(std::iter::once(json!("nope")))
            .collect();
        let (server, _, _) = parse_start_request(
            Some(&json!({"id": "s", "transport": "stdio", "command": "c", "env": env})),
            Some(&json!("t")),
            None,
        )
        .expect("valid start");
        assert_eq!(server.env.len(), 40);
        assert_eq!(server.env[0], ("n0".to_string(), "v0".to_string()));
    }

    // ── registry semantics (no transport) ──

    fn fabricated_entry(id: &str, status: McpTaskStatus, started_at: u64, updated_at: u64) -> Arc<TaskEntry> {
        TaskEntry::new(McpTaskRecord {
            id: id.to_string(),
            server_id: "srv".into(),
            tool: "t".into(),
            status,
            task_id: None,
            progress: None,
            status_message: None,
            result: None,
            error: None,
            started_at,
            updated_at,
        })
    }

    #[test]
    fn prune_drops_oldest_finished_first_and_keeps_running() {
        let (runner, _rx) = runner_with_sink();
        let mut tasks = runner.tasks.lock().unwrap();
        for index in 0..32u64 {
            let status = if index == 5 || index == 6 {
                McpTaskStatus::Running
            } else {
                McpTaskStatus::Completed
            };
            tasks.insert(
                format!("id-{index}"),
                fabricated_entry(&format!("id-{index}"), status, index, index),
            );
        }
        drop(tasks);
        runner.prune();
        let tasks = runner.tasks.lock().unwrap();
        assert_eq!(tasks.len(), MAX_TASKS, "prune targets MAX_TASKS");
        // The two oldest finished records (0 and 1) are gone; the
        // running records survive.
        assert!(!tasks.contains_key("id-0"));
        assert!(!tasks.contains_key("id-1"));
        assert!(tasks.contains_key("id-2"));
        assert!(tasks.contains_key("id-5"));
        assert!(tasks.contains_key("id-6"));
        assert!(tasks.contains_key("id-31"));
    }

    #[test]
    fn prune_is_a_noop_at_or_below_the_cap() {
        let (runner, _rx) = runner_with_sink();
        let mut tasks = runner.tasks.lock().unwrap();
        for index in 0..MAX_TASKS as u64 {
            tasks.insert(
                format!("id-{index}"),
                fabricated_entry(&format!("id-{index}"), McpTaskStatus::Completed, index, index),
            );
        }
        drop(tasks);
        runner.prune();
        assert_eq!(runner.tasks.lock().unwrap().len(), MAX_TASKS);
    }

    #[test]
    fn list_clear_and_cancel_registry_semantics() {
        let (runner, _rx) = runner_with_sink();
        let mut tasks = runner.tasks.lock().unwrap();
        tasks.insert(
            "old".into(),
            fabricated_entry("old", McpTaskStatus::Completed, 1, 1),
        );
        tasks.insert(
            "new-running".into(),
            fabricated_entry("new-running", McpTaskStatus::Running, 2, 2),
        );
        tasks.insert(
            "mid".into(),
            fabricated_entry("mid", McpTaskStatus::Failed, 2, 3),
        );
        drop(tasks);
        // list: startedAt descending.
        let listed = runner.list();
        let ids: Vec<&str> = listed.iter().map(|record| record.id.as_str()).collect();
        assert_eq!(ids, vec!["new-running", "mid", "old"]);
        // clear keeps only running entries and always answers true.
        assert!(runner.clear());
        let listed = runner.list();
        let ids: Vec<&str> = listed.iter().map(|record| record.id.as_str()).collect();
        assert_eq!(ids, vec!["new-running"]);
        // cancel: unknown id, non-string id and finished tasks are false.
        assert!(!runner.cancel(Some("nope")));
        assert!(!runner.cancel(None));
        assert!(!runner.cancel(Some("new-running-wrong")));
        // A fabricated running entry has no control — cancel still marks
        // the record cancelled (the TS control.cancel is the transport's;
        // here the registry part alone is exercised).
        {
            let mut tasks = runner.tasks.lock().unwrap();
            tasks.insert(
                "done".into(),
                fabricated_entry("done", McpTaskStatus::Completed, 9, 9),
            );
        }
        assert!(!runner.cancel(Some("done")));
    }

    #[test]
    fn cancel_marks_running_entries_without_a_control() {
        let (runner, _rx) = runner_with_sink();
        {
            let mut tasks = runner.tasks.lock().unwrap();
            tasks.insert(
                "live".into(),
                fabricated_entry("live", McpTaskStatus::Running, 1, 1),
            );
        }
        assert!(runner.cancel(Some("live")));
        let record = runner
            .list()
            .into_iter()
            .find(|record| record.id == "live")
            .expect("entry survives");
        assert_eq!(record.status, McpTaskStatus::Cancelled);
        // Second cancel: no longer running → false.
        assert!(!runner.cancel(Some("live")));
    }

    // ── stdio transport: mock server ──

    /// Task-capable mock MCP stdio server: newline JSON-RPC, mode set by
    /// the tool name, every request logged as JSON lines to
    /// `$MOCK_TASK_LOG`. Mirrors the mcp.rs python mock pattern.
    const MOCK_TASK_SERVER_PY: &str = r#"
import json, os, sys, time

LOG = os.environ.get("MOCK_TASK_LOG")
MODE = None
POLLS = 0

def log(entry):
    if LOG:
        with open(LOG, "a") as handle:
            handle.write(json.dumps(entry) + "\n")

def send(obj):
    sys.stdout.write(json.dumps(obj))
    sys.stdout.write("\n")
    sys.stdout.flush()

for raw in sys.stdin:
    if not raw.strip():
        continue
    try:
        msg = json.loads(raw)
    except Exception:
        continue
    method = msg.get("method")
    params = msg.get("params") or {}
    log({"method": method, "id": msg.get("id"), "params": params})
    if "id" not in msg:
        continue  # notifications get no answer
    mid = msg["id"]
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "serverInfo": {"name": "mock", "version": "1"}}})
    elif method == "tools/call":
        name = params.get("name", "")
        MODE = name
        if name == "instant":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "content": [{"type": "text", "text": "instant done"}]}})
        elif name == "structured":
            send({"jsonrpc": "2.0", "id": mid, "result": {"structuredContent": {"a": 1}}})
        elif name == "bad_call":
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32000, "message": "boom failed"}})
        elif name == "exit_now":
            sys.stdout.flush()
            os._exit(3)
        elif name == "hang":
            time.sleep(120)
        elif name == "accept_completed":
            send({"jsonrpc": "2.0", "id": mid, "result": {"task": {"taskId": "fast-1", "status": "completed"}}})
        elif name == "accept_failed":
            send({"jsonrpc": "2.0", "id": mid, "result": {"task": {"taskId": "fast-2", "status": "failed"}}})
        elif name == "accept_cancelled":
            send({"jsonrpc": "2.0", "id": mid, "result": {"task": {"taskId": "fast-3", "status": "cancelled"}}})
        elif name in ("task_ok", "task_fail", "task_cancel_status", "always_working", "hang_cancel"):
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "task": {"taskId": "t-1", "status": "working", "statusMessage": "accepted"}}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32602, "message": "Unknown tool: " + name}})
    elif method == "tasks/get":
        POLLS += 1
        if MODE == "task_ok":
            if POLLS == 1:
                send({"jsonrpc": "2.0", "id": mid, "result": {
                    "status": "working", "progress": 0.5, "statusMessage": "halfway"}})
            else:
                send({"jsonrpc": "2.0", "id": mid, "result": {"status": "completed"}})
        elif MODE == "task_fail":
            send({"jsonrpc": "2.0", "id": mid, "result": {"status": "failed", "error": "mcp exploded"}})
        elif MODE == "task_cancel_status":
            send({"jsonrpc": "2.0", "id": mid, "result": {"status": "cancelled"}})
        elif MODE in ("always_working", "hang_cancel"):
            send({"jsonrpc": "2.0", "id": mid, "result": {"status": "working", "progress": 0.1}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"status": "completed"}})
    elif method == "tasks/result":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "content": [{"type": "text", "text": "task finished"}]}})
    elif method == "tasks/cancel":
        if MODE == "hang_cancel":
            time.sleep(120)
        send({"jsonrpc": "2.0", "id": mid, "result": {"status": "cancelled"}})
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "Method not found: " + str(method)}})
"#;

    fn stdio_server_spec(dir: &tempfile::TempDir) -> (Value, PathBuf) {
        let script = dir.path().join("mock_task_server.py");
        std::fs::write(&script, MOCK_TASK_SERVER_PY).unwrap();
        let log = dir.path().join("requests.log");
        (
            json!({
                "id": "mock",
                "transport": "stdio",
                "command": "python3",
                "args": [script.to_string_lossy()],
                "env": [{"name": "MOCK_TASK_LOG", "value": log.to_string_lossy()}]
            }),
            log,
        )
    }

    fn read_log(path: &Path) -> Vec<Value> {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        text.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    /// Wait (bounded) for a logged entry — the cancel RPC races the
    /// terminal event the registry emits first.
    async fn await_log_entry(path: &Path, method: &str) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(entry) = read_log(path)
                .into_iter()
                .find(|entry| entry["method"] == json!(method))
            {
                return entry;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no {method} request was logged"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn start_stdio_task(
        runner: &Arc<McpTaskRunner>,
        server: &Value,
        tool: &str,
    ) -> McpTaskStartResult {
        McpTaskRunner::start(runner, Some(server), Some(&json!(tool)), Some(&json!({}))).await
    }

    #[tokio::test]
    async fn stdio_task_lifecycle_polls_progress_and_completes() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "task_ok").await;
            assert!(start.ok, "task accepted: {:?}", start.error);
            let task = start.task.expect("start result carries the record");
            assert_eq!(task.status, McpTaskStatus::Running);
            assert_eq!(task.task_id.as_deref(), Some("t-1"));
            assert_eq!(task.status_message.as_deref(), Some("accepted"));

            // The first queued event is the running record the TS
            // emitted before any transport round trip.
            let running = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("running event")
                .expect("channel open");
            assert_eq!(running.status, McpTaskStatus::Running);
            assert!(running.id.starts_with("mcptask-"));
            assert_eq!(running.id.len(), "mcptask-".len() + 12);
            assert_eq!(running.tool, "task_ok");
            assert_eq!(running.server_id, "mock");
            assert_eq!(running.started_at, running.updated_at);
            assert_eq!(running.id, task.id);

            let terminal = await_terminal(&mut rx, "stdio lifecycle").await;
            assert_eq!(terminal.status, McpTaskStatus::Completed);
            assert_eq!(terminal.progress, Some(1.0));
            assert_eq!(terminal.result.as_deref(), Some("task finished"));
            assert_eq!(terminal.error, None);
            // list() holds the same finished record.
            let listed = runner.list();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].id, terminal.id);
            assert_eq!(listed[0].status, McpTaskStatus::Completed);

            // Wire shape: the TS initialize body, request ids from 4,
            // the 300 000 ms task ttl, and the initialized notification.
            let entries = read_log(&log);
            let initialize = entries
                .iter()
                .find(|entry| entry["method"] == json!("initialize"))
                .expect("initialize logged");
            assert_eq!(initialize["id"], json!(4), "TS stdio ids start at 4");
            assert_eq!(initialize["params"]["protocolVersion"], json!("2024-11-05"));
            assert_eq!(initialize["params"]["clientInfo"], json!({"name": "VibeCode2", "version": "0.0.1"}));
            let call = entries
                .iter()
                .find(|entry| entry["method"] == json!("tools/call"))
                .expect("tools/call logged");
            assert_eq!(call["id"], json!(5));
            assert_eq!(call["params"]["name"], json!("task_ok"));
            assert_eq!(call["params"]["task"], json!({"ttl": 300_000}));
            assert_eq!(call["params"]["arguments"], json!({}));
            assert!(
                entries
                    .iter()
                    .any(|entry| entry["method"] == json!("notifications/initialized")),
                "the initialized notification went out"
            );
            let tasks_get: Vec<&Value> = entries
                .iter()
                .filter(|entry| entry["method"] == json!("tasks/get"))
                .collect();
            assert!(
                tasks_get.len() >= 2,
                "the runner polled tasks/get ({} polls)",
                tasks_get.len()
            );
            assert_eq!(tasks_get[0]["params"], json!({"taskId": "t-1"}));
            let result_call = entries
                .iter()
                .find(|entry| entry["method"] == json!("tasks/result"))
                .expect("tasks/result logged");
            assert_eq!(result_call["params"], json!({"taskId": "t-1"}));
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_progress_events_carry_poll_updates() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let _ = start_stdio_task(&runner, &server, "task_ok").await;
            // Between running and terminal, the runner emits the
            // tasks/get progress patch (progress 0.5, statusMessage).
            let mut saw_progress = false;
            loop {
                let record = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                    .await
                    .expect("event")
                    .expect("channel open");
                if record.status == McpTaskStatus::Running && record.progress == Some(0.5) {
                    assert_eq!(record.status_message.as_deref(), Some("halfway"));
                    saw_progress = true;
                }
                if record.status != McpTaskStatus::Running {
                    assert_eq!(record.status, McpTaskStatus::Completed);
                    break;
                }
            }
            assert!(saw_progress, "the halfway poll was emitted");
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_plain_tool_result_completes_without_a_task() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "instant").await;
            assert!(start.ok);
            let task = start.task.expect("record view");
            assert_eq!(task.status, McpTaskStatus::Completed);
            assert_eq!(task.progress, Some(1.0));
            assert_eq!(task.result.as_deref(), Some("instant done"));
            assert_eq!(task.task_id, None);
            let terminal = await_terminal(&mut rx, "instant").await;
            assert_eq!(terminal.status, McpTaskStatus::Completed);
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_structured_content_falls_back_to_json() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "structured").await;
            assert!(start.ok);
            assert_eq!(start.task.unwrap().result.as_deref(), Some("{\"a\":1}"));
            let _ = await_terminal(&mut rx, "structured").await;
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_tools_call_error_fails_with_server_message() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, _rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "bad_call").await;
            assert!(!start.ok);
            assert_eq!(start.error.as_deref(), Some("boom failed"));
            let task = start.task.expect("failed record view");
            assert_eq!(task.status, McpTaskStatus::Failed);
            assert_eq!(task.error.as_deref(), Some("boom failed"));
            // The failed record stays in the registry like the TS.
            let listed = runner.list();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].status, McpTaskStatus::Failed);
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_server_exit_fails_the_task_with_the_code() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "exit_now").await;
            assert!(!start.ok);
            assert_eq!(start.error.as_deref(), Some("MCP server exited (3)."));
            let terminal = await_terminal(&mut rx, "exit").await;
            assert_eq!(terminal.status, McpTaskStatus::Failed);
            assert_eq!(terminal.error.as_deref(), Some("MCP server exited (3)."));
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_request_timeout_fails_with_the_ts_message() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            // The mock never answers tools/call; the per-request
            // timeout produces the TS `MCP ${method} timed out.` fill.
            let start = start_stdio_task(&runner, &server, "hang").await;
            assert!(!start.ok);
            assert_eq!(start.error.as_deref(), Some("MCP tools/call timed out."));
            let terminal = await_terminal(&mut rx, "hang").await;
            assert_eq!(terminal.status, McpTaskStatus::Failed);
            assert_eq!(terminal.error.as_deref(), Some("MCP tools/call timed out."));
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_task_completed_at_accept_finishes_without_progress_one() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "accept_completed").await;
            // TS: ok follows the terminal status even on the start reply.
            assert!(start.ok);
            let task = start.task.expect("record view");
            assert_eq!(task.status, McpTaskStatus::Completed);
            assert_eq!(task.result.as_deref(), Some("task finished"));
            // The accept-time completion carries no progress: 1 (only
            // the poll path sets it) — TS finishStart's record view.
            assert_eq!(task.progress, None);
            let _ = await_terminal(&mut rx, "accept_completed").await;
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_task_failed_and_cancelled_at_accept_finish_those_statuses() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, _rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "accept_failed").await;
            assert!(!start.ok);
            assert_eq!(start.error.as_deref(), Some("MCP task failed."));
            let task = start.task.expect("record view");
            assert_eq!(task.status, McpTaskStatus::Failed);
            assert_eq!(task.error.as_deref(), Some("MCP task failed."));

            let (runner, _rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "accept_cancelled").await;
            assert!(!start.ok);
            let task = start.task.expect("record view");
            assert_eq!(task.status, McpTaskStatus::Cancelled);
            // The TS assigns `error: undefined` here — the field is gone.
            assert_eq!(task.error, None);
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_poll_failure_and_server_cancel_status_finish_the_task() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "task_fail").await;
            assert!(start.ok, "accepted: {:?}", start.error);
            let terminal = await_terminal(&mut rx, "task_fail").await;
            assert_eq!(terminal.status, McpTaskStatus::Failed);
            assert_eq!(terminal.error.as_deref(), Some("mcp exploded"));

            let (runner, mut rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "task_cancel_status").await;
            assert!(start.ok);
            let terminal = await_terminal(&mut rx, "task_cancel_status").await;
            assert_eq!(terminal.status, McpTaskStatus::Cancelled);
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_background_time_limit_fails_an_endless_task() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "always_working").await;
            assert!(start.ok, "accepted before the window closes");
            let terminal = await_terminal(&mut rx, "always_working").await;
            assert_eq!(terminal.status, McpTaskStatus::Failed);
            assert_eq!(
                terminal.error.as_deref(),
                Some("MCP task exceeded the background time limit.")
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_cancel_notifies_the_server_and_marks_cancelled() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, log) = stdio_server_spec(&dir);
            let start = start_stdio_task(&runner, &server, "task_ok").await;
            assert!(start.ok);
            let id = start.task.expect("record view").id;
            assert!(runner.cancel(Some(&id)));
            let terminal = await_terminal(&mut rx, "cancel").await;
            assert_eq!(terminal.status, McpTaskStatus::Cancelled);
            // The server saw tasks/cancel with the issued task id.
            let cancel_entry = await_log_entry(&log, "tasks/cancel").await;
            assert_eq!(cancel_entry["params"], json!({"taskId": "t-1"}));
            // A finished (cancelled) task no longer cancels.
            assert!(!runner.cancel(Some(&id)));
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_cancel_grace_ends_an_unresponsive_server_cancel() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let (runner, mut rx) = runner_with_sink();
            let (server, _log) = stdio_server_spec(&dir);
            // hang_cancel never answers tasks/cancel; the 1.2 s (test:
            // 400 ms) grace finishes the task like the TS guard.
            let start = start_stdio_task(&runner, &server, "hang_cancel").await;
            assert!(start.ok);
            let id = start.task.expect("record view").id;
            let started = std::time::Instant::now();
            assert!(runner.cancel(Some(&id)));
            let terminal = await_terminal(&mut rx, "hang_cancel").await;
            assert_eq!(terminal.status, McpTaskStatus::Cancelled);
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_secs(10),
                "the grace timer, not the hung server, finished the cancel ({elapsed:?})"
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_spawn_failure_fails_without_registering() {
        let body = async {
            let (runner, mut rx) = runner_with_sink();
            let server = json!({
                "id": "mock",
                "transport": "stdio",
                "command": "vibecode3-definitely-not-a-command"
            });
            let start =
                McpTaskRunner::start(&runner, Some(&server), Some(&json!("t")), Some(&json!({})))
                    .await;
            assert!(!start.ok);
            assert!(start.task.is_none());
            let message = start.error.expect("spawn error message");
            assert!(!message.is_empty());
            // The failed record was emitted (TS update-before-return) but
            // never entered the registry.
            let terminal = await_terminal(&mut rx, "spawn failure").await;
            assert_eq!(terminal.status, McpTaskStatus::Failed);
            assert_eq!(terminal.error, Some(message));
            assert!(runner.list().is_empty());
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    // ── http transport: mock server ──

    /// Streamable-HTTP mock: one request per connection, JSON bodies,
    /// optional SSE framing, every request logged. State (mode, poll
    /// count) is per-mock like the stdio python mock.
    async fn read_http_request(
        mut socket: TcpStream,
    ) -> Option<(TcpStream, HashMap<String, String>, Value)> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break position;
            }
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
        };
        let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let mut lines = head.split("\r\n");
        let _request_line = lines.next()?;
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((key, value)) = line.split_once(':') {
                headers.insert(key.trim().to_lowercase(), value.trim().to_string());
            }
        }
        let content_length: usize = headers
            .get("content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let mut body = buffer[header_end + 4..].to_vec();
        while body.len() < content_length {
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        body.truncate(content_length);
        let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        Some((socket, headers, parsed))
    }

    async fn write_http_response(socket: &mut TcpStream, status: u16, content_type: &str, body: &str) {
        let reason = match status {
            200 => "OK",
            202 => "Accepted",
            _ => "Error",
        };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
    }

    /// One JSON-RPC result over the wire — SSE-framed (with a decoy
    /// wrong-id event first, so tests prove the runner matches payload
    /// ids) or plain JSON.
    async fn respond_jsonrpc(socket: &mut TcpStream, id: &Value, result: Value, sse: bool) {
        let payload = json!({"jsonrpc": "2.0", "id": id, "result": result});
        if sse {
            let decoy = json!({"jsonrpc": "2.0", "id": 99999, "result": {"wrong": true}});
            let framed = format!("data: {decoy}\n\ndata: {payload}\n\n");
            write_http_response(socket, 200, "text/event-stream", &framed).await;
        } else {
            write_http_response(socket, 200, "application/json", &payload.to_string()).await;
        }
    }

    struct HttpTaskMock {
        addr: std::net::SocketAddr,
        log: Arc<Mutex<Vec<Value>>>,
        mode: Arc<Mutex<String>>,
        polls: Arc<Mutex<u32>>,
        sse: Arc<Mutex<bool>>,
    }

    impl HttpTaskMock {
        fn url(&self) -> String {
            format!("http://{}/mcp", self.addr)
        }

        fn server_spec(&self) -> Value {
            json!({"id": "httpmock", "transport": "http", "url": self.url()})
        }

        async fn spawn() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mock = Self {
                addr,
                log: Arc::new(Mutex::new(Vec::new())),
                mode: Arc::new(Mutex::new(String::new())),
                polls: Arc::new(Mutex::new(0)),
                sse: Arc::new(Mutex::new(false)),
            };
            let log = Arc::clone(&mock.log);
            let mode_slot = Arc::clone(&mock.mode);
            let polls_slot = Arc::clone(&mock.polls);
            let sse_slot = Arc::clone(&mock.sse);
            tokio::spawn(async move {
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        break;
                    };
                    let Some((mut socket, headers, body)) = read_http_request(socket).await else {
                        continue;
                    };
                    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let id = body.get("id").cloned().unwrap_or(Value::Null);
                    {
                        let mut log = log.lock().unwrap();
                        log.push(json!({
                            "method": method,
                            "id": id,
                            "authorization": headers.get("authorization"),
                            "x-mock-env": headers.get("x-mock-env"),
                            "params": body.get("params").cloned().unwrap_or(Value::Null),
                        }));
                    }
                    let sse = *sse_slot.lock().unwrap();
                    match method {
                        "initialize" => respond_jsonrpc(&mut socket, &id, json!({
                            "protocolVersion": "2024-11-05",
                            "capabilities": {},
                            "serverInfo": {"name": "httpmock", "version": "1"}
                        }), sse).await,
                        "tools/call" => {
                            let name = body
                                .get("params")
                                .and_then(|params| params.get("name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            *mode_slot.lock().unwrap() = name.clone();
                            let result = match name.as_str() {
                                "instant" => json!({"content": [{"type": "text", "text": "instant done"}]}),
                                "bad_call" => {
                                    let error = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "boom failed"}});
                                    write_http_response(&mut socket, 200, "application/json", &error.to_string()).await;
                                    continue;
                                }
                                "http_500" => {
                                    write_http_response(&mut socket, 500, "application/json", "nope").await;
                                    continue;
                                }
                                "http_202" => {
                                    write_http_response(&mut socket, 202, "application/json", "").await;
                                    continue;
                                }
                                "accept_completed" => json!({"task": {"taskId": "fast-1", "status": "completed"}}),
                                "task_fail" | "task_ok" | "always_working" | "task_cancel_status" => {
                                    json!({"task": {"taskId": "t-1", "status": "working"}})
                                }
                                _ => json!({"content": [{"type": "text", "text": "unknown tool"}]}),
                            };
                            respond_jsonrpc(&mut socket, &id, result, sse).await
                        }
                        "tasks/get" => {
                            let polls = {
                                let mut polls = polls_slot.lock().unwrap();
                                *polls += 1;
                                *polls
                            };
                            let mode = mode_slot.lock().unwrap().clone();
                            let result = match mode.as_str() {
                                "task_ok" => {
                                    if polls == 1 {
                                        json!({"status": "working", "progress": 0.5, "statusMessage": "halfway"})
                                    } else {
                                        json!({"status": "completed"})
                                    }
                                }
                                "task_fail" => json!({"status": "failed", "error": "mcp exploded"}),
                                "task_cancel_status" => json!({"status": "cancelled"}),
                                "always_working" => json!({"status": "working", "progress": 0.1}),
                                _ => json!({"status": "completed"}),
                            };
                            respond_jsonrpc(&mut socket, &id, result, sse).await
                        }
                        "tasks/result" => {
                            respond_jsonrpc(&mut socket, &id, json!({"content": [{"type": "text", "text": "task finished"}]}), sse).await
                        }
                        "tasks/cancel" => respond_jsonrpc(&mut socket, &id, json!({"status": "cancelled"}), sse).await,
                        other => {
                            let error = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {other}")}});
                            write_http_response(&mut socket, 200, "application/json", &error.to_string()).await;
                        }
                    }
                }
            });
            mock
        }
    }

    async fn start_http_task(
        runner: &Arc<McpTaskRunner>,
        server: &Value,
        tool: &str,
    ) -> McpTaskStartResult {
        McpTaskRunner::start(
            runner,
            Some(server),
            Some(&json!(tool)),
            Some(&json!({"depth": 1})),
        )
        .await
    }

    #[tokio::test]
    async fn http_task_lifecycle_polls_and_completes() {
        let body = async {
            let mock = HttpTaskMock::spawn().await;
            let (runner, mut rx) = runner_with_sink();
            let server = mock.server_spec();
            let start = start_http_task(&runner, &server, "task_ok").await;
            // The HTTP start resolves at acceptance, before polling ends.
            assert!(start.ok, "accepted: {:?}", start.error);
            let task = start.task.expect("record view");
            assert_eq!(task.status, McpTaskStatus::Running);
            assert_eq!(task.task_id.as_deref(), Some("t-1"));

            let terminal = await_terminal(&mut rx, "http lifecycle").await;
            assert_eq!(terminal.status, McpTaskStatus::Completed);
            assert_eq!(terminal.progress, Some(1.0));
            assert_eq!(terminal.result.as_deref(), Some("task finished"));

            // Wire shape: http ids start at 1, initialize carries the TS
            // client info, tools/call the 300 000 ms task ttl.
            let entries = mock.log.lock().unwrap().clone();
            let initialize = entries
                .iter()
                .find(|entry| entry["method"] == json!("initialize"))
                .expect("initialize logged");
            assert_eq!(initialize["id"], json!(1), "TS http ids start at 1");
            assert_eq!(
                initialize["params"]["clientInfo"],
                json!({"name": "VibeCode2", "version": "0.0.1"})
            );
            let call = entries
                .iter()
                .find(|entry| entry["method"] == json!("tools/call"))
                .expect("tools/call logged");
            assert_eq!(call["id"], json!(2));
            assert_eq!(call["params"]["task"], json!({"ttl": 300_000}));
            assert_eq!(call["params"]["arguments"], json!({"depth": 1}));
            assert!(
                entries
                    .iter()
                    .any(|entry| entry["method"] == json!("tasks/result")),
                "the completed poll fetched tasks/result"
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_sse_responses_resolve_by_payload_id() {
        let body = async {
            let mock = HttpTaskMock::spawn().await;
            *mock.sse.lock().unwrap() = true;
            let (runner, mut rx) = runner_with_sink();
            let server = mock.server_spec();
            let start = start_http_task(&runner, &server, "task_ok").await;
            assert!(start.ok, "accepted over SSE: {:?}", start.error);
            let terminal = await_terminal(&mut rx, "http sse").await;
            assert_eq!(terminal.status, McpTaskStatus::Completed);
            assert_eq!(terminal.result.as_deref(), Some("task finished"));
            assert_eq!(terminal.progress, Some(1.0));
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_plain_result_completes_without_polling() {
        let body = async {
            let mock = HttpTaskMock::spawn().await;
            let (runner, mut rx) = runner_with_sink();
            let server = mock.server_spec();
            let start = start_http_task(&runner, &server, "instant").await;
            assert!(start.ok);
            let task = start.task.expect("record view");
            assert_eq!(task.status, McpTaskStatus::Completed);
            assert_eq!(task.progress, Some(1.0));
            assert_eq!(task.result.as_deref(), Some("instant done"));
            let terminal = await_terminal(&mut rx, "http instant").await;
            assert_eq!(terminal.status, McpTaskStatus::Completed);
            assert!(
                !mock
                    .log
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["method"] == json!("tasks/get")),
                "no task id → no polling"
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_tools_call_error_and_status_fail_the_start() {
        let body = async {
            let mock = HttpTaskMock::spawn().await;
            let (runner, _rx) = runner_with_sink();
            let server = mock.server_spec();
            let start = start_http_task(&runner, &server, "bad_call").await;
            assert!(!start.ok);
            assert_eq!(start.error.as_deref(), Some("boom failed"));
            let listed = runner.list();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].status, McpTaskStatus::Failed);
            assert_eq!(listed[0].error.as_deref(), Some("boom failed"));

            // A non-2xx answer maps to the TS "MCP HTTP {status}" error.
            let (runner, _rx) = runner_with_sink();
            let start = start_http_task(&runner, &server, "http_500").await;
            assert!(!start.ok);
            assert_eq!(start.error.as_deref(), Some("MCP HTTP 500"));
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_202_answers_an_empty_result_object() {
        let body = async {
            let mock = HttpTaskMock::spawn().await;
            let (runner, mut rx) = runner_with_sink();
            let server = mock.server_spec();
            // TS: status 202 → `{}` → no error, no task → completed empty.
            let start = start_http_task(&runner, &server, "http_202").await;
            assert!(start.ok, "202 is not an error: {:?}", start.error);
            let task = start.task.expect("record view");
            assert_eq!(task.status, McpTaskStatus::Completed);
            assert_eq!(task.progress, Some(1.0));
            assert_eq!(task.result, Some(String::new()));
            let _ = await_terminal(&mut rx, "http 202").await;
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_server_side_failure_and_cancelled_status_finish_the_task() {
        let body = async {
            let mock = HttpTaskMock::spawn().await;
            let (runner, mut rx) = runner_with_sink();
            let server = mock.server_spec();
            let start = start_http_task(&runner, &server, "task_fail").await;
            assert!(start.ok);
            let terminal = await_terminal(&mut rx, "http task_fail").await;
            assert_eq!(terminal.status, McpTaskStatus::Failed);
            // TS asymmetry, preserved: the stdio poll folds task.error
            // into the failed finish, the http poll only sets the status.
            assert_eq!(terminal.error, None);

            let (runner, mut rx) = runner_with_sink();
            let start = start_http_task(&runner, &server, "task_cancel_status").await;
            assert!(start.ok);
            let terminal = await_terminal(&mut rx, "http task_cancel_status").await;
            assert_eq!(terminal.status, McpTaskStatus::Cancelled);
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_background_time_limit_fails_an_endless_task() {
        let body = async {
            let mock = HttpTaskMock::spawn().await;
            let (runner, mut rx) = runner_with_sink();
            let server = mock.server_spec();
            let start = start_http_task(&runner, &server, "always_working").await;
            assert!(start.ok, "accepted before the window closes");
            let terminal = await_terminal(&mut rx, "http always_working").await;
            assert_eq!(terminal.status, McpTaskStatus::Failed);
            assert_eq!(
                terminal.error.as_deref(),
                Some("MCP task exceeded the background time limit.")
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_cancel_notifies_the_server_and_stops_polling() {
        let body = async {
            let mock = HttpTaskMock::spawn().await;
            let (runner, mut rx) = runner_with_sink();
            let server = mock.server_spec();
            let start = start_http_task(&runner, &server, "task_ok").await;
            assert!(start.ok);
            let id = start.task.expect("record view").id;
            assert!(runner.cancel(Some(&id)));
            let terminal = await_terminal(&mut rx, "http cancel").await;
            assert_eq!(terminal.status, McpTaskStatus::Cancelled);
            // The cancel RPC races the terminal event — wait for the log.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let (entries, cancel_index) = loop {
                let entries = mock.log.lock().unwrap().clone();
                if let Some(index) = entries
                    .iter()
                    .position(|entry| entry["method"] == json!("tasks/cancel"))
                {
                    break (entries, index);
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "tasks/cancel never logged"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            };
            let cancel = &entries[cancel_index];
            assert_eq!(cancel["params"], json!({"taskId": "t-1"}));
            // The cancel stops the poll loop: nothing after it.
            let cancel_index = entries
                .iter()
                .position(|entry| entry["method"] == json!("tasks/cancel"))
                .unwrap();
            let polled_after = entries[cancel_index + 1..]
                .iter()
                .any(|entry| entry["method"] == json!("tasks/get"));
            assert!(!polled_after, "polling stopped at the cancel");
            assert!(!runner.cancel(Some(&id)), "no second cancel");
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_authorization_header_and_env_headers_reach_the_server() {
        let body = async {
            let mock = HttpTaskMock::spawn().await;
            let (runner, mut rx) = runner_with_sink_and_auth(Arc::new(|_id, _url| {
                Some("Bearer task-token-1".to_string())
            }));
            let mut server = mock.server_spec();
            server["env"] = json!([{"name": "X-Mock-Env", "value": "header-value"}]);
            let start = start_http_task(&runner, &server, "task_ok").await;
            assert!(start.ok);
            let _ = await_terminal(&mut rx, "http auth").await;
            let entries = mock.log.lock().unwrap().clone();
            let initialize = entries
                .iter()
                .find(|entry| entry["method"] == json!("initialize"))
                .expect("initialize logged");
            assert_eq!(
                initialize["authorization"],
                json!(Some("Bearer task-token-1").map(str::to_string)),
                "the shell auth header went out"
            );
            assert_eq!(
                initialize["x-mock-env"],
                json!(Some("header-value").map(str::to_string)),
                "env pairs ride as headers"
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn start_rejects_invalid_input_without_spawning_anything() {
        let body = async {
            let (runner, _rx) = runner_with_sink();
            let start =
                McpTaskRunner::start(&runner, None, Some(&json!("t")), Some(&json!({}))).await;
            assert!(!start.ok);
            assert_eq!(start.error.as_deref(), Some("No MCP server selected."));
            assert!(runner.list().is_empty());
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }
}
