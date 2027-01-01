//! Remote control layer — a port of VibeCode2's `src/main/remote-ipc.ts`.
//!
//! Off by default and fail-closed: nothing starts until `remote:configure`
//! explicitly enables it. The loopback HTTP API (bearer token) and the
//! Telegram/Discord/Slack gateways route inbound messages to the renderer over
//! `workspace:remote:message` / `:cancel` / `:select` / `:new` / `:close` /
//! `:decision` events, and the renderer answers through the `remote:reply`,
//! `remote:event` and `remote:control-reply` IPC methods with the same wire
//! shapes the Electron preload exposed.
//!
//! Ported faithfully with two deliberate, documented deviations:
//!
//! 1. **Configurable gateway base URLs** (the only behavioral adaptation):
//!    the TypeScript hardcoded `https://api.telegram.org`,
//!    `https://discord.com/api/v10` and `https://slack.com/api`. Those stay
//!    the defaults, but `GatewayEndpoints` (or the `VIBECODE3_TELEGRAM_API_URL`,
//!    `VIBECODE3_DISCORD_API_URL` and `VIBECODE3_SLACK_API_URL` env vars) can
//!    point the gateways at a loopback mock so tests never touch real
//!    services.
//! 2. **Journal storage**: the prompt-idempotency/replay journal keeps the
//!    exact `AcpEvents` semantics (durable per-session cursors, 128-event /
//!    1 MiB replay pages, 2000-event pruning, idempotent prompt admission)
//!    but is backed by an atomically-written `acp-events.json` file instead of
//!    SQLite, keeping this workspace free of native dependencies. The file is
//!    internal state, never part of the wire contract.
//!
//! App identity strings say "VibeCode3" (this app); the wire constant
//! `vibecode2-active` is kept verbatim because the renderer matches it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot};

use vibe_workspace::store::now_ms;

pub const DEFAULT_PORT: u16 = 47821;
/// Wire constant the renderer matches (`workspace:remote:close` handler).
pub const ACP_ACTIVE_SESSION_ID: &str = "vibecode2-active";
const CONFIG_FILE: &str = "remote.json";
const CURSORS_FILE: &str = "gateway-cursors.json";
const JOURNAL_FILE: &str = "acp-events.json";
const PAGE_BYTES: usize = 1024 * 1024;
const MAX_EVENTS: usize = 2000;
const MAX_BODY_BYTES: usize = 64_000;
const PROMPT_TIMEOUT_MS: u64 = 5 * 60_000;
/// Audit F9: a stalled loopback client must not pin a task + socket
/// forever. The whole request (headers + body) is bounded by this.
const LOOPBACK_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Audit F9: response writes get the same bound, so a dead reader cannot
/// pin the connection task either.
const LOOPBACK_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Audit F11: `session/new` waited only 350 ms — a merely slow renderer
/// fell into the legacy alias branch while it was still creating a real
/// chat. Every other control call waits 8 s; session/new matches.
const SESSION_NEW_TIMEOUT_MS: u64 = 8000;
const APP_NAME: &str = "VibeCode3";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

const TELEGRAM_DEFAULT_BASE: &str = "https://api.telegram.org";
const DISCORD_DEFAULT_BASE: &str = "https://discord.com/api/v10";
const SLACK_DEFAULT_BASE: &str = "https://slack.com/api";

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::getrandom(&mut buf).expect("OS randomness unavailable");
    hex::encode(buf)
}

/// `safeSessionId` from the TS: plain id charset, no `..`, max 120 chars.
fn safe_session_id(raw: &str) -> Option<&str> {
    if raw.contains("..") || raw.is_empty() || raw.len() > 120 {
        return None;
    }
    let mut chars = raw.chars();
    if !chars.next()?.is_ascii_alphanumeric() {
        return None;
    }
    if chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        Some(raw)
    } else {
        None
    }
}

fn safe_session_id_owned(raw: &str) -> Option<String> {
    safe_session_id(raw).map(str::to_string)
}

/// JS `String.slice` semantics via chars (tokens can be arbitrary UTF-8).
fn char_truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Audit F9: constant-time equality for the bearer check. A plain `!=`
/// short-circuits on the first differing byte; this scans the full length
/// (folding the length difference into the accumulator) so the timing
/// does not leak how much of a guessed token was right.
fn constant_time_eq(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    let mut diff = (left.len() ^ right.len()) as u8;
    for index in 0..left.len().max(right.len()) {
        let l = left.get(index).copied().unwrap_or(0);
        let r = right.get(index).copied().unwrap_or(0);
        diff |= l ^ r;
    }
    diff == 0
}

fn token_preview(token: &str) -> String {
    let prefix: String = token.chars().take(6).collect();
    let suffix: String = token
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{prefix}…{suffix}")
}

/// JS truthiness for `Option<String>` config fields (`Boolean(value)`).
fn truthy(value: &Option<String>) -> bool {
    value.as_deref().map(|v| !v.is_empty()).unwrap_or(false)
}

fn urlencode(raw: &str) -> String {
    let mut out = String::new();
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "other"
    }
}

/// `String(id)` for a JSON-RPC id value (used in idempotency keys).
fn rpc_id_key(id: &Value) -> String {
    match id {
        Value::Null => "null".into(),
        Value::Number(number) => match number.as_f64() {
            Some(value) if value.fract() == 0.0 && value.abs() < 1e15 => {
                format!("{}", value as i64)
            }
            _ => number.to_string(),
        },
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn json_number_key(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => number.as_f64().map(|v| {
            if v.fract() == 0.0 && v.abs() < 1e15 {
                format!("{}", v as i64)
            } else {
                format!("{v}")
            }
        }),
        _ => None,
    }
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;
    // Atomic tmp+rename (mirrors the harness token store): a crash mid-write
    // can never leave a truncated journal behind. The audit found the old
    // truncate-in-place silently reset the whole journal on crash.
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
    }
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

// ---------------------------------------------------------------------------
// Renderer sink
// ---------------------------------------------------------------------------

/// What `getWindow()` + `webContents.send` were in the Electron main process.
pub trait RendererSink: Send + Sync {
    /// True while the app window exists (the TS checked `isDestroyed`).
    fn window_open(&self) -> bool;
    /// Deliver an event to the renderer; false when the window is gone.
    fn send(&self, channel: &str, payload: &Value) -> bool;
}

/// Production sink: emits on the Tauri event bus, only while the window lives.
pub struct AppSink {
    pub app: tauri::AppHandle,
}

impl RendererSink for AppSink {
    fn window_open(&self) -> bool {
        use tauri::Manager;
        self.app.get_webview_window("main").is_some()
    }

    fn send(&self, channel: &str, payload: &Value) -> bool {
        if !self.window_open() {
            return false;
        }
        use tauri::Emitter;
        let _ = self.app.emit(channel, payload);
        true
    }
}

// ---------------------------------------------------------------------------
// Options + config
// ---------------------------------------------------------------------------

/// Outbound gateway API bases. The only deliberate adaptation of the TS port:
/// defaults match the hardcoded TS URLs, but tests point these at loopback.
#[derive(Clone, Debug)]
pub struct GatewayEndpoints {
    pub telegram_base: String,
    pub discord_base: String,
    pub slack_base: String,
}

impl Default for GatewayEndpoints {
    fn default() -> Self {
        Self {
            telegram_base: TELEGRAM_DEFAULT_BASE.into(),
            discord_base: DISCORD_DEFAULT_BASE.into(),
            slack_base: SLACK_DEFAULT_BASE.into(),
        }
    }
}

impl GatewayEndpoints {
    pub fn from_env() -> Self {
        let read = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Self {
            telegram_base: read("VIBECODE3_TELEGRAM_API_URL")
                .unwrap_or_else(|| TELEGRAM_DEFAULT_BASE.into()),
            discord_base: read("VIBECODE3_DISCORD_API_URL")
                .unwrap_or_else(|| DISCORD_DEFAULT_BASE.into()),
            slack_base: read("VIBECODE3_SLACK_API_URL")
                .unwrap_or_else(|| SLACK_DEFAULT_BASE.into()),
        }
    }
}

pub struct RemoteOptions {
    pub store_dir: PathBuf,
    /// Gateway poll cadence override; tests shorten it (TS `pollIntervalMs`).
    pub poll_interval_ms: Option<u64>,
    pub endpoints: GatewayEndpoints,
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RemoteConfig {
    enabled: bool,
    port: u16,
    token: String,
    telegram_bot_token: Option<String>,
    telegram_chat_id: Option<String>,
    discord_bot_token: Option<String>,
    discord_channel_id: Option<String>,
    slack_bot_token: Option<String>,
    slack_channel_id: Option<String>,
}

impl RemoteConfig {
    fn default_config() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_PORT,
            token: random_hex(24),
            ..Default::default()
        }
    }

    /// The TS `load()`: strict per-field validation, corrupt file → defaults.
    fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default_config();
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            return Self::default_config();
        };
        let object = parsed.as_object().cloned().unwrap_or_default();
        let port = object
            .get("port")
            .and_then(Value::as_u64)
            .filter(|port| *port > 0 && *port < 65536)
            .map(|port| port as u16)
            .unwrap_or(DEFAULT_PORT);
        let token = object
            .get("token")
            .and_then(Value::as_str)
            .filter(|token| token.len() >= 16)
            .map(str::to_string)
            .unwrap_or_else(|| random_hex(24));
        let field = |name: &str| object.get(name).and_then(Value::as_str).map(str::to_string);
        Self {
            enabled: object.get("enabled") == Some(&Value::Bool(true)),
            port,
            token,
            telegram_bot_token: field("telegramBotToken"),
            telegram_chat_id: field("telegramChatId"),
            discord_bot_token: field("discordBotToken"),
            discord_channel_id: field("discordChannelId"),
            slack_bot_token: field("slackBotToken"),
            slack_channel_id: field("slackChannelId"),
        }
    }
}

/// Audit F10: gateway poll cursors, persisted so a restart resumes where
/// the last poll left off instead of re-delivering recent messages as new
/// prompts. Written with `write_private` (atomic tmp+rename, 0600).
#[derive(Clone, Default)]
struct GatewayCursors {
    telegram_offset: i64,
    last_discord_id: String,
    last_slack_ts: String,
}

impl GatewayCursors {
    fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            return Self::default();
        };
        Self {
            telegram_offset: parsed
                .get("telegramOffset")
                .and_then(Value::as_i64)
                .filter(|offset| *offset >= 0)
                .unwrap_or(0),
            last_discord_id: parsed
                .get("lastDiscordId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            last_slack_ts: parsed
                .get("lastSlackTs")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "telegramOffset": self.telegram_offset,
            "lastDiscordId": self.last_discord_id,
            "lastSlackTs": self.last_slack_ts,
        })
    }
}

// ---------------------------------------------------------------------------
// Stored sessions (the lenient TS reader, independent of the store sanitizer)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct StoredSessionEntry {
    session_id: String,
    title: String,
    project_root: String,
    updated_at: Option<i64>,
    turns: Option<i64>,
}

/// Mirrors the TS `readStoredSessions`: raw sessions.json with light validation.
fn read_stored_sessions(store_dir: &Path) -> Vec<StoredSessionEntry> {
    let Ok(raw) = std::fs::read_to_string(store_dir.join("sessions.json")) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(items) = parsed.get("sessions").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let Some(record) = item.as_object() else {
            continue;
        };
        let Some(id) = record
            .get("id")
            .and_then(Value::as_str)
            .and_then(safe_session_id_owned)
        else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        let finite = |value: &Value| {
            value
                .as_f64()
                .filter(|number| number.is_finite())
                .map(|number| number as i64)
        };
        out.push(StoredSessionEntry {
            session_id: id,
            title: record
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            project_root: record
                .get("projectRoot")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            updated_at: record.get("updatedAt").and_then(finite),
            turns: record.get("turns").and_then(finite),
        });
    }
    out
}

fn stored_session_exists(store_dir: &Path, id: &str) -> bool {
    read_stored_sessions(store_dir)
        .iter()
        .any(|entry| entry.session_id == id)
}

fn stored_session(store_dir: &Path, id: Option<&str>) -> Option<StoredSessionEntry> {
    let id = safe_session_id(id?)?;
    read_stored_sessions(store_dir)
        .into_iter()
        .find(|entry| entry.session_id == id)
}

/// The TS `storeCollectionCount`: raw collection array length, null on error.
fn store_collection_count(store_dir: &Path, file: &str, key: &str) -> Option<usize> {
    let raw = std::fs::read_to_string(store_dir.join(file)).ok()?;
    let parsed = serde_json::from_str::<Value>(&raw).ok()?;
    parsed
        .get(key)
        .and_then(Value::as_array)
        .map(|items| items.len())
}

// ---------------------------------------------------------------------------
// ACP journal — same semantics as `acp-events.ts`, JSON-file backed
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct JournalEventRow {
    cursor: u64,
    body: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptRow {
    key: String,
    session: String,
    message_id: String,
    text: String,
    status: String,
    result: Option<String>,
    error: Option<String>,
    created_at: u64,
    updated_at: u64,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct JournalState {
    events: HashMap<String, Vec<JournalEventRow>>,
    pruned_through: HashMap<String, u64>,
    prompts: Vec<PromptRow>,
}

struct Admission {
    duplicate: bool,
    status: String,
    result: Option<Value>,
    error: Option<String>,
    conflict: bool,
}

struct AcpJournal {
    path: PathBuf,
    max_events: usize,
    state: Mutex<JournalState>,
}

impl AcpJournal {
    fn new(path: PathBuf, max_events: usize) -> Self {
        let state = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<JournalState>(&raw).ok())
            .unwrap_or_default();
        Self {
            path,
            max_events,
            state: Mutex::new(state),
        }
    }

    fn persist(&self, state: &JournalState) {
        let Ok(body) = serde_json::to_vec(state) else {
            return;
        };
        let _ = write_private(&self.path, &body);
    }

    /// Prompts left `running` by a dead process are failed, never re-executed.
    fn recover_in_flight_prompts(&self) {
        let mut state = self.state.lock().unwrap();
        let now = now_ms();
        let mut changed = false;
        for row in state.prompts.iter_mut() {
            if row.status == "running" {
                row.status = "failed".into();
                row.error = Some(format!("{APP_NAME} restarted before this prompt finished."));
                row.updated_at = now;
                changed = true;
            }
        }
        if changed {
            self.persist(&state);
        }
    }

    /// Idempotent prompt admission: first admission starts work; retries never
    /// duplicate it. Same key + same text = duplicate; different text = conflict.
    fn admit_prompt(&self, key: &str, session: &str, message_id: &str, text: &str) -> Admission {
        let mut state = self.state.lock().unwrap();
        if let Some(existing) = state.prompts.iter().find(|row| row.key == key) {
            if existing.text != text {
                return Admission {
                    duplicate: true,
                    status: "failed".into(),
                    error: Some("The same message id was reused for different prompt text.".into()),
                    conflict: true,
                    result: None,
                };
            }
            let result = existing
                .result
                .as_ref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            return Admission {
                duplicate: true,
                status: existing.status.clone(),
                result,
                error: existing.error.clone(),
                conflict: false,
            };
        }
        let now = now_ms();
        state.prompts.push(PromptRow {
            key: key.to_string(),
            session: session.to_string(),
            message_id: message_id.to_string(),
            text: text.to_string(),
            status: "running".into(),
            result: None,
            error: None,
            created_at: now,
            updated_at: now,
        });
        self.persist(&state);
        Admission {
            duplicate: false,
            status: "running".into(),
            result: None,
            error: None,
            conflict: false,
        }
    }

    fn finish_prompt(&self, key: &str, status: &str, result: Option<Value>, error: Option<String>) {
        let mut state = self.state.lock().unwrap();
        let Some(row) = state.prompts.iter_mut().find(|row| row.key == key) else {
            return;
        };
        row.status = status.to_string();
        row.result = result
            .as_ref()
            .and_then(|value| serde_json::to_string(value).ok());
        row.error = error;
        row.updated_at = now_ms();
        self.persist(&state);
    }

    /// Append a session update; returns its durable cursor.
    fn append(&self, session: &str, update: &Value) -> Result<u64, String> {
        let body = serde_json::to_string(update)
            .map_err(|_| "ACP event exceeds replay page size".to_string())?;
        if body.len() > PAGE_BYTES {
            return Err("ACP event exceeds replay page size".into());
        }
        let mut state = self.state.lock().unwrap();
        let rows = state.events.entry(session.to_string()).or_default();
        let cursor = rows.last().map(|row| row.cursor + 1).unwrap_or(1);
        rows.push(JournalEventRow { cursor, body });
        if self.max_events > 0 && rows.len() > self.max_events {
            let excess = rows.len() - self.max_events;
            let through = rows[excess - 1].cursor;
            rows.drain(..excess);
            let pruned = state.pruned_through.entry(session.to_string()).or_insert(0);
            *pruned = (*pruned).max(through);
        }
        self.persist(&state);
        Ok(cursor)
    }

    /// Paged replay: 128 events / 1 MiB pages with durable, independent cursors.
    fn replay(&self, session: &str, after: u64) -> Value {
        let state = self.state.lock().unwrap();
        let pruned_through = state.pruned_through.get(session).copied().unwrap_or(0);
        let reset = after < pruned_through;
        let mut events = Vec::new();
        let mut cursor = after;
        let mut bytes = 0usize;
        let mut has_more = false;
        if let Some(rows) = state.events.get(session) {
            for row in rows.iter().filter(|row| row.cursor > after).take(129) {
                bytes += row.body.len();
                if events.len() >= 128 || bytes > PAGE_BYTES {
                    has_more = true;
                    break;
                }
                cursor = row.cursor;
                let update = serde_json::from_str::<Value>(&row.body).unwrap_or(Value::Null);
                events.push(json!({"cursor": cursor, "update": update}));
            }
        }
        let mut value = json!({"events": events, "cursor": cursor, "hasMore": has_more});
        if reset {
            value["reset"] = json!(true);
            value["prunedThrough"] = json!(pruned_through);
        }
        value
    }
}

// ---------------------------------------------------------------------------
// Pending prompts + control calls
// ---------------------------------------------------------------------------

enum ReplyRoute {
    Telegram { chat_id: String },
    Discord { channel_id: String },
    Slack { channel_id: String },
}

#[derive(Clone)]
struct ReplyOutcome {
    text: String,
    stop_reason: String,
    cursor: u64,
    error: Option<String>,
}

enum PromptMsg {
    Frame(String),
    Outcome(Option<ReplyOutcome>),
}

struct PendingEntry {
    chat_id: Option<String>,
    acp_session_id: Option<String>,
    bound_session_id: Mutex<Option<String>>,
    targeted: bool,
    cancelling: Mutex<bool>,
    reply_route: Option<ReplyRoute>,
    stream: Option<mpsc::Sender<PromptMsg>>,
    stream_dead: AtomicBool,
    resolver: Mutex<Option<oneshot::Sender<ReplyOutcome>>>,
    admission_key: Option<String>,
}

impl PendingEntry {
    fn journal_session(&self) -> Option<String> {
        self.bound_session_id
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.acp_session_id.clone())
    }

    /// Non-gateway entries are ACP prompts (the TS `target.events` check).
    fn is_acp_prompt(&self) -> bool {
        self.resolver.lock().unwrap().is_some()
    }
}

struct Answer {
    stop_reason: String,
    text: String,
    cursor: u64,
}

#[derive(Clone)]
struct ControlResult {
    ok: bool,
    session_id: Option<String>,
    title: Option<String>,
    project_root: Option<String>,
    closed: Option<i64>,
    error: Option<String>,
    reason: Option<&'static str>,
}

impl ControlResult {
    fn failed(error: &str, reason: &'static str) -> Self {
        Self {
            ok: false,
            session_id: None,
            title: None,
            project_root: None,
            closed: None,
            error: Some(error.to_string()),
            reason: Some(reason),
        }
    }

    /// The TS `remote:control-reply` validation: safe ids, sliced strings.
    fn parse(raw: &Value) -> Option<Self> {
        let object = raw.as_object()?;
        let mut result = Self {
            ok: object.get("ok") == Some(&Value::Bool(true)),
            session_id: None,
            title: None,
            project_root: None,
            closed: None,
            error: None,
            reason: None,
        };
        if let Some(id) = object
            .get("sessionId")
            .and_then(Value::as_str)
            .and_then(safe_session_id_owned)
        {
            result.session_id = Some(id);
        }
        if let Some(title) = object.get("title").and_then(Value::as_str) {
            result.title = Some(char_truncate(title, 300));
        }
        if let Some(root) = object.get("projectRoot").and_then(Value::as_str) {
            result.project_root = Some(char_truncate(root, 1000));
        }
        if let Some(closed) = object
            .get("closed")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
        {
            result.closed = Some(closed.max(0.0).floor() as i64);
        }
        if let Some(error) = object.get("error").and_then(Value::as_str) {
            result.error = Some(char_truncate(error, 300));
        }
        Some(result)
    }
}

// ---------------------------------------------------------------------------
// The hub
// ---------------------------------------------------------------------------

pub struct RemoteHub {
    options: RemoteOptions,
    client: reqwest::Client,
    sink: Arc<dyn RendererSink>,
    started_at: std::time::Instant,
    journal: AcpJournal,
    config: Mutex<RemoteConfig>,
    last_error: Mutex<Option<String>>,
    active_session_id: Mutex<Option<String>>,
    pending: Mutex<HashMap<String, Arc<PendingEntry>>>,
    prompt_waiters: Mutex<HashMap<String, broadcast::Sender<ReplyOutcome>>>,
    control_pending: Mutex<HashMap<String, oneshot::Sender<ControlResult>>>,
    server: Mutex<Option<tokio::task::JoinHandle<()>>>,
    pollers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    telegram_offset: Mutex<i64>,
    last_discord_id: Mutex<String>,
    last_slack_ts: Mutex<String>,
}

impl RemoteHub {
    pub fn new(
        options: RemoteOptions,
        client: reqwest::Client,
        sink: Arc<dyn RendererSink>,
    ) -> Arc<Self> {
        let journal = AcpJournal::new(options.store_dir.join(JOURNAL_FILE), MAX_EVENTS);
        let config = RemoteConfig::load(&options.store_dir.join(CONFIG_FILE));
        // Audit F10: resume gateway polls from the persisted cursors so a
        // restart does not re-deliver recent messages as new prompts.
        let cursors = GatewayCursors::load(&options.store_dir.join(CURSORS_FILE));
        let hub = Arc::new(Self {
            options,
            client,
            sink,
            started_at: std::time::Instant::now(),
            journal,
            config: Mutex::new(config),
            last_error: Mutex::new(None),
            active_session_id: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            prompt_waiters: Mutex::new(HashMap::new()),
            control_pending: Mutex::new(HashMap::new()),
            server: Mutex::new(None),
            pollers: Mutex::new(Vec::new()),
            telegram_offset: Mutex::new(cursors.telegram_offset),
            last_discord_id: Mutex::new(cursors.last_discord_id),
            last_slack_ts: Mutex::new(cursors.last_slack_ts),
        });
        // Best effort like the TS: an unreadable journal is handled by the
        // normal request path.
        hub.journal.recover_in_flight_prompts();
        hub.persist();
        hub.sync_services();
        hub
    }

    fn set_last_error(&self, message: &str) {
        *self.last_error.lock().unwrap() = Some(message.to_string());
    }

    fn persist(&self) {
        let config = self.config.lock().unwrap().clone();
        let file = self.options.store_dir.join(CONFIG_FILE);
        let _ = std::fs::create_dir_all(&self.options.store_dir);
        let body = format!(
            "{}\n",
            serde_json::to_string_pretty(&config).unwrap_or_default()
        );
        if write_private(&file, body.as_bytes()).is_err() {
            self.set_last_error("Could not save remote settings.");
        }
    }

    /// Audit F10: persist the three gateway cursors (atomic 0600 write,
    /// the same discipline as `persist`). Called whenever a poll advances
    /// a cursor, so the next hub resumes instead of re-delivering.
    fn persist_cursors(&self) {
        let cursors = GatewayCursors {
            telegram_offset: *self.telegram_offset.lock().unwrap(),
            last_discord_id: self.last_discord_id.lock().unwrap().clone(),
            last_slack_ts: self.last_slack_ts.lock().unwrap().clone(),
        };
        let file = self.options.store_dir.join(CURSORS_FILE);
        let _ = std::fs::create_dir_all(&self.options.store_dir);
        let body = format!("{}\n", serde_json::to_string_pretty(&cursors.to_value()).unwrap_or_default());
        if write_private(&file, body.as_bytes()).is_err() {
            self.set_last_error("Could not save gateway cursors.");
        }
    }

    // -- renderer bridge ----------------------------------------------------

    fn send_to_window(&self, payload: &Value) -> bool {
        self.sink.send("workspace:remote:message", payload)
    }

    /// Main → renderer request/response control call, bounded by a timeout.
    async fn request_renderer(
        &self,
        channel: &str,
        payload: Value,
        timeout_ms: u64,
    ) -> ControlResult {
        if !self.sink.window_open() {
            return ControlResult::failed("The VibeCode3 window is not open.", "window-closed");
        }
        let request_id = random_hex(8);
        let mut payload = payload;
        if let Some(object) = payload.as_object_mut() {
            object.insert("requestId".into(), json!(request_id));
        }
        let (tx, rx) = oneshot::channel();
        self.control_pending
            .lock()
            .unwrap()
            .insert(request_id.clone(), tx);
        if !self.sink.send(channel, &payload) {
            self.control_pending.lock().unwrap().remove(&request_id);
            return ControlResult::failed("Could not reach the VibeCode3 window.", "send-failed");
        }
        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) | Err(_) => {
                self.control_pending.lock().unwrap().remove(&request_id);
                ControlResult::failed("The VibeCode3 window did not answer.", "timeout")
            }
        }
    }

    fn handle_control_reply_value(&self, args: &[Value]) -> bool {
        let Some(request_id) = args.first().and_then(Value::as_str) else {
            return false;
        };
        let Some(raw) = args.get(1).filter(|value| value.is_object()) else {
            return false;
        };
        let Some(result) = ControlResult::parse(raw) else {
            return false;
        };
        let Some(sender) = self.control_pending.lock().unwrap().remove(request_id) else {
            return false;
        };
        let _ = sender.send(result);
        true
    }

    // -- status / configure --------------------------------------------------

    fn status_value(&self) -> Value {
        let config = self.config.lock().unwrap().clone();
        let running = self.server.lock().unwrap().is_some();
        json!({
            "enabled": config.enabled,
            "running": running,
            "url": if running { Some(format!("http://127.0.0.1:{}", config.port)) } else { None },
            "tokenPreview": (!config.token.is_empty()).then(|| token_preview(&config.token)),
            "hasTelegramToken": truthy(&config.telegram_bot_token),
            "telegramChatId": config.telegram_chat_id.clone(),
            "hasDiscordToken": truthy(&config.discord_bot_token),
            "discordChannelId": config.discord_channel_id.clone(),
            "hasSlackToken": truthy(&config.slack_bot_token),
            "slackChannelId": config.slack_channel_id.clone(),
            "lastError": self.last_error.lock().unwrap().clone(),
        })
    }

    fn configure(self: &Arc<Self>, patch: Option<&Value>) -> Value {
        let Some(object) = patch
            .filter(|value| value.is_object())
            .and_then(Value::as_object)
        else {
            return self.status_value();
        };
        {
            let mut config = self.config.lock().unwrap();
            if let Some(enabled) = object.get("enabled").and_then(Value::as_bool) {
                config.enabled = enabled;
            }
            if let Some(port) = object
                .get("port")
                .and_then(Value::as_f64)
                .filter(|port| port.fract() == 0.0 && *port > 0.0 && *port < 65536.0)
            {
                config.port = port as u16;
            }
            if let Some(token) = object.get("token").and_then(Value::as_str) {
                let token = token.trim();
                if token.len() >= 16 {
                    config.token = token.to_string();
                }
            }
            let token_key = |key: &str, slot: &mut Option<String>| {
                if let Some(token) = object.get(key).and_then(Value::as_str) {
                    let token = token.trim();
                    *slot = (!token.is_empty()).then(|| token.to_string());
                }
            };
            token_key("telegramBotToken", &mut config.telegram_bot_token);
            token_key("telegramChatId", &mut config.telegram_chat_id);
            token_key("discordBotToken", &mut config.discord_bot_token);
            token_key("discordChannelId", &mut config.discord_channel_id);
            token_key("slackBotToken", &mut config.slack_bot_token);
            token_key("slackChannelId", &mut config.slack_channel_id);
        }
        self.persist();
        if !self.config.lock().unwrap().enabled {
            self.stop_server();
        }
        self.sync_services();
        self.status_value()
    }

    // -- services ------------------------------------------------------------

    fn sync_services(self: &Arc<Self>) {
        let config = self.config.lock().unwrap().clone();
        if config.enabled {
            self.start_server();
        } else {
            self.stop_server();
        }
        let mut pollers = self.pollers.lock().unwrap();
        for handle in pollers.drain(..) {
            handle.abort();
        }
        let interval = self.options.poll_interval_ms;
        if config.enabled && truthy(&config.telegram_bot_token) {
            let hub = Arc::clone(self);
            pollers.push(tokio::spawn(async move {
                hub.poll_telegram().await;
                let mut ticker =
                    tokio::time::interval(Duration::from_millis(interval.unwrap_or(4000)));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticker.tick().await;
                    hub.poll_telegram().await;
                }
            }));
        }
        if config.enabled && truthy(&config.discord_bot_token) && truthy(&config.discord_channel_id)
        {
            let hub = Arc::clone(self);
            pollers.push(tokio::spawn(async move {
                hub.poll_discord().await;
                let mut ticker =
                    tokio::time::interval(Duration::from_millis(interval.unwrap_or(2500)));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticker.tick().await;
                    hub.poll_discord().await;
                }
            }));
        }
        if config.enabled && truthy(&config.slack_bot_token) && truthy(&config.slack_channel_id) {
            let hub = Arc::clone(self);
            pollers.push(tokio::spawn(async move {
                hub.poll_slack().await;
                let mut ticker =
                    tokio::time::interval(Duration::from_millis(interval.unwrap_or(3000)));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticker.tick().await;
                    hub.poll_slack().await;
                }
            }));
        }
    }

    fn start_server(self: &Arc<Self>) {
        if self.server.lock().unwrap().is_some() {
            return;
        }
        let config = self.config.lock().unwrap().clone();
        match std::net::TcpListener::bind(("127.0.0.1", config.port)) {
            Ok(listener) => {
                let Ok(listener) = listener
                    .set_nonblocking(true)
                    .and_then(|_| tokio::net::TcpListener::from_std(listener))
                else {
                    return;
                };
                *self.last_error.lock().unwrap() = None;
                let hub = Arc::clone(self);
                let handle = tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        let hub = Arc::clone(&hub);
                        tokio::spawn(async move {
                            handle_connection(hub, stream).await;
                        });
                    }
                });
                *self.server.lock().unwrap() = Some(handle);
            }
            Err(error) => {
                self.set_last_error(&error.to_string());
            }
        }
    }

    fn stop_server(&self) {
        if let Some(handle) = self.server.lock().unwrap().take() {
            handle.abort();
        }
    }

    /// Test/dispose hook mirroring the TS `dispose()`: stop everything and
    /// settle in-flight work honestly instead of leaving it hanging.
    pub fn shutdown(&self) {
        self.stop_server();
        for handle in self.pollers.lock().unwrap().drain(..) {
            handle.abort();
        }
        let senders: Vec<_> = self
            .control_pending
            .lock()
            .unwrap()
            .drain()
            .map(|(_, tx)| tx)
            .collect();
        for sender in senders {
            let _ = sender.send(ControlResult::failed(
                "VibeCode3 is shutting down.",
                "window-closed",
            ));
        }
        let entries: Vec<_> = self
            .pending
            .lock()
            .unwrap()
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in entries {
            if entry.is_acp_prompt() {
                self.settle_entry(&entry, "VibeCode3 is shutting down.", "refusal");
            }
        }
    }

    // -- reply routing -------------------------------------------------------

    /// Resolve an ACP prompt: journal `turn_finished`, finish the admission,
    /// wake in-flight duplicates, then hand the outcome to the HTTP caller.
    fn settle_entry(&self, entry: &Arc<PendingEntry>, text: &str, stop_reason: &str) {
        let mut resolver = entry.resolver.lock().unwrap();
        let Some(sender) = resolver.take() else {
            return;
        };
        drop(resolver);
        let session = entry
            .journal_session()
            .unwrap_or_else(|| ACP_ACTIVE_SESSION_ID.to_string());
        let (cursor, journal_error) = match self.journal.append(
            &session,
            &json!({"sessionUpdate": "turn_finished", "stopReason": stop_reason, "_meta": {"text": text}}),
        ) {
            Ok(cursor) => (cursor, None),
            Err(error) => (0, Some(error)),
        };
        if let Some(key) = &entry.admission_key {
            if let Some(error) = &journal_error {
                self.journal
                    .finish_prompt(key, "failed", None, Some(error.clone()));
            } else {
                self.journal.finish_prompt(
                    key,
                    "completed",
                    Some(json!({"stopReason": stop_reason, "_meta": {"text": text}, "cursor": cursor})),
                    None,
                );
            }
            if let Some(waiter) = self.prompt_waiters.lock().unwrap().remove(key) {
                let _ = waiter.send(ReplyOutcome {
                    text: text.to_string(),
                    stop_reason: stop_reason.to_string(),
                    cursor,
                    error: journal_error.clone(),
                });
            }
        }
        let _ = sender.send(ReplyOutcome {
            text: text.to_string(),
            stop_reason: stop_reason.to_string(),
            cursor,
            error: journal_error,
        });
    }

    /// The TS `remote:event`: journal renderer updates for ACP prompts and
    /// forward them to any SSE reader. `session_bound` rebinds the target.
    fn dispatch_event(&self, entry: &Arc<PendingEntry>, update: Value) -> bool {
        if !entry.is_acp_prompt() {
            return false;
        }
        if update.get("sessionUpdate").and_then(Value::as_str) == Some("session_bound") {
            if !entry.targeted {
                if let Some(bound) = update
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .and_then(safe_session_id_owned)
                {
                    if stored_session_exists(&self.options.store_dir, &bound) {
                        *entry.bound_session_id.lock().unwrap() = Some(bound);
                    }
                }
            }
            return true;
        }
        let Some(session) = entry.journal_session() else {
            return false;
        };
        let Ok(cursor) = self.journal.append(&session, &update) else {
            return false;
        };
        if let Some(stream) = &entry.stream {
            if !entry.stream_dead.load(Ordering::Relaxed) {
                let frame = format!(
                    "id: {cursor}\nevent: session/update\ndata: {}\n\n",
                    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "cursor": cursor, "update": update}})
                );
                if stream.try_send(PromptMsg::Frame(frame)).is_err() {
                    entry.stream_dead.store(true, Ordering::Relaxed);
                }
            }
        }
        true
    }

    fn handle_event_value(&self, args: &[Value]) -> bool {
        let Some(id) = args.first().and_then(Value::as_str) else {
            return false;
        };
        let Some(update) = args.get(1).filter(|value| value.is_object()).cloned() else {
            return false;
        };
        let Some(entry) = self.pending.lock().unwrap().get(id).cloned() else {
            return false;
        };
        self.dispatch_event(&entry, update)
    }

    async fn handle_reply_value(self: &Arc<Self>, args: &[Value]) -> bool {
        let Some(id) = args.first().and_then(Value::as_str) else {
            return false;
        };
        let text = args.get(1).and_then(Value::as_str).unwrap_or("");
        let entry = self.pending.lock().unwrap().get(id).cloned();
        let Some(entry) = entry else { return false };
        self.pending.lock().unwrap().remove(id);
        let allowed = [
            "end_turn",
            "max_tokens",
            "max_turn_requests",
            "refusal",
            "cancelled",
        ];
        let requested = args
            .get(2)
            .and_then(Value::as_str)
            .filter(|reason| allowed.contains(reason));
        let cancelling = *entry.cancelling.lock().unwrap();
        let stop_reason = requested.map(str::to_string).unwrap_or_else(|| {
            if cancelling {
                "cancelled".into()
            } else {
                "end_turn".into()
            }
        });
        if entry.is_acp_prompt() {
            self.settle_entry(&entry, text, &stop_reason);
        }
        match &entry.reply_route {
            Some(ReplyRoute::Telegram { chat_id }) => {
                self.telegram_reply(chat_id, text).await;
            }
            Some(ReplyRoute::Discord { channel_id }) => {
                self.discord_reply(channel_id, text).await;
            }
            Some(ReplyRoute::Slack { channel_id }) => {
                self.slack_reply(channel_id, text).await;
            }
            None => {
                if let Some(chat_id) = &entry.chat_id {
                    self.telegram_reply(chat_id, text).await;
                }
            }
        }
        true
    }

    // -- gateways ------------------------------------------------------------

    async fn poll_telegram(self: &Arc<Self>) {
        let config = self.config.lock().unwrap().clone();
        if !config.enabled || !truthy(&config.telegram_bot_token) {
            return;
        }
        let token = config.telegram_bot_token.unwrap_or_default();
        let offset = *self.telegram_offset.lock().unwrap();
        let url = format!(
            "{}/bot{}/getUpdates?timeout=0&offset={offset}",
            self.options.endpoints.telegram_base, token
        );
        let Ok(response) = self.client.get(&url).send().await else {
            self.set_last_error("Telegram poll failed.");
            return;
        };
        let status = response.status().as_u16();
        if !response.status().is_success() {
            self.set_last_error(&format!("Telegram HTTP {status}"));
            return;
        }
        let Ok(payload) = response.json::<Value>().await else {
            self.set_last_error("Telegram poll failed.");
            return;
        };
        let Some(updates) = payload.get("result").and_then(Value::as_array) else {
            return;
        };
        for update in updates {
            let Some(update_id) = update.get("update_id").and_then(Value::as_i64) else {
                continue;
            };
            let next = (*self.telegram_offset.lock().unwrap()).max(update_id + 1);
            *self.telegram_offset.lock().unwrap() = next;
            let chat_id = update
                .pointer("/message/chat/id")
                .and_then(json_number_key)
                .unwrap_or_default();
            let text = update
                .pointer("/message/text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            if chat_id.is_empty() || text.is_empty() {
                continue;
            }
            if truthy(&config.telegram_chat_id)
                && config.telegram_chat_id.as_deref() != Some(chat_id.as_str())
            {
                continue;
            }
            let id = random_hex(8);
            let entry = PendingEntry {
                chat_id: Some(chat_id.clone()),
                acp_session_id: None,
                bound_session_id: Mutex::new(None),
                targeted: false,
                cancelling: Mutex::new(false),
                reply_route: Some(ReplyRoute::Telegram {
                    chat_id: chat_id.clone(),
                }),
                stream: None,
                stream_dead: AtomicBool::new(false),
                resolver: Mutex::new(None),
                admission_key: None,
            };
            self.pending
                .lock()
                .unwrap()
                .insert(id.clone(), Arc::new(entry));
            self.send_to_window(
                &json!({"id": id, "chatId": chat_id, "text": text, "sessionId": null}),
            );
        }
        // Audit F10: persist when this poll advanced the offset.
        if *self.telegram_offset.lock().unwrap() != offset {
            self.persist_cursors();
        }
    }

    async fn telegram_reply(&self, chat_id: &str, text: &str) {
        let config = self.config.lock().unwrap().clone();
        if !truthy(&config.telegram_bot_token) {
            return;
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let token = config.telegram_bot_token.unwrap_or_default();
        let url = format!(
            "{}/bot{}/sendMessage",
            self.options.endpoints.telegram_base, token
        );
        let body = json!({"chat_id": chat_id, "text": char_truncate(trimmed, 4000)});
        if self.client.post(&url).json(&body).send().await.is_err() {
            self.set_last_error("Telegram reply failed.");
        }
    }

    async fn poll_discord(self: &Arc<Self>) {
        let config = self.config.lock().unwrap().clone();
        if !config.enabled
            || !truthy(&config.discord_bot_token)
            || !truthy(&config.discord_channel_id)
        {
            return;
        }
        let token = config.discord_bot_token.unwrap_or_default();
        let channel_id = config.discord_channel_id.unwrap_or_default();
        let last = self.last_discord_id.lock().unwrap().clone();
        let mut url = format!(
            "{}/channels/{}/messages?limit=20",
            self.options.endpoints.discord_base,
            urlencode(&channel_id)
        );
        if !last.is_empty() {
            url.push_str(&format!("&after={last}"));
        }
        let Ok(response) = self
            .client
            .get(&url)
            .header("authorization", format!("Bot {token}"))
            .send()
            .await
        else {
            self.set_last_error("Discord poll failed.");
            return;
        };
        let status = response.status().as_u16();
        if !response.status().is_success() {
            self.set_last_error(&format!("Discord HTTP {status}"));
            return;
        }
        let Ok(payload) = response.json::<Value>().await else {
            self.set_last_error("Discord poll failed.");
            return;
        };
        let Some(messages) = payload.as_array() else {
            return;
        };
        let mut sorted: Vec<&Value> = messages.iter().collect();
        sorted.sort_by(|a, b| {
            let a = a.get("id").and_then(Value::as_str).unwrap_or("");
            let b = b.get("id").and_then(Value::as_str).unwrap_or("");
            a.cmp(b)
        });
        for message in sorted {
            let Some(message_id) = message.get("id").and_then(Value::as_str) else {
                continue;
            };
            if message_id.is_empty() {
                continue;
            }
            let mut last = self.last_discord_id.lock().unwrap();
            if last.is_empty() || message_id > last.as_str() {
                *last = message_id.to_string();
            }
            drop(last);
            if message.pointer("/author/bot") == Some(&Value::Bool(true)) {
                continue;
            }
            let text = message
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                continue;
            }
            let id = random_hex(8);
            let entry = PendingEntry {
                chat_id: None,
                acp_session_id: None,
                bound_session_id: Mutex::new(None),
                targeted: false,
                cancelling: Mutex::new(false),
                reply_route: Some(ReplyRoute::Discord {
                    channel_id: channel_id.clone(),
                }),
                stream: None,
                stream_dead: AtomicBool::new(false),
                resolver: Mutex::new(None),
                admission_key: None,
            };
            self.pending
                .lock()
                .unwrap()
                .insert(id.clone(), Arc::new(entry));
            self.send_to_window(
                &json!({"id": id, "chatId": null, "text": text, "sessionId": null}),
            );
        }
        // Audit F10: persist when this poll advanced the cursor.
        if self.last_discord_id.lock().unwrap().as_str() != last.as_str() {
            self.persist_cursors();
        }
    }

    async fn discord_reply(&self, channel_id: &str, text: &str) {
        let config = self.config.lock().unwrap().clone();
        if !truthy(&config.discord_bot_token) {
            return;
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let token = config.discord_bot_token.unwrap_or_default();
        let url = format!(
            "{}/channels/{}/messages",
            self.options.endpoints.discord_base,
            urlencode(channel_id)
        );
        let body = json!({"content": char_truncate(trimmed, 2000)});
        if self
            .client
            .post(&url)
            .header("authorization", format!("Bot {token}"))
            .json(&body)
            .send()
            .await
            .is_err()
        {
            self.set_last_error("Discord reply failed.");
        }
    }

    async fn poll_slack(self: &Arc<Self>) {
        let config = self.config.lock().unwrap().clone();
        if !config.enabled || !truthy(&config.slack_bot_token) || !truthy(&config.slack_channel_id)
        {
            return;
        }
        let token = config.slack_bot_token.unwrap_or_default();
        let channel_id = config.slack_channel_id.unwrap_or_default();
        let last = self.last_slack_ts.lock().unwrap().clone();
        let mut url = format!(
            "{}/conversations.history?channel={}&limit=20",
            self.options.endpoints.slack_base,
            urlencode(&channel_id)
        );
        if !last.is_empty() {
            url.push_str(&format!("&oldest={last}"));
        }
        let Ok(response) = self
            .client
            .get(&url)
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
        else {
            self.set_last_error("Slack poll failed.");
            return;
        };
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let payload = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
        if !(200..300).contains(&status) || payload.get("ok") == Some(&Value::Bool(false)) {
            let error = payload
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("HTTP {status}"));
            self.set_last_error(&format!("Slack {error}"));
            return;
        }
        let Some(messages) = payload.get("messages").and_then(Value::as_array) else {
            return;
        };
        let ts_number = |value: &Value| {
            value
                .get("ts")
                .and_then(Value::as_str)
                .and_then(|ts| ts.parse::<f64>().ok())
                .unwrap_or(0.0)
        };
        let mut sorted: Vec<&Value> = messages.iter().collect();
        sorted.sort_by(|a, b| {
            ts_number(a)
                .partial_cmp(&ts_number(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for message in sorted {
            let Some(ts) = message.get("ts").and_then(Value::as_str) else {
                continue;
            };
            if ts.is_empty() {
                continue;
            }
            let mut last = self.last_slack_ts.lock().unwrap();
            let newer = last.is_empty()
                || ts.parse::<f64>().unwrap_or(0.0) > last.parse::<f64>().unwrap_or(0.0);
            if newer {
                *last = ts.to_string();
            }
            drop(last);
            if message.get("bot_id").is_some()
                || message.get("subtype").and_then(Value::as_str) == Some("bot_message")
            {
                continue;
            }
            let text = message
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                continue;
            }
            let id = random_hex(8);
            let entry = PendingEntry {
                chat_id: None,
                acp_session_id: None,
                bound_session_id: Mutex::new(None),
                targeted: false,
                cancelling: Mutex::new(false),
                reply_route: Some(ReplyRoute::Slack {
                    channel_id: channel_id.clone(),
                }),
                stream: None,
                stream_dead: AtomicBool::new(false),
                resolver: Mutex::new(None),
                admission_key: None,
            };
            self.pending
                .lock()
                .unwrap()
                .insert(id.clone(), Arc::new(entry));
            self.send_to_window(
                &json!({"id": id, "chatId": null, "text": text, "sessionId": null}),
            );
        }
        // Audit F10: persist when this poll advanced the cursor.
        if self.last_slack_ts.lock().unwrap().as_str() != last.as_str() {
            self.persist_cursors();
        }
    }

    async fn slack_reply(&self, channel_id: &str, text: &str) {
        let config = self.config.lock().unwrap().clone();
        if !truthy(&config.slack_bot_token) {
            return;
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let token = config.slack_bot_token.unwrap_or_default();
        let url = format!("{}/chat.postMessage", self.options.endpoints.slack_base);
        let result = self
            .client
            .post(&url)
            .header("authorization", format!("Bearer {token}"))
            .form(&[
                ("channel", channel_id),
                ("text", char_truncate(trimmed, 3000).as_str()),
            ])
            .send()
            .await;
        match result {
            Ok(response) => {
                let status_ok = response.status().is_success();
                let payload = response.json::<Value>().await.unwrap_or(Value::Null);
                if !status_ok || payload.get("ok") == Some(&Value::Bool(false)) {
                    let error = payload.get("error").and_then(Value::as_str);
                    let message = match error {
                        Some(error) => format!("Slack reply failed: {error}."),
                        None => "Slack reply failed.".to_string(),
                    };
                    self.set_last_error(&message);
                }
            }
            Err(_) => self.set_last_error("Slack reply failed."),
        }
    }

    // -- loopback HTTP API ---------------------------------------------------

    async fn handle_http(self: &Arc<Self>, request: HttpRequest) -> HttpResponse {
        let result = self.handle_http_inner(request).await;
        result.unwrap_or_else(|_| HttpResponse::failed(500, "Internal error"))
    }

    async fn handle_http_inner(
        self: &Arc<Self>,
        request: HttpRequest,
    ) -> Result<HttpResponse, String> {
        if request.method == "GET" && request.path == "/health" {
            return Ok(HttpResponse::json(
                200,
                json!({"ok": true, "app": APP_NAME, "version": APP_VERSION}),
            ));
        }
        let config = self.config.lock().unwrap().clone();
        let auth = request.header("authorization").unwrap_or("");
        if !constant_time_eq(auth, &format!("Bearer {}", config.token)) {
            return Ok(HttpResponse::json(
                401,
                json!({"ok": false, "error": "Unauthorized"}),
            ));
        }
        if request.method == "GET" && (request.path == "/api/status" || request.path == "/status") {
            return Ok(HttpResponse::json(200, self.loopback_status(&config)));
        }
        if request.method == "POST" && request.path == "/api/message" {
            return self.handle_api_message(&request).await;
        }
        if request.method == "POST" && request.path == "/acp" {
            return self.handle_acp(&request).await;
        }
        Ok(HttpResponse::json(
            404,
            json!({"ok": false, "error": "Not found"}),
        ))
    }

    fn loopback_status(&self, config: &RemoteConfig) -> Value {
        let store_dir = self.options.store_dir.to_string_lossy().to_string();
        let active_id = self.active_session_id.lock().unwrap().clone();
        let active = stored_session(&self.options.store_dir, active_id.as_deref()).map(|entry| {
            json!({
                "sessionId": entry.session_id,
                "title": entry.title,
                "projectRoot": entry.project_root,
                "updatedAt": entry.updated_at,
                "turns": entry.turns,
            })
        });
        let pending = self.pending.lock().unwrap();
        let mut pending_sessions: Vec<String> = pending
            .values()
            .filter_map(|entry| entry.acp_session_id.clone())
            .filter(|id| !id.is_empty())
            .collect();
        pending_sessions.sort();
        pending_sessions.dedup();
        json!({
            "ok": true,
            "app": APP_NAME,
            "version": APP_VERSION,
            "running": self.server.lock().unwrap().is_some(),
            "uptimeSeconds": self.started_at.elapsed().as_secs(),
            "platform": platform_name(),
            "node": "none",
            "storeDir": store_dir,
            "activeSessionId": active_id,
            "activeSession": active,
            "pendingRequests": pending.len(),
            "pendingSessionIds": pending_sessions,
            "counts": {
                "sessions": store_collection_count(&self.options.store_dir, "sessions.json", "sessions"),
                "projects": store_collection_count(&self.options.store_dir, "projects.json", "projects"),
            },
            "channels": {
                "telegram": truthy(&config.telegram_bot_token),
                "discord": truthy(&config.discord_bot_token),
                "slack": truthy(&config.slack_bot_token),
            },
        })
    }

    async fn handle_api_message(
        self: &Arc<Self>,
        request: &HttpRequest,
    ) -> Result<HttpResponse, String> {
        let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
            return Ok(HttpResponse::json(
                400,
                json!({"ok": false, "error": "Invalid JSON"}),
            ));
        };
        if !body.is_object() {
            return Ok(HttpResponse::json(
                400,
                json!({"ok": false, "error": "Invalid JSON"}),
            ));
        }
        let text = body
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if text.is_empty() {
            return Ok(HttpResponse::json(
                400,
                json!({"ok": false, "error": "text is required"}),
            ));
        }
        let header_key = request
            .header("idempotency-key")
            .or_else(|| request.header("x-idempotency-key"))
            .map(str::trim)
            .unwrap_or("");
        let explicit_raw = match body.get("messageId").and_then(Value::as_str) {
            Some(explicit) => explicit.trim(),
            None => header_key,
        };
        if explicit_raw.len() > 120 {
            return Ok(HttpResponse::json(
                400,
                json!({"ok": false, "error": "messageId is too long"}),
            ));
        }
        let explicit_id = (!explicit_raw.is_empty()).then(|| explicit_raw.to_string());
        let mut session_id: Option<String> = None;
        if let Some(requested) = body
            .get("sessionId")
            .filter(|value| !value.is_null() && value.as_str() != Some(""))
        {
            let Some(safe) = requested.as_str().and_then(safe_session_id_owned) else {
                return Ok(HttpResponse::json(
                    400,
                    json!({"ok": false, "error": "Invalid sessionId"}),
                ));
            };
            if safe != ACP_ACTIVE_SESSION_ID {
                if !stored_session_exists(&self.options.store_dir, &safe) {
                    return Ok(HttpResponse::json(
                        404,
                        json!({"ok": false, "error": "No such session"}),
                    ));
                }
                session_id = Some(safe.clone());
                *self.active_session_id.lock().unwrap() = Some(safe);
            }
        }
        let id = explicit_id.clone().unwrap_or_else(|| random_hex(8));
        let key = format!("api:{id}");
        let admission = self.journal.admit_prompt(
            &key,
            session_id.as_deref().unwrap_or(ACP_ACTIVE_SESSION_ID),
            &id,
            text,
        );
        if admission.duplicate {
            if admission.conflict || admission.status == "failed" {
                return Ok(HttpResponse::json(
                    409,
                    json!({"ok": false, "error": admission.error.unwrap_or_else(|| "This message could not be delivered.".into())}),
                ));
            }
            let stored = admission
                .result
                .as_ref()
                .and_then(|result| result.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            return Ok(HttpResponse::json(
                202,
                json!({"ok": true, "id": stored.unwrap_or_else(|| id.clone()), "duplicate": true}),
            ));
        }
        let sent = self.send_to_window(
            &json!({"id": id, "chatId": null, "text": text, "sessionId": session_id}),
        );
        if !sent {
            self.journal.finish_prompt(
                &key,
                "failed",
                None,
                Some("The VibeCode3 window is not open.".to_string()),
            );
            return Ok(HttpResponse::json(
                503,
                json!({"ok": false, "error": "The VibeCode3 window is not open."}),
            ));
        }
        self.journal
            .finish_prompt(&key, "completed", Some(json!({"id": id.clone()})), None);
        Ok(HttpResponse::json(202, json!({"ok": true, "id": id})))
    }

    // -- ACP JSON-RPC ---------------------------------------------------------

    async fn handle_acp(self: &Arc<Self>, request: &HttpRequest) -> Result<HttpResponse, String> {
        let rpc: Value = match serde_json::from_slice::<Value>(&request.body) {
            Ok(value) if value.is_object() => value,
            _ => {
                return Ok(HttpResponse::json(
                    400,
                    json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Invalid JSON"}}),
                ))
            }
        };
        let rpc_id = rpc.get("id").cloned().unwrap_or(Value::Null);
        let method = rpc
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let notification = !rpc
            .as_object()
            .map(|object| object.contains_key("id"))
            .unwrap_or(true);
        if notification && method != "session/cancel" {
            // ACP notifications get no JSON-RPC response body.
            return Ok(HttpResponse::empty(202));
        }
        let params = rpc.get("params").cloned().unwrap_or(json!({}));
        let response = match method.as_str() {
            "initialize" => HttpResponse::json(
                200,
                json!({
                    "jsonrpc": "2.0", "id": rpc_id,
                    "result": {
                        "protocolVersion": 1,
                        "agentCapabilities": {
                            "loadSession": true,
                            "promptCapabilities": {"image": false, "audio": false, "embeddedContext": false},
                            "sessionCapabilities": {"list": true, "resume": true, "close": true, "fork": true, "replay": true}
                        },
                        "authMethods": []
                    }
                }),
            ),
            "session/new" => self.handle_session_new(rpc_id).await,
            "session/load" | "session/resume" | "session/replay" | "session/fork" => {
                self.handle_session_loadish(&method, rpc_id, &params).await
            }
            "session/list" => HttpResponse::json(
                200,
                json!({
                    "jsonrpc": "2.0", "id": rpc_id,
                    "result": {"sessions": read_stored_sessions(&self.options.store_dir).into_iter().map(|entry| {
                        let mut value = json!({"sessionId": entry.session_id, "title": entry.title, "projectRoot": entry.project_root});
                        if let Some(updated_at) = entry.updated_at {
                            value["updatedAt"] = json!(updated_at);
                        }
                        if let Some(turns) = entry.turns {
                            value["turns"] = json!(turns);
                        }
                        value
                    }).collect::<Vec<Value>>()}
                }),
            ),
            "session/prompt" => self.handle_session_prompt(request, rpc_id, &params).await?,
            "session/cancel" => self.handle_session_cancel(notification, rpc_id, &params),
            "session/close" => self.handle_session_close(rpc_id, &params).await,
            "session/approval" => self.handle_session_approval(rpc_id, &params).await,
            other => HttpResponse::json(
                200,
                json!({"jsonrpc": "2.0", "id": rpc_id, "error": {"code": -32601, "message": format!("Unknown ACP method: {}", if other.is_empty() { "(missing)" } else { other })}}),
            ),
        };
        Ok(response)
    }

    async fn handle_session_new(self: &Arc<Self>, rpc_id: Value) -> HttpResponse {
        let created = self
            .request_renderer("workspace:remote:new", json!({}), SESSION_NEW_TIMEOUT_MS)
            .await;
        if created.ok {
            let Some(session_id) = created.session_id.clone() else {
                return rpc_fail(
                    &rpc_id,
                    -32000,
                    "VibeCode3 did not return a valid session id.",
                );
            };
            *self.active_session_id.lock().unwrap() = Some(session_id.clone());
            let stored = stored_session(&self.options.store_dir, Some(&session_id));
            let mut result = json!({"sessionId": session_id});
            let title = created
                .title
                .or(stored.as_ref().map(|entry| entry.title.clone()));
            if let Some(title) = title.filter(|title| !title.is_empty()) {
                result["title"] = json!(title);
            }
            let project_root = created
                .project_root
                .or(stored.as_ref().map(|entry| entry.project_root.clone()));
            if let Some(project_root) = project_root.filter(|root| !root.is_empty()) {
                result["projectRoot"] = json!(project_root);
            }
            return rpc_ok(&rpc_id, result);
        }
        match created.reason {
            Some("window-closed") | Some("send-failed") => rpc_fail(
                &rpc_id,
                -32000,
                &created
                    .error
                    .unwrap_or_else(|| "The VibeCode3 window is not open.".into()),
            ),
            Some("timeout") => {
                // Audit F11: a timeout is not proof the renderer cannot
                // create chats — it may still be creating one. Answering
                // with the active-chat alias reported success for a chat
                // that was never created (and orphaned the real one). Fail
                // honestly instead.
                rpc_fail(
                    &rpc_id,
                    -32000,
                    &created
                        .error
                        .unwrap_or_else(|| "The VibeCode3 window did not answer.".into()),
                )
            }
            _ => rpc_fail(
                &rpc_id,
                -32000,
                &created
                    .error
                    .unwrap_or_else(|| "Could not create a chat.".into()),
            ),
        }
    }

    async fn handle_session_loadish(
        self: &Arc<Self>,
        method: &str,
        rpc_id: Value,
        params: &Value,
    ) -> HttpResponse {
        let Some(session_id) = params
            .get("sessionId")
            .and_then(Value::as_str)
            .and_then(safe_session_id_owned)
        else {
            return rpc_fail(
                &rpc_id,
                -32602,
                &format!("{method} needs a valid sessionId"),
            );
        };
        if !stored_session_exists(&self.options.store_dir, &session_id) {
            return rpc_fail(&rpc_id, -32004, &format!("No such session: {session_id}"));
        }
        let cursor = match params.get("cursor") {
            None | Some(Value::Null) => 0,
            Some(value) => match value.as_f64() {
                Some(number) if number.fract() == 0.0 && (0.0..=9_007_199_254_740_992.0).contains(&number) => {
                    number as u64
                }
                _ => return rpc_fail(&rpc_id, -32602, "cursor must be a nonnegative integer"),
            },
        };
        if method == "session/replay" {
            let mut result = json!({"sessionId": session_id});
            merge_object(&mut result, self.journal.replay(&session_id, cursor));
            return rpc_ok(&rpc_id, result);
        }
        if method == "session/fork" {
            // ACP forkFrom: an optional message id in the stored transcript.
            // With it, the fork happens AT that message boundary (AgentCore
            // ConversationStore fork semantics): the child conversation shares
            // every message before the boundary — the boundary message itself
            // is excluded — and then continues independently. Without it, the
            // renderer's whole-chat fork stands.
            let boundary = match params.get("forkFrom") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) => match safe_session_id_owned(raw) {
                    Some(id) => Some(id),
                    None => {
                        return rpc_fail(&rpc_id, -32602, "forkFrom must be a valid message id")
                    }
                },
                Some(_) => return rpc_fail(&rpc_id, -32602, "forkFrom must be a valid message id"),
            };
            // Validate the boundary BEFORE creating a child chat, so an
            // unresolvable fork never leaves an orphan session behind.
            let mut shared_messages = None;
            if let Some(boundary) = boundary.as_deref() {
                let store = vibe_workspace::store::WorkspaceStore::new(&self.options.store_dir);
                match store.resolve_fork_boundary(&session_id, boundary) {
                    Ok(shared) => shared_messages = Some(shared),
                    Err(error) => return rpc_fail(&rpc_id, -32004, &error),
                }
            }
            let mut payload = json!({"forkFrom": session_id});
            if let Some(boundary) = boundary.as_deref() {
                payload["forkAtMessage"] = json!(boundary);
            }
            let fork = self
                .request_renderer("workspace:remote:new", payload, 8000)
                .await;
            let child = fork.session_id.clone();
            if !fork.ok || child.is_none() || child.as_deref() == Some(session_id.as_str()) {
                return rpc_fail(
                    &rpc_id,
                    -32000,
                    &fork.error.unwrap_or_else(|| "Could not fork chat".into()),
                );
            }
            let child = child.unwrap();
            // Write the boundary fork over whatever the renderer's whole-chat
            // copy left behind: the reply above arrives after the renderer's
            // own fork finished, so this store write is the final say.
            if let Some(boundary) = boundary.as_deref() {
                let store = vibe_workspace::store::WorkspaceStore::new(&self.options.store_dir);
                if let Err(error) = store.fork_conversation(&session_id, &child, boundary) {
                    return rpc_fail(&rpc_id, -32000, &error);
                }
            }
            *self.active_session_id.lock().unwrap() = Some(child.clone());
            let mut result =
                json!({"sessionId": child, "parentSessionId": session_id, "cursor": 0});
            if let Some(shared) = shared_messages {
                result["forkedMessages"] = json!(shared);
            }
            return rpc_ok(&rpc_id, result);
        }
        // session/load | session/resume
        let selected = self
            .request_renderer(
                "workspace:remote:select",
                json!({"sessionId": session_id}),
                8000,
            )
            .await;
        if !selected.ok {
            return match selected.error.as_deref() {
                Some("No such chat.") | Some("No such session.") => {
                    rpc_fail(&rpc_id, -32004, selected.error.as_deref().unwrap_or(""))
                }
                _ => rpc_fail(
                    &rpc_id,
                    -32000,
                    &selected
                        .error
                        .unwrap_or_else(|| "Could not select that session.".into()),
                ),
            };
        }
        let resolved = selected
            .session_id
            .clone()
            .unwrap_or_else(|| session_id.clone());
        *self.active_session_id.lock().unwrap() = Some(resolved.clone());
        let stored = stored_session(&self.options.store_dir, Some(&resolved));
        let mut result = json!({"sessionId": resolved});
        if method == "session/resume" {
            merge_object(&mut result, self.journal.replay(&resolved, cursor));
        }
        result["title"] = json!(selected
            .title
            .or(stored.as_ref().map(|entry| entry.title.clone()))
            .unwrap_or_default());
        result["projectRoot"] = json!(selected
            .project_root
            .or(stored.as_ref().map(|entry| entry.project_root.clone()))
            .unwrap_or_default());
        rpc_ok(&rpc_id, result)
    }

    async fn handle_session_prompt(
        self: &Arc<Self>,
        request: &HttpRequest,
        rpc_id: Value,
        params: &Value,
    ) -> Result<HttpResponse, String> {
        let blocks = params
            .get("prompt")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let parts: Vec<&str> = blocks
            .iter()
            .filter_map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                } else {
                    None
                }
            })
            .collect();
        let text = parts.join("\n").trim().to_string();
        if text.is_empty() {
            return Ok(rpc_fail(
                &rpc_id,
                -32602,
                "session/prompt needs at least one text block",
            ));
        }
        let mut target_session_id: Option<String> = None;
        if let Some(requested) = params
            .get("sessionId")
            .filter(|value| !value.is_null() && value.as_str() != Some(""))
        {
            let Some(safe) = requested.as_str().and_then(safe_session_id_owned) else {
                return Ok(rpc_fail(
                    &rpc_id,
                    -32602,
                    "session/prompt sessionId must be a plain session id",
                ));
            };
            if safe != ACP_ACTIVE_SESSION_ID {
                if !stored_session_exists(&self.options.store_dir, &safe) {
                    return Ok(rpc_fail(
                        &rpc_id,
                        -32004,
                        &format!("No such session: {safe}"),
                    ));
                }
                target_session_id = Some(safe);
            }
        }
        let explicit_raw = params
            .get("messageId")
            .and_then(Value::as_str)
            .map(str::trim)
            .map(str::to_string)
            .or_else(|| {
                params
                    .pointer("/_meta/messageId")
                    .and_then(Value::as_str)
                    .map(|value| value.trim().to_string())
            })
            .unwrap_or_default();
        if explicit_raw.len() > 120 {
            return Ok(rpc_fail(&rpc_id, -32602, "messageId is too long"));
        }
        let explicit_id = (!explicit_raw.is_empty()).then(|| explicit_raw.clone());
        let wants_stream = request
            .header("accept")
            .map(|accept| accept.contains("text/event-stream"))
            .unwrap_or(false);
        let session_id = target_session_id
            .clone()
            .unwrap_or_else(|| ACP_ACTIVE_SESSION_ID.to_string());
        let message_id = explicit_id.clone().unwrap_or_else(|| random_hex(8));
        let digest = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(text.as_bytes());
            let hashed = hex::encode(hasher.finalize());
            hashed[..24].to_string()
        };
        let admission_key = match &explicit_id {
            Some(explicit) => format!("acp:id:{explicit}"),
            None => format!("acp:rpc:{}:{session_id}:{digest}", rpc_id_key(&rpc_id)),
        };
        let admission = self
            .journal
            .admit_prompt(&admission_key, &session_id, &message_id, &text);
        if admission.duplicate {
            if admission.conflict || admission.status == "failed" {
                return Ok(rpc_fail(
                    &rpc_id,
                    -32000,
                    &admission.error.unwrap_or_else(|| {
                        "This prompt was already admitted and did not complete.".into()
                    }),
                ));
            }
            let answer = if admission.status == "completed" {
                admission.result.clone()
            } else {
                // Join the in-flight copy instead of starting a duplicate.
                let waiter = {
                    let waiters = self.prompt_waiters.lock().unwrap();
                    waiters.get(&admission_key).map(|sender| sender.subscribe())
                };
                let Some(mut waiter) = waiter else {
                    return Ok(rpc_fail(
                        &rpc_id,
                        -32000,
                        "This prompt is already running in another process; not starting a duplicate.",
                    ));
                };
                match waiter.recv().await {
                    Ok(outcome) => Some(
                        json!({"stopReason": outcome.stop_reason, "_meta": {"text": outcome.text}, "cursor": outcome.cursor}),
                    ),
                    Err(_) => None,
                }
            };
            let stop_reason = answer
                .as_ref()
                .and_then(|value| value.get("stopReason"))
                .and_then(Value::as_str)
                .unwrap_or("end_turn")
                .to_string();
            let answer_text = answer
                .as_ref()
                .and_then(|value| value.pointer("/_meta/text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let cursor = answer
                .as_ref()
                .and_then(|value| value.get("cursor"))
                .and_then(Value::as_u64)
                .unwrap_or_else(|| {
                    self.journal
                        .replay(&session_id, 0)
                        .get("cursor")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                });
            let result = json!({"stopReason": stop_reason, "_meta": {"text": answer_text}});
            if wants_stream {
                return Ok(HttpResponse::stream(SsePlan {
                    frames: None,
                    answer: Some(Box::pin(async move {
                        Some(Answer {
                            stop_reason,
                            text: answer_text,
                            cursor,
                        })
                    })),
                    rpc_id,
                }));
            }
            return Ok(rpc_ok(&rpc_id, result));
        }

        // Fresh prompt: register the pending entry and waiter before sending.
        let (frames_tx, frames_rx) = if wants_stream {
            let (tx, rx) = mpsc::channel(64);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let (outcome_tx, outcome_rx) = oneshot::channel();
        let entry = Arc::new(PendingEntry {
            chat_id: None,
            acp_session_id: Some(session_id.clone()),
            bound_session_id: Mutex::new(None),
            targeted: target_session_id.is_some(),
            cancelling: Mutex::new(false),
            reply_route: None,
            stream: frames_tx.clone(),
            stream_dead: AtomicBool::new(false),
            resolver: Mutex::new(Some(outcome_tx)),
            admission_key: Some(admission_key.clone()),
        });
        self.pending
            .lock()
            .unwrap()
            .insert(message_id.clone(), Arc::clone(&entry));
        let (waiter_tx, _) = broadcast::channel(16);
        self.prompt_waiters
            .lock()
            .unwrap()
            .insert(admission_key.clone(), waiter_tx);
        if !self.send_to_window(&json!({
            "id": message_id,
            "chatId": null,
            "text": text,
            "sessionId": target_session_id,
            "stream": true
        })) {
            self.pending.lock().unwrap().remove(&message_id);
            entry.resolver.lock().unwrap().take();
            self.journal.finish_prompt(
                &admission_key,
                "failed",
                None,
                Some("The VibeCode3 window is not open.".to_string()),
            );
            self.prompt_waiters.lock().unwrap().remove(&admission_key);
            if wants_stream {
                return Ok(HttpResponse::stream(SsePlan {
                    frames: None,
                    answer: Some(Box::pin(async move { None })),
                    rpc_id,
                }));
            }
            return Ok(rpc_fail(
                &rpc_id,
                -32000,
                "The VibeCode3 window is not open.",
            ));
        }
        if let Some(target) = &target_session_id {
            *self.active_session_id.lock().unwrap() = Some(target.clone());
        }
        // 5-minute guard: an unanswered prompt resolves as a refusal.
        {
            let hub = Arc::clone(self);
            let message_id = message_id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(PROMPT_TIMEOUT_MS)).await;
                let entry = hub.pending.lock().unwrap().get(&message_id).cloned();
                if let Some(entry) = entry {
                    hub.pending.lock().unwrap().remove(&message_id);
                    hub.settle_entry(
                        &entry,
                        "Timed out waiting for the active chat to finish.",
                        "refusal",
                    );
                }
            });
        }
        if wants_stream {
            if let Some(frames_tx) = frames_tx {
                tokio::spawn(async move {
                    let outcome = outcome_rx.await.ok();
                    let _ = frames_tx.send(PromptMsg::Outcome(outcome)).await;
                });
            }
            return Ok(HttpResponse::stream(SsePlan {
                frames: frames_rx,
                answer: None,
                rpc_id,
            }));
        }
        let outcome = outcome_rx
            .await
            .map_err(|_| "The prompt failed before replying.".to_string())?;
        if outcome.error.is_some() {
            return Ok(HttpResponse::failed(500, "Internal error"));
        }
        Ok(rpc_ok(
            &rpc_id,
            json!({"stopReason": outcome.stop_reason, "_meta": {"text": outcome.text}}),
        ))
    }

    fn handle_session_cancel(
        &self,
        notification: bool,
        rpc_id: Value,
        params: &Value,
    ) -> HttpResponse {
        let wanted = match params.get("sessionId") {
            None | Some(Value::Null) => None,
            Some(value) if value.as_str() == Some("") => None,
            Some(value) => match value.as_str().and_then(safe_session_id_owned) {
                Some(safe) => Some(safe),
                None => {
                    return rpc_fail(
                        &rpc_id,
                        -32602,
                        "session/cancel sessionId must be a plain session id",
                    )
                }
            },
        };
        let mut cancelled = 0;
        let entries: Vec<(String, Arc<PendingEntry>)> = self
            .pending
            .lock()
            .unwrap()
            .iter()
            .map(|(id, entry)| (id.clone(), Arc::clone(entry)))
            .collect();
        for (id, entry) in entries {
            let Some(acp) = entry.acp_session_id.as_deref() else {
                continue;
            };
            if let Some(wanted) = &wanted {
                if acp != wanted
                    && entry.bound_session_id.lock().unwrap().as_deref() != Some(wanted.as_str())
                {
                    continue;
                }
            }
            let mut cancelling = entry.cancelling.lock().unwrap();
            if !*cancelling
                && self
                    .sink
                    .send("workspace:remote:cancel", &json!({"id": id}))
            {
                *cancelling = true;
                drop(cancelling);
                self.dispatch_event(&entry, json!({"sessionUpdate": "cancel_requested"}));
                cancelled += 1;
            }
        }
        if notification {
            return HttpResponse::empty(202);
        }
        rpc_ok(&rpc_id, json!({"cancelled": cancelled > 0}))
    }

    async fn handle_session_close(self: &Arc<Self>, rpc_id: Value, params: &Value) -> HttpResponse {
        let target_session = match params.get("sessionId") {
            None | Some(Value::Null) => None,
            Some(value) if value.as_str() == Some("") => None,
            Some(value) => match value.as_str().and_then(safe_session_id_owned) {
                Some(safe) => {
                    if safe != ACP_ACTIVE_SESSION_ID
                        && !stored_session_exists(&self.options.store_dir, &safe)
                    {
                        return rpc_fail(&rpc_id, -32004, &format!("No such session: {safe}"));
                    }
                    Some(safe)
                }
                None => {
                    return rpc_fail(
                        &rpc_id,
                        -32602,
                        "session/close sessionId must be a plain session id",
                    )
                }
            },
        };
        let closed = self
            .request_renderer(
                "workspace:remote:close",
                json!({"sessionId": target_session}),
                8000,
            )
            .await;
        if !closed.ok {
            return rpc_fail(
                &rpc_id,
                -32000,
                &closed
                    .error
                    .unwrap_or_else(|| "Could not close that session.".into()),
            );
        }
        let mut closed_requests = 0;
        let entries: Vec<(String, Arc<PendingEntry>)> = self
            .pending
            .lock()
            .unwrap()
            .iter()
            .map(|(id, entry)| (id.clone(), Arc::clone(entry)))
            .collect();
        for (id, entry) in entries {
            let Some(acp) = entry.acp_session_id.as_deref() else {
                continue;
            };
            if let Some(target) = &target_session {
                if acp != target
                    && entry.bound_session_id.lock().unwrap().as_deref() != Some(target.as_str())
                {
                    continue;
                }
            }
            self.pending.lock().unwrap().remove(&id);
            self.settle_entry(&entry, "Session closed.", "cancelled");
            closed_requests += 1;
        }
        if let Some(target) = &target_session {
            if *self.active_session_id.lock().unwrap() == Some(target.clone())
                || target == ACP_ACTIVE_SESSION_ID
            {
                *self.active_session_id.lock().unwrap() = None;
            }
        }
        rpc_ok(
            &rpc_id,
            json!({
                "closed": true,
                "sessionId": target_session,
                "closedRequests": closed_requests,
                "stopped": closed.closed.unwrap_or(0),
            }),
        )
    }

    async fn handle_session_approval(
        self: &Arc<Self>,
        rpc_id: Value,
        params: &Value,
    ) -> HttpResponse {
        let request_id = params
            .get("requestId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let allowed = ["once", "always", "never", "deny", "acceptAll", "rejectAll"];
        let decision = params
            .get("decision")
            .and_then(Value::as_str)
            .filter(|decision| allowed.contains(decision))
            .unwrap_or("");
        if request_id.is_empty() || decision.is_empty() {
            return rpc_fail(
                &rpc_id,
                -32602,
                "session/approval needs requestId and decision (once|always|never|deny|acceptAll|rejectAll)",
            );
        }
        let result = self
            .request_renderer(
                "workspace:remote:decision",
                json!({"approvalRequestId": request_id, "decision": decision}),
                8000,
            )
            .await;
        if !result.ok {
            return rpc_fail(
                &rpc_id,
                -32000,
                &result
                    .error
                    .unwrap_or_else(|| "The decision was not accepted.".into()),
            );
        }
        rpc_ok(&rpc_id, json!({"delivered": true, "settled": true}))
    }
}

fn rpc_ok(rpc_id: &Value, result: Value) -> HttpResponse {
    HttpResponse::json(
        200,
        json!({"jsonrpc": "2.0", "id": rpc_id, "result": result}),
    )
}

fn rpc_fail(rpc_id: &Value, code: i64, message: &str) -> HttpResponse {
    HttpResponse::json(
        200,
        json!({"jsonrpc": "2.0", "id": rpc_id, "error": {"code": code, "message": message}}),
    )
}

fn merge_object(target: &mut Value, source: Value) {
    if let (Some(target), Some(source)) = (target.as_object_mut(), source.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal loopback HTTP/1.1 server (one request per connection, like the
// TS's node:http surface: health/status/message/acp only)
// ---------------------------------------------------------------------------

struct HttpRequest {
    method: String,
    /// Path without the query string.
    path: String,
    /// Full request target (path + query); the loopback test mocks assert on it.
    #[allow(dead_code)]
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }
}

struct SsePlan {
    frames: Option<mpsc::Receiver<PromptMsg>>,
    answer: Option<std::pin::Pin<Box<dyn std::future::Future<Output = Option<Answer>> + Send>>>,
    rpc_id: Value,
}

enum HttpResponse {
    Json { status: u16, body: Value },
    Empty { status: u16 },
    Stream { plan: SsePlan },
}

impl HttpResponse {
    fn json(status: u16, body: Value) -> Self {
        Self::Json { status, body }
    }

    fn empty(status: u16) -> Self {
        Self::Empty { status }
    }

    fn stream(plan: SsePlan) -> Self {
        Self::Stream { plan }
    }

    fn failed(status: u16, message: &str) -> Self {
        Self::json(status, json!({"ok": false, "error": message}))
    }
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

/// Parse one HTTP/1.1 request off the socket. Shared by the app server and
/// the test loopback mocks.
async fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    read_http_request_bounded(stream, LOOPBACK_REQUEST_TIMEOUT).await
}

/// Audit F9: parse one request under a total deadline. Every read is
/// bounded by the time remaining, so a client that drips bytes or stalls
/// after a partial header cannot pin a task + socket indefinitely —
/// auth is checked only after a complete request, so this bound is what
/// keeps unauthenticated connections from holding the server.
async fn read_http_request_bounded(
    stream: &mut TcpStream,
    timeout: Duration,
) -> Option<HttpRequest> {
    let deadline = tokio::time::Instant::now() + timeout;
    async fn read_chunk(
        stream: &mut TcpStream,
        chunk: &mut [u8; 4096],
        deadline: tokio::time::Instant,
    ) -> Option<usize> {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, stream.read(chunk)).await {
            Ok(Ok(read)) if read > 0 => Some(read),
            _ => None,
        }
    }
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let read = read_chunk(stream, &mut chunk, deadline).await?;
        buf.extend_from_slice(&chunk[..read]);
        if let Some(position) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            header_end = position;
            break;
        }
        if buf.len() > 16_384 {
            return None;
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split(' ');
    let method = parts.next()?.to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let path = target.split('?').next().unwrap_or("/").to_string();
    let mut headers = Vec::new();
    for line in lines {
        let Some(colon) = line.find(':') else {
            continue;
        };
        headers.push((
            line[..colon].trim().to_ascii_lowercase(),
            line[colon + 1..].trim().to_string(),
        ));
    }
    let content_length: usize = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return None;
    }
    let mut body: Vec<u8> = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        // A short read (EOF, error or deadline) is not a request.
        let read = read_chunk(stream, &mut chunk, deadline).await?;
        body.extend_from_slice(&chunk[..read]);
        if body.len() > MAX_BODY_BYTES {
            return None;
        }
    }
    body.truncate(content_length);
    Some(HttpRequest {
        method,
        path,
        target,
        headers,
        body,
    })
}

/// Audit F9: response writes are bounded too — a client that stops
/// reading must not pin the connection task on a blocked `write_all`.
async fn write_all_bounded(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    tokio::time::timeout(LOOPBACK_WRITE_TIMEOUT, stream.write_all(bytes))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "loopback write timed out"))?
}

async fn handle_connection(hub: Arc<RemoteHub>, mut stream: TcpStream) {
    let Some(request) = read_http_request(&mut stream).await else {
        return;
    };
    let response = hub.handle_http(request).await;
    match response {
        HttpResponse::Json { status, body } => {
            let body = body.to_string();
            let head = format!(
                "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                status,
                status_reason(status),
                body.len()
            );
            let _ = write_all_bounded(&mut stream, head.as_bytes()).await;
            let _ = write_all_bounded(&mut stream, body.as_bytes()).await;
        }
        HttpResponse::Empty { status } => {
            let head = format!(
                "HTTP/1.1 {} {}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                status,
                status_reason(status)
            );
            let _ = write_all_bounded(&mut stream, head.as_bytes()).await;
        }
        HttpResponse::Stream { plan } => {
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n";
            let _ = write_all_bounded(&mut stream, head.as_bytes()).await;
            let mut dead = false;
            let answer = if let Some(frames) = plan.frames {
                let mut frames = frames;
                loop {
                    match frames.recv().await {
                        Some(PromptMsg::Frame(frame)) => {
                            if !dead && write_all_bounded(&mut stream, frame.as_bytes()).await.is_err() {
                                dead = true;
                            }
                        }
                        Some(PromptMsg::Outcome(outcome)) => {
                            break outcome.map(|outcome| Answer {
                                stop_reason: outcome.stop_reason,
                                text: outcome.text,
                                cursor: outcome.cursor,
                            })
                        }
                        None => break None,
                    }
                }
            } else if let Some(answer) = plan.answer {
                answer.await
            } else {
                None
            };
            if let Some(answer) = answer {
                if !dead {
                    let frame = format!(
                        "id: {}\nevent: result\ndata: {}\n\n",
                        answer.cursor,
                        json!({"jsonrpc": "2.0", "id": plan.rpc_id, "result": {"stopReason": answer.stop_reason, "_meta": {"text": answer.text}}})
                    );
                    let _ = write_all_bounded(&mut stream, frame.as_bytes()).await;
                }
            }
            let _ = stream.shutdown().await;
        }
    }
}

// ---------------------------------------------------------------------------
// IPC surface (routed from workspace.rs)
// ---------------------------------------------------------------------------

pub fn ipc_status(hub: &RemoteHub) -> Value {
    hub.status_value()
}

pub fn ipc_configure(hub: &Arc<RemoteHub>, args: &[Value]) -> Value {
    hub.configure(args.first())
}

pub async fn ipc_reply(hub: &Arc<RemoteHub>, args: &[Value]) -> Value {
    json!(hub.handle_reply_value(args).await)
}

pub fn ipc_event(hub: &RemoteHub, args: &[Value]) -> Value {
    json!(hub.handle_event_value(args))
}

pub fn ipc_control_reply(hub: &RemoteHub, args: &[Value]) -> Value {
    json!(hub.handle_control_reply_value(args))
}

// ---------------------------------------------------------------------------
// Tests: loopback HTTP mocks only — never a real Telegram/Discord/Slack hit.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        authorization: Option<String>,
        content_type: Option<String>,
        body: String,
    }

    impl RecordedRequest {
        fn query(&self) -> String {
            self.path
                .split_once('?')
                .map(|(_, query)| query.to_string())
                .unwrap_or_default()
        }

        fn json_body(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or(Value::Null)
        }

        fn form_pairs(&self) -> Vec<(String, String)> {
            self.body
                .split('&')
                .filter(|part| !part.is_empty())
                .map(|part| {
                    let (key, value) = part.split_once('=').unwrap_or((part, ""));
                    (key.to_string(), value.replace('+', " "))
                })
                .collect()
        }
    }

    struct MockUpstream {
        port: u16,
        hits: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl MockUpstream {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&RecordedRequest) -> (u16, String) + Send + Sync + 'static,
        {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let hits = Arc::new(Mutex::new(Vec::new()));
            let handler = Arc::new(handler);
            let shared_hits = Arc::clone(&hits);
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let hits = Arc::clone(&shared_hits);
                    let handler = Arc::clone(&handler);
                    tokio::spawn(async move {
                        let Some(request) = read_http_request(&mut stream).await else {
                            return;
                        };
                        let recorded = RecordedRequest {
                            method: request.method.clone(),
                            path: request.target.clone(),
                            authorization: request.header("authorization").map(str::to_string),
                            content_type: request.header("content-type").map(str::to_string),
                            body: String::from_utf8_lossy(&request.body).to_string(),
                        };
                        let (status, body) = handler(&recorded);
                        hits.lock().unwrap().push(recorded);
                        let response = format!(
                            "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                            status,
                            status_reason(status),
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            });
            Self { port, hits, handle }
        }

        fn stop(self) {
            self.handle.abort();
        }
    }

    struct TestSink {
        open: AtomicBool,
        sent: Mutex<Vec<(String, Value)>>,
        hub: Mutex<Option<Arc<RemoteHub>>>,
        responder: Mutex<Option<Arc<dyn Fn(&Arc<RemoteHub>, &str, &Value) + Send + Sync>>>,
    }

    impl Default for TestSink {
        fn default() -> Self {
            Self {
                open: AtomicBool::new(true),
                sent: Mutex::new(Vec::new()),
                hub: Mutex::new(None),
                responder: Mutex::new(None),
            }
        }
    }

    impl TestSink {
        fn install(&self, hub: Arc<RemoteHub>) {
            *self.hub.lock().unwrap() = Some(hub);
        }

        fn set_open(&self, open: bool) {
            self.open.store(open, Ordering::Relaxed);
        }

        fn auto_reply(
            &self,
            responder: impl Fn(&Arc<RemoteHub>, &str, &Value) + Send + Sync + 'static,
        ) {
            *self.responder.lock().unwrap() = Some(Arc::new(responder));
        }

        fn release(&self) {
            *self.hub.lock().unwrap() = None;
            *self.responder.lock().unwrap() = None;
        }

        fn recorded(&self) -> Vec<(String, Value)> {
            self.sent.lock().unwrap().clone()
        }

        fn messages(&self) -> Vec<Value> {
            self.recorded()
                .into_iter()
                .filter(|(channel, _)| channel == "workspace:remote:message")
                .map(|(_, payload)| payload)
                .collect()
        }

        fn channels_named(&self, channel: &str) -> Vec<Value> {
            self.recorded()
                .into_iter()
                .filter(|(name, _)| name == channel)
                .map(|(_, payload)| payload)
                .collect()
        }
    }

    impl RendererSink for TestSink {
        fn window_open(&self) -> bool {
            self.open.load(Ordering::Relaxed)
        }

        fn send(&self, channel: &str, payload: &Value) -> bool {
            self.sent
                .lock()
                .unwrap()
                .push((channel.to_string(), payload.clone()));
            let hub = self.hub.lock().unwrap().clone();
            let responder = self.responder.lock().unwrap().clone();
            if let Some(hub) = hub {
                if let Some(responder) = &responder {
                    responder(&hub, channel, payload);
                }
            }
            self.open.load(Ordering::Relaxed)
        }
    }

    fn temp_dir() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vibe3-remote-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    fn write_store_file(dir: &Path, name: &str, value: Value) {
        std::fs::write(dir.join(name), serde_json::to_string(&value).unwrap()).unwrap();
    }

    fn test_hub(
        dir: &Path,
        sink: &Arc<TestSink>,
        endpoints: GatewayEndpoints,
        poll: Option<u64>,
    ) -> Arc<RemoteHub> {
        let hub = RemoteHub::new(
            RemoteOptions {
                store_dir: dir.to_path_buf(),
                poll_interval_ms: poll,
                endpoints,
            },
            reqwest::Client::new(),
            Arc::clone(sink) as Arc<dyn RendererSink>,
        );
        sink.install(Arc::clone(&hub));
        hub
    }

    async fn wait_until<F: Fn() -> bool>(timeout_ms: u64, condition: F) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if condition() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return condition();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    async fn configure_and_wait_running(hub: &Arc<RemoteHub>, port: u16, token: &str) -> Value {
        let status = hub.configure(Some(
            &json!({"enabled": true, "port": port, "token": token}),
        ));
        assert!(
            wait_until(4000, || hub.status_value()["running"] == json!(true)).await,
            "server never reported running"
        );
        status
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().build().unwrap()
    }

    fn file_mode(path: &Path) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }
        #[cfg(not(unix))]
        {
            0
        }
    }

    // -- 1. status redaction + fail-closed defaults --------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_redacts_tokens_and_fails_closed_by_default() {
        let dir = temp_dir();
        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);

        let status = hub.status_value();
        assert_eq!(status["enabled"], json!(false));
        assert_eq!(status["running"], json!(false));
        assert_eq!(status["url"], json!(null));
        assert_eq!(status["lastError"], json!(null));
        assert_eq!(status["hasTelegramToken"], json!(false));
        assert_eq!(status["hasDiscordToken"], json!(false));
        assert_eq!(status["hasSlackToken"], json!(false));
        assert_eq!(status["telegramChatId"], json!(null));
        assert_eq!(status["discordChannelId"], json!(null));
        assert_eq!(status["slackChannelId"], json!(null));
        let preview = status["tokenPreview"].as_str().expect("token preview");
        assert!(preview.contains('…'), "preview must be redacted: {preview}");
        assert!(
            preview.chars().count() >= 11,
            "preview keeps 6+4 chars: {preview}"
        );

        // The token lives only in remote.json (0600), never in the status.
        let config_path = dir.join("remote.json");
        let stored = std::fs::read_to_string(&config_path).unwrap();
        let stored_token = serde_json::from_str::<Value>(&stored).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(stored_token.len() >= 16);
        assert!(!status.to_string().contains(&stored_token));
        assert_eq!(file_mode(&config_path), 0o600);

        // Unknown ids answer false; nothing is routing anywhere yet.
        assert!(!hub.handle_reply_value(&[json!("nope"), json!("x")]).await);
        assert!(!hub.handle_event_value(&[json!("nope"), json!({"sessionUpdate": "x"})]));
        assert!(!hub.handle_control_reply_value(&[json!("nope"), json!({"ok": true})]));

        // Re-opening the same store stays disabled (fail-closed across runs).
        let sink2 = Arc::new(TestSink::default());
        let hub2 = test_hub(&dir, &sink2, GatewayEndpoints::default(), None);
        let reloaded = hub2.status_value();
        assert_eq!(reloaded["enabled"], json!(false));
        assert_eq!(reloaded["running"], json!(false));
        assert_eq!(reloaded["tokenPreview"], json!(preview), "token persisted");

        hub.shutdown();
        hub2.shutdown();
        sink.release();
        sink2.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 2. configure validation --------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn configure_validates_and_toggles_the_server() {
        let dir = temp_dir();
        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);
        let port = free_port();

        let status = hub.configure(Some(&json!({
            "enabled": true, "port": port, "token": "test-token-0123456789abcdef",
            "telegramBotToken": "  tg-secret-token  ", "telegramChatId": "42",
            "discordBotToken": "d-secret", "discordChannelId": "C1",
            "slackBotToken": "xoxb-secret", "slackChannelId": "S1"
        })));
        assert_eq!(status["enabled"], json!(true));
        assert_eq!(status["running"], json!(true));
        assert_eq!(status["url"], json!(format!("http://127.0.0.1:{port}")));
        assert_eq!(status["tokenPreview"], json!("test-t…cdef"));
        assert_eq!(status["hasTelegramToken"], json!(true));
        assert_eq!(status["telegramChatId"], json!("42"));
        assert_eq!(status["hasDiscordToken"], json!(true));
        assert_eq!(status["discordChannelId"], json!("C1"));
        assert_eq!(status["hasSlackToken"], json!(true));
        assert_eq!(status["slackChannelId"], json!("S1"));

        // Invalid port / short token patches are ignored, not applied.
        let status = hub.configure(Some(&json!({"port": 0, "token": "short", "port": 70000})));
        assert_eq!(status["url"], json!(format!("http://127.0.0.1:{port}")));
        assert_eq!(status["tokenPreview"], json!("test-t…cdef"));

        // Clearing the telegram token keeps the chat id (TS semantics).
        let status = hub.configure(Some(&json!({"telegramBotToken": ""})));
        assert_eq!(status["hasTelegramToken"], json!(false));
        assert_eq!(status["telegramChatId"], json!("42"));

        // The trimmed token landed in remote.json (0600), never in status.
        let config_path = dir.join("remote.json");
        let stored = std::fs::read_to_string(&config_path).unwrap();
        assert!(stored.contains("test-token-0123456789abcdef"));
        assert!(!status.to_string().contains("test-token-0123456789abcdef"));
        assert_eq!(file_mode(&config_path), 0o600);

        // Disabling stops the loopback listener.
        let status = hub.configure(Some(&json!({"enabled": false})));
        assert_eq!(status["running"], json!(false));
        assert_eq!(status["url"], json!(null));
        let refused = client()
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await;
        assert!(refused.is_err(), "loopback server must stop when disabled");

        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 3. loopback API: health, bearer auth, message forwarding ------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_api_serves_health_enforces_auth_and_forwards_messages() {
        let dir = temp_dir();
        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);
        let port = free_port();
        let token = "loopback-token-0123456789";
        configure_and_wait_running(&hub, port, token).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = client();

        // Health is public and carries no secrets.
        let health = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(health.status().as_u16(), 200);
        let health_body = health.text().await.unwrap();
        assert!(health_body.contains("\"ok\":true"));
        assert!(health_body.contains("\"app\":\"VibeCode3\""));
        assert!(!health_body.contains(token));

        write_store_file(
            &dir,
            "sessions.json",
            json!({"version": 1, "sessions": [{"id": "s1"}, {"id": "s2"}]}),
        );
        write_store_file(
            &dir,
            "projects.json",
            json!({"version": 1, "projects": [{"id": "p1"}]}),
        );

        // Status requires the bearer token.
        let denied = client.get(format!("{base}/status")).send().await.unwrap();
        assert_eq!(denied.status().as_u16(), 401);
        assert_eq!(
            denied.json::<Value>().await.unwrap()["error"],
            json!("Unauthorized")
        );
        let status = client
            .get(format!("{base}/status"))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(status.status().as_u16(), 200);
        let status_body = status.json::<Value>().await.unwrap();
        assert_eq!(status_body["ok"], json!(true));
        assert_eq!(status_body["counts"]["sessions"], json!(2));
        assert_eq!(status_body["counts"]["projects"], json!(1));
        assert_eq!(status_body["channels"]["telegram"], json!(false));
        assert_eq!(status_body["channels"]["discord"], json!(false));
        assert_eq!(status_body["channels"]["slack"], json!(false));
        assert_eq!(status_body["pendingRequests"], json!(0));
        assert!(!status_body.to_string().contains(token));

        // /api/message enforces auth too.
        let denied = client
            .post(format!("{base}/api/message"))
            .header("content-type", "application/json")
            .body("{\"text\":\"hello\"}")
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status().as_u16(), 401);

        let bad_json = client
            .post(format!("{base}/api/message"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body("{not json")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_json.status().as_u16(), 400);
        assert_eq!(
            bad_json.json::<Value>().await.unwrap()["error"],
            json!("Invalid JSON")
        );

        let empty = client
            .post(format!("{base}/api/message"))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"text": "   "}))
            .send()
            .await
            .unwrap();
        assert_eq!(empty.status().as_u16(), 400);
        assert_eq!(
            empty.json::<Value>().await.unwrap()["error"],
            json!("text is required")
        );

        let bad_session = client
            .post(format!("{base}/api/message"))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"text": "hi", "sessionId": "../escape"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_session.status().as_u16(), 400);

        let missing_session = client
            .post(format!("{base}/api/message"))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"text": "hi", "sessionId": "s-missing"}))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_session.status().as_u16(), 404);
        assert_eq!(
            missing_session.json::<Value>().await.unwrap()["error"],
            json!("No such session")
        );

        // Authorized message forwards to the renderer with the exact shape.
        let accepted = client
            .post(format!("{base}/api/message"))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"text": "hello from API"}))
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status().as_u16(), 202);
        let accepted_body = accepted.json::<Value>().await.unwrap();
        let message_id = accepted_body["id"].as_str().unwrap().to_string();
        assert_eq!(accepted_body["ok"], json!(true));
        assert!(
            wait_until(2000, || !sink.messages().is_empty()).await,
            "message never reached the renderer"
        );
        let messages = sink.messages();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["id"], json!(message_id));
        assert_eq!(messages[0]["chatId"], json!(null));
        assert_eq!(messages[0]["text"], json!("hello from API"));
        assert_eq!(messages[0]["sessionId"], json!(null));
        assert!(
            messages[0].get("stream").is_none(),
            "api messages are not streaming"
        );

        // Targeted message forwards the exact stored session id.
        let targeted = client
            .post(format!("{base}/api/message"))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"text": "hi beta", "sessionId": "s2"}))
            .send()
            .await
            .unwrap();
        assert_eq!(targeted.status().as_u16(), 202);
        assert!(wait_until(2000, || sink.messages().len() == 2).await);
        assert_eq!(sink.messages()[1]["sessionId"], json!("s2"));

        // API messages are fire-and-forget: no pending entry, so a reply for
        // that id is a no-op false (TS parity).
        assert!(!hub.handle_reply_value(&[json!(message_id), json!("late")])
                .await);

        // Window closed → 503 with the honest error.
        sink.set_open(false);
        let unavailable = client
            .post(format!("{base}/api/message"))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"text": "no window"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unavailable.status().as_u16(), 503);
        assert_eq!(
            unavailable.json::<Value>().await.unwrap()["error"],
            json!("The VibeCode3 window is not open.")
        );

        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 4. /api/message idempotency ------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn api_message_idempotency_key_dedupes_retries() {
        let dir = temp_dir();
        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);
        let port = free_port();
        let token = "idem-token-0123456789";
        configure_and_wait_running(&hub, port, token).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = client();

        async fn post_message(
            client: reqwest::Client,
            base: String,
            token: String,
            key: &str,
        ) -> reqwest::Response {
            client
                .post(format!("{base}/api/message"))
                .header("authorization", format!("Bearer {token}"))
                .header("idempotency-key", key)
                .json(&json!({"text": "idempotent api message"}))
                .send()
                .await
                .unwrap()
        }

        let first =
            post_message(client.clone(), base.clone(), token.to_string(), "api-key-1").await;
        assert_eq!(first.status().as_u16(), 202);
        let second =
            post_message(client.clone(), base.clone(), token.to_string(), "api-key-1").await;
        assert_eq!(second.status().as_u16(), 202);
        let second_body = second.json::<Value>().await.unwrap();
        assert_eq!(second_body["ok"], json!(true));
        assert_eq!(second_body["duplicate"], json!(true));
        assert_eq!(
            second_body["id"],
            first.json::<Value>().await.unwrap()["id"]
        );
        assert!(wait_until(2000, || !sink.messages().is_empty()).await);
        let forwards = sink
            .messages()
            .into_iter()
            .filter(|message| message["text"] == json!("idempotent api message"))
            .count();
        assert_eq!(forwards, 1, "retries must not duplicate a forwarded turn");

        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 5. Telegram gateway ---------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn telegram_gateway_polls_filters_chats_and_relays_replies() {
        let dir = temp_dir();
        let gets = Arc::new(Mutex::new(0));
        let gets_state = Arc::clone(&gets);
        let telegram = MockUpstream::start(move |request| {
            if request.path.contains("/getUpdates") {
                let mut count = gets_state.lock().unwrap();
                *count += 1;
                let result = if *count == 1 {
                    json!([
                        {"update_id": 10, "message": {"chat": {"id": 42}, "text": "hello from telegram"}},
                        {"update_id": 11, "message": {"chat": {"id": 99}, "text": "blocked chat"}}
                    ])
                } else {
                    json!([])
                };
                (200, json!({"ok": true, "result": result}).to_string())
            } else {
                (200, json!({"ok": true}).to_string())
            }
        });

        let sink = Arc::new(TestSink::default());
        let endpoints = GatewayEndpoints {
            telegram_base: format!("http://127.0.0.1:{}", telegram.port),
            ..GatewayEndpoints::default()
        };
        let hub = test_hub(&dir, &sink, endpoints, Some(25));
        let port = free_port();
        hub.configure(Some(&json!({
            "enabled": true, "port": port, "token": "telegram-test-token-0123456789",
            "telegramBotToken": "123:abc", "telegramChatId": "42"
        })));

        assert!(
            wait_until(4000, || !sink.messages().is_empty()).await,
            "telegram poll never reached the renderer"
        );
        let messages = sink.messages();
        assert_eq!(messages.len(), 1, "only the allowed chat forwards");
        assert_eq!(messages[0]["chatId"], json!("42"));
        assert_eq!(messages[0]["text"], json!("hello from telegram"));
        assert_eq!(messages[0]["sessionId"], json!(null));
        let message_id = messages[0]["id"].as_str().unwrap().to_string();

        assert!(hub.handle_reply_value(&[json!(message_id), json!("assistant reply")])
                .await);
        assert!(
            wait_until(2000, || telegram
                .hits
                .lock()
                .unwrap()
                .iter()
                .any(
                    |hit| hit.method == "POST" && hit.path.contains("/sendMessage")
                ))
            .await,
            "reply never posted back to telegram"
        );
        let posted = {
            let hits = telegram.hits.lock().unwrap();
            hits.iter()
                .find(|hit| hit.method == "POST")
                .cloned()
                .unwrap()
        };
        assert!(
            posted.path.starts_with("/bot123:abc/sendMessage"),
            "token in path: {}",
            posted.path
        );
        assert_eq!(posted.json_body()["chat_id"], json!("42"));
        assert_eq!(posted.json_body()["text"], json!("assistant reply"));

        // The consumed entry cannot be replied to twice.
        assert!(!hub.handle_reply_value(&[json!(message_id), json!("again")])
                .await);

        // Offset advanced past the served updates on the next poll.
        assert!(
            wait_until(2000, || telegram
                .hits
                .lock()
                .unwrap()
                .iter()
                .any(|hit| hit.path.contains("offset=12")))
            .await,
            "offset never advanced"
        );

        telegram.stop();
        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 6. Discord + Slack gateways -------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discord_and_slack_gateways_filter_bots_and_route_replies() {
        let dir = temp_dir();
        let discord_gets = Arc::new(Mutex::new(0));
        let discord_gets_state = Arc::clone(&discord_gets);
        let discord = MockUpstream::start(move |request| {
            let mut count = discord_gets_state.lock().unwrap();
            if request.method == "POST" {
                return (200, json!({"id": "99"}).to_string());
            }
            *count += 1;
            let result = if *count == 1 {
                json!([
                    {"id": "10", "content": "discord hi", "author": {"bot": false}},
                    {"id": "11", "content": "from a bot", "author": {"bot": true}}
                ])
            } else {
                json!([])
            };
            (200, result.to_string())
        });
        let slack_gets = Arc::new(Mutex::new(0));
        let slack_gets_state = Arc::clone(&slack_gets);
        let slack = MockUpstream::start(move |request| {
            if request.path.contains("/chat.postMessage") {
                return (200, json!({"ok": true}).to_string());
            }
            let mut count = slack_gets_state.lock().unwrap();
            *count += 1;
            let result = if *count == 1 {
                json!({
                    "ok": true,
                    "messages": [
                        {"ts": "100.1", "text": "slack hi", "user": "U1"},
                        {"ts": "100.0", "text": "bot message", "bot_id": "B1"}
                    ]
                })
            } else {
                json!({"ok": true, "messages": []})
            };
            (200, result.to_string())
        });

        let sink = Arc::new(TestSink::default());
        let endpoints = GatewayEndpoints {
            discord_base: format!("http://127.0.0.1:{}", discord.port),
            slack_base: format!("http://127.0.0.1:{}", slack.port),
            ..GatewayEndpoints::default()
        };
        let hub = test_hub(&dir, &sink, endpoints, Some(25));
        let port = free_port();
        let status = hub.configure(Some(&json!({
            "enabled": true, "port": port, "token": "chat-bots-token-0123456789",
            "discordBotToken": "discord-secret", "discordChannelId": "C-DISCORD",
            "slackBotToken": "xoxb-slack-secret", "slackChannelId": "C-SLACK"
        })));
        assert_eq!(status["hasDiscordToken"], json!(true));
        assert_eq!(status["discordChannelId"], json!("C-DISCORD"));
        assert_eq!(status["hasSlackToken"], json!(true));
        assert_eq!(status["slackChannelId"], json!("C-SLACK"));

        assert!(
            wait_until(4000, || sink.messages().len() >= 2).await,
            "gateway polls never reached the renderer"
        );
        let messages = sink.messages();
        let mut texts: Vec<String> = messages
            .iter()
            .map(|message| message["text"].as_str().unwrap().to_string())
            .collect();
        texts.sort();
        assert_eq!(
            texts,
            vec!["discord hi".to_string(), "slack hi".to_string()]
        );

        let discord_message = sink
            .messages()
            .iter()
            .find(|message| message["text"] == json!("discord hi"))
            .unwrap()
            .clone();
        let slack_message = sink
            .messages()
            .iter()
            .find(|message| message["text"] == json!("slack hi"))
            .unwrap()
            .clone();
        assert_eq!(discord_message["chatId"], json!(null));
        assert_eq!(slack_message["chatId"], json!(null));

        assert!(hub.handle_reply_value(&[json!(discord_message["id"].clone()), json!("discord reply")])
                .await);
        assert!(hub.handle_reply_value(&[json!(slack_message["id"].clone()), json!("slack reply")])
                .await);

        assert!(
            wait_until(2000, || discord
                .hits
                .lock()
                .unwrap()
                .iter()
                .any(
                    |hit| hit.method == "POST" && hit.path.contains("/channels/C-DISCORD/messages")
                ))
            .await
        );
        let discord_post = {
            let hits = discord.hits.lock().unwrap();
            hits.iter()
                .find(|hit| hit.method == "POST")
                .cloned()
                .unwrap()
        };
        assert_eq!(discord_post.json_body()["content"], json!("discord reply"));
        assert_eq!(
            discord_post.authorization.as_deref(),
            Some("Bot discord-secret")
        );

        assert!(
            wait_until(2000, || slack
                .hits
                .lock()
                .unwrap()
                .iter()
                .any(|hit| hit.path.contains("/chat.postMessage")))
            .await
        );
        let slack_post = {
            let hits = slack.hits.lock().unwrap();
            hits.iter()
                .find(|hit| hit.path.contains("/chat.postMessage"))
                .cloned()
                .unwrap()
        };
        assert_eq!(
            slack_post.authorization.as_deref(),
            Some("Bearer xoxb-slack-secret")
        );
        assert!(
            slack_post
                .content_type
                .as_deref()
                .unwrap_or("")
                .contains("application/x-www-form-urlencoded"),
            "slack replies post form-encoded: {:?}",
            slack_post.content_type
        );
        let form = slack_post.form_pairs();
        assert!(form.contains(&("channel".to_string(), "C-SLACK".to_string())));
        assert!(form.contains(&("text".to_string(), "slack reply".to_string())));

        // The bot-authored messages never forwarded; polls advance their cursors.
        assert!(wait_until(2000, || discord.hits.lock().unwrap().len() > 2).await);
        assert!(
            discord
                .hits
                .lock()
                .unwrap()
                .iter()
                .any(|hit| hit.query().contains("after=11")),
            "discord after-cursor never advanced"
        );

        discord.stop();
        slack.stop();
        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 7. ACP bridge: auth, initialize, alias prompt -------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_bridge_enforces_auth_and_returns_the_active_chat_reply() {
        let dir = temp_dir();
        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);
        let port = free_port();
        let token = "acp-test-token-0123456789";
        configure_and_wait_running(&hub, port, token).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = client();
        let auth = format!("Bearer {token}");

        let call = |body: Value, auth: Option<String>| {
            let client = client.clone();
            let base = base.clone();
            async move {
                let mut request = client
                    .post(format!("{base}/acp"))
                    .header("content-type", "application/json")
                    .json(&body);
                if let Some(auth) = auth {
                    request = request.header("authorization", auth);
                }
                request.send().await.unwrap()
            }
        };

        let denied = call(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            None,
        )
        .await;
        assert_eq!(denied.status().as_u16(), 401);
        assert!(
            sink.recorded().is_empty(),
            "no renderer traffic before auth"
        );

        let init = call(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            Some(auth.clone()),
        )
        .await;
        let init_body = init.json::<Value>().await.unwrap();
        assert_eq!(init_body["jsonrpc"], json!("2.0"));
        assert_eq!(init_body["id"], json!(1));
        assert_eq!(init_body["result"]["protocolVersion"], json!(1));
        assert_eq!(
            init_body["result"]["agentCapabilities"]["loadSession"],
            json!(true)
        );
        assert_eq!(
            init_body["result"]["agentCapabilities"]["sessionCapabilities"]["resume"],
            json!(true)
        );
        assert_eq!(init_body["result"]["authMethods"], json!([]));

        // The test sink never answers control calls: session/new waits the
        // full 8 s bound (Audit F11) and then fails honestly instead of
        // reporting the legacy active-chat alias as a created session.
        let created = call(
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": dir, "mcpServers": []}}),
            Some(auth.clone()),
        )
        .await;
        let created_body = created.json::<Value>().await.unwrap();
        assert_eq!(created_body["id"], json!(2));
        assert_eq!(created_body["error"]["code"], json!(-32000));
        assert_eq!(
            created_body["error"]["message"],
            json!("The VibeCode3 window did not answer.")
        );
        assert!(created_body.get("result").is_none());

        let prompt = tokio::spawn(call(
            json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {
                "sessionId": ACP_ACTIVE_SESSION_ID,
                "prompt": [{"type": "text", "text": "hello over ACP"}]
            }}),
            Some(auth.clone()),
        ));
        assert!(
            wait_until(2000, || !sink.messages().is_empty()).await,
            "prompt never reached the renderer"
        );
        let message = sink.messages()[0].clone();
        assert_eq!(message["text"], json!("hello over ACP"));
        assert_eq!(message["sessionId"], json!(null));
        assert_eq!(message["chatId"], json!(null));
        assert_eq!(message["stream"], json!(true));

        assert!(hub.handle_reply_value(&[message["id"].clone(), json!("hello from VibeCode3")])
                .await);
        let reply = prompt.await.unwrap();
        let reply_body = reply.json::<Value>().await.unwrap();
        assert_eq!(reply_body["id"], json!(3));
        assert_eq!(reply_body["result"]["stopReason"], json!("end_turn"));
        assert_eq!(
            reply_body["result"]["_meta"]["text"],
            json!("hello from VibeCode3")
        );

        let unknown = call(
            json!({"jsonrpc": "2.0", "id": 4, "method": "nope", "params": {}}),
            Some(auth.clone()),
        )
        .await;
        let unknown_body = unknown.json::<Value>().await.unwrap();
        assert_eq!(unknown_body["id"], json!(4));
        assert_eq!(unknown_body["error"]["code"], json!(-32601));

        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 8. ACP streaming, cancel and result frames ------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_streaming_forwards_updates_cancel_and_result_frames() {
        let dir = temp_dir();
        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);
        let port = free_port();
        let token = "acp-stream-token-0123456789";
        configure_and_wait_running(&hub, port, token).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = client();
        let auth = format!("Bearer {token}");

        let streaming = client
            .post(format!("{base}/acp"))
            .header("authorization", &auth)
            .header("accept", "text/event-stream")
            .json(
                &json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": {
                    "sessionId": ACP_ACTIVE_SESSION_ID,
                    "prompt": [{"type": "text", "text": "stream please"}]
                }}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(streaming.status().as_u16(), 200);
        assert!(streaming
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .contains("text/event-stream"));

        assert!(
            wait_until(2000, || !sink.messages().is_empty()).await,
            "stream prompt never reached the renderer"
        );
        let message = sink.messages()[0].clone();
        assert_eq!(message["text"], json!("stream please"));
        assert_eq!(message["stream"], json!(true));
        let message_id = message["id"].as_str().unwrap().to_string();

        assert_eq!(
            hub.handle_event_value(&[
                json!(message_id),
                json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "live chunk"}})
            ]),
            json!(true)
        );
        assert!(hub.handle_reply_value(&[json!(message_id), json!("stream final")])
                .await);
        let stream_text = streaming.text().await.unwrap();
        assert!(
            stream_text.contains("event: session/update"),
            "missing update frame: {stream_text}"
        );
        assert!(stream_text.contains("\"sessionUpdate\":\"agent_message_chunk\""));
        assert!(stream_text.contains("\"text\":\"live chunk\""));
        assert!(
            stream_text.contains("event: result"),
            "missing result frame: {stream_text}"
        );
        assert!(stream_text.contains("\"text\":\"stream final\""));

        // A second prompt gets cancelled through session/cancel.
        let cancelling =
            {
                let client = client.clone();
                let base = base.clone();
                let auth = auth.clone();
                tokio::spawn(async move {
                    client
                    .post(format!("{base}/acp"))
                    .header("authorization", auth)
                    .json(&json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {
                        "sessionId": ACP_ACTIVE_SESSION_ID,
                        "prompt": [{"type": "text", "text": "long task"}]
                    }}))
                    .send()
                    .await
                    .unwrap()
                })
            };
        assert!(wait_until(2000, || sink.messages().len() == 2).await);
        let cancelled_id = sink.messages()[1]["id"].as_str().unwrap().to_string();
        let cancel = client
            .post(format!("{base}/acp"))
            .header("authorization", &auth)
            .json(&json!({"jsonrpc": "2.0", "id": 4, "method": "session/cancel", "params": {"sessionId": ACP_ACTIVE_SESSION_ID}}))
            .send()
            .await
            .unwrap();
        let cancel_body = cancel.json::<Value>().await.unwrap();
        assert_eq!(cancel_body["id"], json!(4));
        assert_eq!(cancel_body["result"]["cancelled"], json!(true));
        assert!(
            wait_until(2000, || !sink
                .channels_named("workspace:remote:cancel")
                .is_empty())
            .await
        );
        let cancel_payload = sink.channels_named("workspace:remote:cancel")[0].clone();
        assert_eq!(cancel_payload["id"], json!(cancelled_id));
        // cancel_requested lands in the journal for replay.
        assert_eq!(
            hub.handle_event_value(&[
                json!(cancelled_id),
                json!({"sessionUpdate": "cancel_requested"})
            ]),
            json!(true)
        );
        assert!(hub.handle_reply_value(&[json!(cancelled_id), json!("cancelled")])
                .await);
        let cancelled_reply = cancelling.await.unwrap();
        let cancelled_body = cancelled_reply.json::<Value>().await.unwrap();
        assert_eq!(cancelled_body["result"]["stopReason"], json!("cancelled"));

        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 9. ACP session lifecycle through renderer control replies --------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_session_lifecycle_uses_control_replies_and_validates_ids() {
        let dir = temp_dir();
        write_store_file(
            &dir,
            "sessions.json",
            json!({"version": 1, "sessions": [
                {"id": "s-one", "title": "Alpha chat", "projectRoot": "/tmp/alpha", "updatedAt": 111, "turns": 2},
                {"id": "s-two", "title": "Beta chat", "projectRoot": "/tmp/beta", "updatedAt": 222, "turns": 1}
            ]}),
        );
        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);
        let port = free_port();
        let token = "acp-lifecycle-token-0123456789";

        // Renderer behavior: select answers per-session; new/fork answer s-new;
        // close reports one stopped turn. Select failure is injectable.
        #[derive(PartialEq)]
        enum SelectMode {
            Ok,
            NoChat,
        }
        let select_mode = Arc::new(Mutex::new(SelectMode::Ok));
        let select_mode_sink = Arc::clone(&select_mode);
        let long_title = "t".repeat(400);
        let long_title_sink = long_title.clone();
        sink.auto_reply(move |hub, channel, payload| {
            // Only the control channels carry a requestId to answer.
            if !matches!(channel, "workspace:remote:select" | "workspace:remote:new" | "workspace:remote:close") {
                return;
            }
            let request_id = payload["requestId"].as_str().unwrap().to_string();
            let reply = |hub: &Arc<RemoteHub>, result: Value| {
                hub.handle_control_reply_value(&[json!(request_id), result]);
            };
            match channel {
                "workspace:remote:select" => {
                    let session_id = payload["sessionId"].as_str().unwrap().to_string();
                    if *select_mode_sink.lock().unwrap() == SelectMode::NoChat {
                        reply(hub, json!({"ok": false, "error": "No such chat."}));
                        return;
                    }
                    let (title, project_root) = match session_id.as_str() {
                        "s-one" => ("Alpha chat", "/tmp/alpha"),
                        // The 400-char title exercises control-reply truncation.
                        _ => (long_title_sink.as_str(), "/tmp/beta"),
                    };
                    reply(hub, json!({"ok": true, "sessionId": session_id, "title": title, "projectRoot": project_root}));
                }
                "workspace:remote:new" => {
                    reply(hub, json!({"ok": true, "sessionId": "s-new", "title": "New chat", "projectRoot": "/tmp/alpha"}));
                }
                "workspace:remote:close" => {
                    reply(hub, json!({"ok": true, "closed": 1}));
                }
                _ => {}
            }
        });

        configure_and_wait_running(&hub, port, token).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = client();
        let auth = format!("Bearer {token}");
        let call = |body: Value| {
            let client = client.clone();
            let base = base.clone();
            let auth = auth.clone();
            async move {
                client
                    .post(format!("{base}/acp"))
                    .header("authorization", auth)
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
            }
        };

        // initialize
        let init =
            call(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})).await;
        assert_eq!(
            init.json::<Value>().await.unwrap()["result"]["agentCapabilities"]
                ["sessionCapabilities"]["close"],
            json!(true)
        );

        // session/load validates ids before touching the renderer.
        let load_path = call(json!({"jsonrpc": "2.0", "id": 2, "method": "session/load", "params": {"sessionId": "../etc/passwd"}})).await;
        let load_path_body = load_path.json::<Value>().await.unwrap();
        assert_eq!(load_path_body["error"]["code"], json!(-32602));
        assert!(sink.channels_named("workspace:remote:select").is_empty());

        let load_missing = call(json!({"jsonrpc": "2.0", "id": 3, "method": "session/load", "params": {"sessionId": "s-missing"}})).await;
        assert_eq!(
            load_missing.json::<Value>().await.unwrap()["error"]["code"],
            json!(-32004)
        );

        let loaded = call(json!({"jsonrpc": "2.0", "id": 4, "method": "session/load", "params": {"sessionId": "s-one"}})).await;
        let loaded_body = loaded.json::<Value>().await.unwrap();
        assert_eq!(loaded_body["result"]["sessionId"], json!("s-one"));
        assert_eq!(loaded_body["result"]["title"], json!("Alpha chat"));
        assert_eq!(loaded_body["result"]["projectRoot"], json!("/tmp/alpha"));
        assert_eq!(
            sink.channels_named("workspace:remote:select")
                .last()
                .unwrap()["sessionId"],
            json!("s-one")
        );

        // resume is an alias for load; control-reply titles are truncated to
        // 300 chars (the TS slice).
        let resumed = call(json!({"jsonrpc": "2.0", "id": 5, "method": "session/resume", "params": {"sessionId": "s-two"}})).await;
        let resumed_body = resumed.json::<Value>().await.unwrap();
        assert_eq!(resumed_body["result"]["sessionId"], json!("s-two"));
        assert_eq!(
            resumed_body["result"]["title"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            300
        );

        // The renderer can honestly report a missing chat.
        *select_mode.lock().unwrap() = SelectMode::NoChat;
        let gone = call(json!({"jsonrpc": "2.0", "id": 6, "method": "session/load", "params": {"sessionId": "s-one"}})).await;
        let gone_body = gone.json::<Value>().await.unwrap();
        assert_eq!(gone_body["error"]["code"], json!(-32004));
        assert_eq!(gone_body["error"]["message"], json!("No such chat."));
        *select_mode.lock().unwrap() = SelectMode::Ok;

        // session/list serves the stored sessions.
        let listed =
            call(json!({"jsonrpc": "2.0", "id": 7, "method": "session/list", "params": {}})).await;
        let listed_body = listed.json::<Value>().await.unwrap();
        assert_eq!(
            listed_body["result"]["sessions"][0]["sessionId"],
            json!("s-one")
        );
        assert_eq!(
            listed_body["result"]["sessions"][0]["updatedAt"],
            json!(111)
        );
        assert_eq!(
            listed_body["result"]["sessions"].as_array().unwrap().len(),
            2
        );

        // session/new creates a real chat through the renderer.
        let created = call(json!({"jsonrpc": "2.0", "id": 8, "method": "session/new", "params": {"cwd": "/etc", "mcpServers": []}})).await;
        let created_body = created.json::<Value>().await.unwrap();
        assert_eq!(created_body["result"]["sessionId"], json!("s-new"));
        assert_eq!(created_body["result"]["title"], json!("New chat"));
        assert!(sink.channels_named("workspace:remote:new")[0]
            .get("forkFrom")
            .is_none());

        // /api/status reflects the active chat and never leaks the token.
        let status = client
            .get(format!("{base}/api/status"))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(status["ok"], json!(true));
        assert_eq!(status["running"], json!(true));
        assert_eq!(status["activeSessionId"], json!("s-new"));
        assert_eq!(status["activeSession"], json!(null));
        assert_eq!(status["pendingRequests"], json!(0));
        assert!(!status.to_string().contains(token));

        // Prompt targeting a stored session forwards that exact id.
        let bad_prompt = call(
            json!({"jsonrpc": "2.0", "id": 9, "method": "session/prompt", "params": {
                "sessionId": "../../secret", "prompt": [{"type": "text", "text": "nope"}]
            }}),
        )
        .await;
        assert_eq!(
            bad_prompt.json::<Value>().await.unwrap()["error"]["code"],
            json!(-32602)
        );
        let missing_prompt = call(
            json!({"jsonrpc": "2.0", "id": 10, "method": "session/prompt", "params": {
                "sessionId": "s-missing", "prompt": [{"type": "text", "text": "nope"}]
            }}),
        )
        .await;
        assert_eq!(
            missing_prompt.json::<Value>().await.unwrap()["error"]["code"],
            json!(-32004)
        );
        assert!(sink.messages().is_empty());

        let targeted = tokio::spawn(call(
            json!({"jsonrpc": "2.0", "id": 11, "method": "session/prompt", "params": {
                "sessionId": "s-one", "prompt": [{"type": "text", "text": "target alpha"}]
            }}),
        ));
        assert!(wait_until(2000, || !sink.messages().is_empty()).await);
        let message = sink.messages()[0].clone();
        assert_eq!(message["text"], json!("target alpha"));
        assert_eq!(message["sessionId"], json!("s-one"));
        let message_id = message["id"].as_str().unwrap().to_string();

        assert_eq!(
            hub.handle_event_value(&[
                json!(message_id),
                json!({"sessionUpdate": "approval_requested", "approvalId": "a"})
            ]),
            json!(true)
        );
        // resume with cursor replays the journaled events.
        let replay = call(json!({"jsonrpc": "2.0", "id": 101, "method": "session/resume", "params": {"sessionId": "s-one", "cursor": 0}})).await;
        let replay_body = replay.json::<Value>().await.unwrap();
        assert_eq!(replay_body["result"]["cursor"], json!(1));
        assert_eq!(
            replay_body["result"]["events"][0]["update"]["sessionUpdate"],
            json!("approval_requested")
        );
        let replay_empty = call(json!({"jsonrpc": "2.0", "id": 102, "method": "session/replay", "params": {"sessionId": "s-one", "cursor": 1}})).await;
        assert_eq!(
            replay_empty.json::<Value>().await.unwrap()["result"]["events"],
            json!([])
        );

        assert_eq!(
            hub.handle_event_value(&[
                json!(message_id),
                json!({"sessionUpdate": "approval_settled", "approvalId": "a"})
            ]),
            json!(true)
        );
        assert!(hub.handle_reply_value(&[json!(message_id), json!("alpha reply")])
                .await);
        let targeted_body = targeted.await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(targeted_body["id"], json!(11));
        assert_eq!(targeted_body["result"]["stopReason"], json!("end_turn"));
        assert_eq!(
            targeted_body["result"]["_meta"]["text"],
            json!("alpha reply")
        );

        let status_after_load = client
            .get(format!("{base}/api/status"))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(status_after_load["activeSessionId"], json!("s-one"));
        assert_eq!(
            status_after_load["activeSession"]["title"],
            json!("Alpha chat")
        );

        // The finished turn is replayable: settled + turn_finished.
        let replay_after = call(json!({"jsonrpc": "2.0", "id": 103, "method": "session/replay", "params": {"sessionId": "s-one", "cursor": 1}})).await;
        let replay_after_body = replay_after.json::<Value>().await.unwrap();
        let events = replay_after_body["result"]["events"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0]["update"]["sessionUpdate"],
            json!("approval_settled")
        );
        assert_eq!(events[1]["update"]["sessionUpdate"], json!("turn_finished"));

        // Fork asks the renderer to fork, and reports the parent.
        let forked = call(json!({"jsonrpc": "2.0", "id": 104, "method": "session/fork", "params": {"sessionId": "s-one"}})).await;
        let forked_body = forked.json::<Value>().await.unwrap();
        assert_eq!(forked_body["result"]["parentSessionId"], json!("s-one"));
        assert_eq!(forked_body["result"]["sessionId"], json!("s-new"));
        assert_eq!(forked_body["result"]["cursor"], json!(0));
        assert!(sink
            .channels_named("workspace:remote:new")
            .iter()
            .any(|payload| payload.get("forkFrom") == Some(&json!("s-one"))));

        // A pending prompt on s-one is resolved as cancelled when closing.
        let pending_prompt = tokio::spawn(call(
            json!({"jsonrpc": "2.0", "id": 11, "method": "session/prompt", "params": {
                "sessionId": "s-one", "prompt": [{"type": "text", "text": "long thing"}]
            }}),
        ));
        assert!(wait_until(2000, || sink.messages().len() == 2).await);
        let pending_status = client
            .get(format!("{base}/api/status"))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(pending_status["pendingRequests"], json!(1));
        assert_eq!(pending_status["pendingSessionIds"], json!(["s-one"]));

        // cancel first (its journal entry), then close.
        let cancel = call(json!({"jsonrpc": "2.0", "id": 105, "method": "session/cancel", "params": {"sessionId": "s-one"}})).await;
        assert_eq!(
            cancel.json::<Value>().await.unwrap()["result"]["cancelled"],
            json!(true)
        );

        let close_bad = call(json!({"jsonrpc": "2.0", "id": 12, "method": "session/close", "params": {"sessionId": "/tmp/alpha"}})).await;
        assert_eq!(
            close_bad.json::<Value>().await.unwrap()["error"]["code"],
            json!(-32602)
        );
        let close_missing = call(json!({"jsonrpc": "2.0", "id": 13, "method": "session/close", "params": {"sessionId": "s-missing"}})).await;
        assert_eq!(
            close_missing.json::<Value>().await.unwrap()["error"]["code"],
            json!(-32004)
        );
        let closed = call(json!({"jsonrpc": "2.0", "id": 14, "method": "session/close", "params": {"sessionId": "s-one"}})).await;
        let closed_body = closed.json::<Value>().await.unwrap();
        assert_eq!(closed_body["result"]["closed"], json!(true));
        assert_eq!(closed_body["result"]["sessionId"], json!("s-one"));
        assert_eq!(closed_body["result"]["closedRequests"], json!(1));
        assert_eq!(closed_body["result"]["stopped"], json!(1));
        assert_eq!(
            sink.channels_named("workspace:remote:close")
                .last()
                .unwrap()["sessionId"],
            json!("s-one")
        );
        let pending_body = pending_prompt.await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(pending_body["result"]["stopReason"], json!("cancelled"));
        assert_eq!(
            pending_body["result"]["_meta"]["text"],
            json!("Session closed.")
        );

        let status_after_close = client
            .get(format!("{base}/api/status"))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(status_after_close["activeSessionId"], json!(null));
        assert_eq!(status_after_close["pendingRequests"], json!(0));

        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 9b. conversation fork at a message boundary (AgentCore
    //        ConversationStore fork semantics) ------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_session_fork_at_message_boundary_shares_prefix_and_stays_independent() {
        let dir = temp_dir();
        write_store_file(
            &dir,
            "sessions.json",
            json!({"version": 1, "sessions": [
                {"id": "s-one", "title": "Alpha chat", "projectRoot": "/tmp/alpha", "updatedAt": 111, "turns": 3}
            ]}),
        );
        // A stored conversation: six engine messages u1,a1,u2,a2,u3,a3 with
        // stable ids and the matching transcript blocks.
        let mut messages = Vec::new();
        let mut blocks = Vec::new();
        for index in 0..6 {
            let role = if index % 2 == 0 { "user" } else { "assistant" };
            messages.push(json!({
                "id": format!("m-{index}"),
                "role": role,
                "content": format!("message {index}"),
            }));
            blocks.push(json!({"kind": role, "turnId": format!("t{}", index / 2)}));
        }
        std::fs::create_dir_all(dir.join("conversations")).unwrap();
        write_store_file(
            &dir,
            "conversations/s-one.json",
            json!({
                "version": 1,
                "id": "s-one",
                "savedAt": 111,
                "blocks": blocks,
                "engineMessages": serde_json::to_string(&messages).unwrap(),
            }),
        );

        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);
        let port = free_port();
        let token = "acp-fork-token-0123456789";
        let store_dir = dir.clone();
        sink.auto_reply(move |hub, channel, payload| {
            if channel != "workspace:remote:new" {
                return;
            }
            // The real renderer's forkSession persists the child session
            // record before replying; simulate that so the child is a
            // first-class stored chat for the replay check below.
            if let Ok(raw) = std::fs::read_to_string(store_dir.join("sessions.json")) {
                if let Ok(mut file) = serde_json::from_str::<Value>(&raw) {
                    if let Some(sessions) = file.get_mut("sessions").and_then(Value::as_array_mut) {
                        sessions.push(json!({
                            "id": "s-child", "title": "Alpha chat (fork)",
                            "projectRoot": "/tmp/alpha", "updatedAt": 222, "turns": 3
                        }));
                    }
                    let _ = std::fs::write(
                        store_dir.join("sessions.json"),
                        serde_json::to_string(&file).unwrap(),
                    );
                }
            }
            let request_id = payload["requestId"].as_str().unwrap().to_string();
            hub.handle_control_reply_value(&[
                json!(request_id),
                json!({"ok": true, "sessionId": "s-child", "title": "Fork", "projectRoot": "/tmp/alpha"}),
            ]);
        });
        configure_and_wait_running(&hub, port, token).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = client();
        let auth = format!("Bearer {token}");
        let call = |body: Value| {
            let client = client.clone();
            let base = base.clone();
            let auth = auth.clone();
            async move {
                client
                    .post(format!("{base}/acp"))
                    .header("authorization", auth)
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
            }
        };
        let _ = call(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        )
        .await;

        // Fork AT message m-3: the child shares messages[0..3] — everything
        // strictly before the boundary.
        let forked = call(
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/fork", "params": {
                "sessionId": "s-one", "forkFrom": "m-3"
            }}),
        )
        .await;
        let forked_body = forked.json::<Value>().await.unwrap();
        assert_eq!(forked_body["result"]["sessionId"], json!("s-child"));
        assert_eq!(forked_body["result"]["parentSessionId"], json!("s-one"));
        assert_eq!(forked_body["result"]["cursor"], json!(0));
        assert_eq!(forked_body["result"]["forkedMessages"], json!(3));
        // The renderer's create request carried the boundary alongside the
        // parent, so a boundary-aware shell can act on it.
        let new_requests = sink.channels_named("workspace:remote:new");
        assert_eq!(new_requests.len(), 1);
        assert_eq!(new_requests[0]["forkFrom"], json!("s-one"));
        assert_eq!(new_requests[0]["forkAtMessage"], json!("m-3"));

        // The child conversation holds exactly the shared prefix; the
        // source is untouched.
        let store = vibe_workspace::store::WorkspaceStore::new(&dir);
        let parent = store.read_conversation("s-one").unwrap();
        let child = store.read_conversation("s-child").unwrap();
        assert_eq!(parent.saved_at, 111, "the fork never mutates the source");
        let parent_rows: Vec<Value> =
            serde_json::from_str(parent.engine_messages.as_deref().unwrap()).unwrap();
        let child_rows: Vec<Value> =
            serde_json::from_str(child.engine_messages.as_deref().unwrap()).unwrap();
        assert_eq!(parent_rows.len(), 6);
        assert_eq!(child_rows.len(), 3);
        assert_eq!(
            child_rows
                .iter()
                .map(|row| row["id"].clone())
                .collect::<Vec<_>>(),
            vec![json!("m-0"), json!("m-1"), json!("m-2")]
        );
        // Blocks carried over up to the second user turn.
        assert_eq!(child.blocks.len(), 4);

        // Both conversations continue independently.
        let mut parent_next = parent.clone();
        let mut parent_rows = parent_rows.clone();
        parent_rows.push(json!({"id": "m-6", "role": "assistant", "content": "parent only"}));
        parent_next.engine_messages = Some(serde_json::to_string(&parent_rows).unwrap());
        store.write_conversation(&parent_next).unwrap();
        let mut child_next = child.clone();
        let mut child_rows = child_rows.clone();
        child_rows.push(json!({"id": "m-c6", "role": "assistant", "content": "child only"}));
        child_next.engine_messages = Some(serde_json::to_string(&child_rows).unwrap());
        store.write_conversation(&child_next).unwrap();
        let parent_after: Vec<Value> = serde_json::from_str(
            store
                .read_conversation("s-one")
                .unwrap()
                .engine_messages
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        let child_after: Vec<Value> = serde_json::from_str(
            store
                .read_conversation("s-child")
                .unwrap()
                .engine_messages
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(parent_after.len(), 7);
        assert_eq!(child_after.len(), 4);
        assert!(parent_after.iter().all(|row| row["id"] != json!("m-c6")));
        assert!(child_after.iter().all(|row| row["id"] != json!("m-6")));

        // The forked chat's journal is its own: replay starts empty.
        let replay = call(
            json!({"jsonrpc": "2.0", "id": 3, "method": "session/replay", "params": {
                "sessionId": "s-child", "cursor": 0
            }}),
        )
        .await;
        let replay_body = replay.json::<Value>().await.unwrap();
        assert_eq!(replay_body["result"]["events"], json!([]));
        assert_eq!(replay_body["result"]["cursor"], json!(0));

        // An unknown boundary fails before any child chat is created.
        let missing = call(
            json!({"jsonrpc": "2.0", "id": 4, "method": "session/fork", "params": {
                "sessionId": "s-one", "forkFrom": "m-404"
            }}),
        )
        .await;
        let missing_body = missing.json::<Value>().await.unwrap();
        assert_eq!(missing_body["error"]["code"], json!(-32004));
        assert_eq!(
            missing_body["error"]["message"],
            json!("That message is not in the conversation.")
        );
        assert_eq!(
            sink.channels_named("workspace:remote:new").len(),
            1,
            "no renderer request for an unresolvable fork"
        );
        // A malformed message id is a parameter error.
        let malformed = call(
            json!({"jsonrpc": "2.0", "id": 5, "method": "session/fork", "params": {
                "sessionId": "s-one", "forkFrom": "../../etc/passwd"
            }}),
        )
        .await;
        assert_eq!(
            malformed.json::<Value>().await.unwrap()["error"]["code"],
            json!(-32602)
        );

        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 10. approval bridging ----------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_approvals_forward_decisions_and_bridge_back() {
        let dir = temp_dir();
        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);
        let port = free_port();
        let token = "approval-token-0123456789";
        configure_and_wait_running(&hub, port, token).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = client();
        let auth = format!("Bearer {token}");

        let invalid = client
            .post(format!("{base}/acp"))
            .header("authorization", &auth)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "session/approval", "params": {"requestId": "", "decision": "once"}}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(invalid["error"]["code"], json!(-32602));
        assert_eq!(
            invalid["error"]["message"],
            json!("session/approval needs requestId and decision (once|always|never|deny|acceptAll|rejectAll)")
        );

        let approval = {
            let client = client.clone();
            let base = base.clone();
            let auth = auth.clone();
            tokio::spawn(async move {
                client
                    .post(format!("{base}/acp"))
                    .header("authorization", auth)
                    .json(&json!({"jsonrpc": "2.0", "id": 5, "method": "session/approval", "params": {"requestId": "req-1", "decision": "once"}}))
                    .send()
                    .await
                    .unwrap()
            })
        };
        assert!(
            wait_until(2000, || !sink
                .channels_named("workspace:remote:decision")
                .is_empty())
            .await,
            "decision never reached the renderer"
        );
        let decision = sink.channels_named("workspace:remote:decision")[0].clone();
        assert_eq!(decision["approvalRequestId"], json!("req-1"));
        assert_eq!(decision["decision"], json!("once"));
        let request_id = decision["requestId"].as_str().unwrap().to_string();
        assert!(hub.handle_control_reply_value(&[json!(request_id), json!({"ok": true})]));
        let approved = approval.await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(approved["id"], json!(5));
        assert_eq!(approved["result"]["delivered"], json!(true));
        assert_eq!(approved["result"]["settled"], json!(true));

        // A rejected decision surfaces the renderer's error verbatim.
        let rejection = {
            let client = client.clone();
            let base = base.clone();
            let auth = auth.clone();
            tokio::spawn(async move {
                client
                    .post(format!("{base}/acp"))
                    .header("authorization", auth)
                    .json(&json!({"jsonrpc": "2.0", "id": 6, "method": "session/approval", "params": {"requestId": "missing", "decision": "deny"}}))
                    .send()
                    .await
                    .unwrap()
            })
        };
        assert!(
            wait_until(2000, || sink
                .channels_named("workspace:remote:decision")
                .len()
                == 2)
            .await
        );
        let rejected_request = sink.channels_named("workspace:remote:decision")[1]["requestId"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(hub.handle_control_reply_value(&[
                json!(rejected_request),
                json!({"ok": false, "error": "No pending approval or patch matches that requestId."})
            ]));
        let rejected = rejection.await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(rejected["id"], json!(6));
        assert_eq!(
            rejected["error"]["message"],
            json!("No pending approval or patch matches that requestId.")
        );

        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 11. ACP prompt idempotency + cross-process recovery --------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_prompt_idempotency_joins_retries_and_recovers_across_restart() {
        let dir = temp_dir();
        let sink = Arc::new(TestSink::default());
        let endpoints = GatewayEndpoints::default();
        let hub = test_hub(&dir, &sink, endpoints.clone(), None);
        let port = free_port();
        let token = "idempotent-token-0123456789";
        configure_and_wait_running(&hub, port, token).await;
        let base = format!("http://127.0.0.1:{port}");
        let client = client();
        let auth = format!("Bearer {token}");
        let prompt = |rpc_id: i64, message_id: &str, text: &str| {
            let client = client.clone();
            let base = base.clone();
            let auth = auth.clone();
            let body = json!({"jsonrpc": "2.0", "id": rpc_id, "method": "session/prompt", "params": {
                "sessionId": ACP_ACTIVE_SESSION_ID, "messageId": message_id,
                "prompt": [{"type": "text", "text": text}]
            }});
            async move {
                client
                    .post(format!("{base}/acp"))
                    .header("authorization", auth)
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
            }
        };

        // First admission starts the turn; a retry with the same id joins it.
        let first = tokio::spawn(prompt(10, "acp-key-1", "acp idempotent"));
        assert!(
            wait_until(2000, || sink
                .messages()
                .iter()
                .any(|message| message["text"] == json!("acp idempotent")))
            .await
        );
        let duplicate = tokio::spawn(prompt(11, "acp-key-1", "acp idempotent"));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            sink.messages()
                .iter()
                .filter(|message| message["text"] == json!("acp idempotent"))
                .count(),
            1,
            "in-flight retry must not start a second turn"
        );
        let message_id = sink
            .messages()
            .iter()
            .find(|message| message["text"] == json!("acp idempotent"))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(hub.handle_reply_value(&[json!(message_id), json!("idempotent reply")])
                .await);

        let first_body = first.await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(first_body["id"], json!(10));
        assert_eq!(
            first_body["result"]["_meta"]["text"],
            json!("idempotent reply")
        );
        let duplicate_body = duplicate.await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(duplicate_body["id"], json!(11));
        assert_eq!(duplicate_body["result"]["stopReason"], json!("end_turn"));
        assert_eq!(
            duplicate_body["result"]["_meta"]["text"],
            json!("idempotent reply")
        );

        // After completion the same id replays the stored result.
        let replay = prompt(12, "acp-key-1", "acp idempotent").await;
        let replay_body = replay.json::<Value>().await.unwrap();
        assert_eq!(replay_body["id"], json!(12));
        assert_eq!(
            replay_body["result"]["_meta"]["text"],
            json!("idempotent reply")
        );
        assert_eq!(
            sink.messages()
                .iter()
                .filter(|message| message["text"] == json!("acp idempotent"))
                .count(),
            1
        );

        // Same id with different text is a conflict.
        let conflict = prompt(13, "acp-key-1", "different text with same id").await;
        let conflict_body = conflict.json::<Value>().await.unwrap();
        assert_eq!(conflict_body["id"], json!(13));
        assert_eq!(conflict_body["error"]["code"], json!(-32000));
        assert_eq!(
            conflict_body["error"]["message"],
            json!("The same message id was reused for different prompt text.")
        );

        // Leave a prompt running, "crash" (no reply, no shutdown settle), and
        // restart: recovery fails it instead of re-running it.
        let orphan = tokio::spawn(prompt(14, "recover-key-1", "never answered"));
        assert!(
            wait_until(2000, || sink
                .messages()
                .iter()
                .any(|message| message["text"] == json!("never answered")))
            .await
        );
        // The orphan stays pending on the dropped hub; detaching is intentional
        // (nothing must settle or re-run it below).
        drop(orphan);
        hub.configure(Some(&json!({"enabled": false})));
        drop(hub);
        drop(sink);

        let sink2 = Arc::new(TestSink::default());
        let hub2 = test_hub(&dir, &sink2, endpoints, None);
        let port2 = free_port();
        configure_and_wait_running(&hub2, port2, token).await;
        let base2 = format!("http://127.0.0.1:{port2}");
        let recovered = client
            .post(format!("{base2}/acp"))
            .header("authorization", format!("Bearer {token}"))
            .json(
                &json!({"jsonrpc": "2.0", "id": 15, "method": "session/prompt", "params": {
                    "sessionId": ACP_ACTIVE_SESSION_ID, "messageId": "recover-key-1",
                    "prompt": [{"type": "text", "text": "never answered"}]
                }}),
            )
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(recovered["id"], json!(15));
        assert_eq!(recovered["error"]["code"], json!(-32000));
        assert_eq!(
            recovered["error"]["message"],
            json!("VibeCode3 restarted before this prompt finished.")
        );
        assert!(
            sink2.messages().is_empty(),
            "a recovered prompt must never re-run"
        );
        // The orphan request above stays pending on the dropped hub; it must
        // not block this test, so it is intentionally never awaited.

        hub2.shutdown();
        sink2.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 12. journal paging + pruning + durability ------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn journal_pages_prunes_and_survives_restart() {
        let dir = temp_dir();
        let path = dir.join("acp-events.json");
        let journal = AcpJournal::new(path.clone(), 2000);

        for n in 0..130 {
            assert_eq!(journal.append("parent", &json!({"n": n})).unwrap(), n + 1);
        }
        assert_eq!(
            journal.append("fork", &json!({"n": 9})).unwrap(),
            1,
            "sessions cursor independently"
        );

        let first = journal.replay("parent", 0);
        assert_eq!(first["cursor"], json!(128));
        assert_eq!(first["hasMore"], json!(true));
        assert_eq!(first["events"].as_array().unwrap().len(), 128);
        assert_eq!(
            journal.replay("parent", 0),
            first,
            "replay is deterministic"
        );
        let rest = journal.replay("parent", 128);
        let cursors: Vec<Value> = rest["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["cursor"].clone())
            .collect();
        assert_eq!(cursors, vec![json!(129), json!(130)]);
        assert_eq!(journal.replay("fork", 1)["events"], json!([]));

        // Oversized events are refused like the TS 1 MiB page cap.
        let huge = "x".repeat(PAGE_BYTES + 1);
        assert!(journal.append("parent", &json!({"huge": huge})).is_err());

        // A fresh instance replays the same durable cursors.
        let reopened = AcpJournal::new(path.clone(), 2000);
        assert_eq!(reopened.replay("parent", 128), rest);

        // Pruning keeps `max_events` per session and marks the cutoff.
        let pruned = AcpJournal::new(path.clone(), 10);
        for n in 0..15 {
            pruned.append("big", &json!({"n": n})).unwrap();
        }
        let reset = pruned.replay("big", 0);
        assert_eq!(reset["reset"], json!(true));
        assert!(reset["prunedThrough"].as_u64().unwrap() > 0);
        assert!(
            !reset.to_string().contains("\"cursor\":1,"),
            "pruned events are gone"
        );
        assert_eq!(file_mode(&path), 0o600, "journal file is private");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 13. gateways + server stay off until configured ------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateways_and_server_stay_off_until_explicitly_enabled() {
        let dir = temp_dir();
        let upstream = MockUpstream::start(|_| {
            (
                200,
                json!({"ok": true, "result": [], "messages": []}).to_string(),
            )
        });
        let sink = Arc::new(TestSink::default());
        let endpoints = GatewayEndpoints {
            telegram_base: format!("http://127.0.0.1:{}", upstream.port),
            discord_base: format!("http://127.0.0.1:{}", upstream.port),
            slack_base: format!("http://127.0.0.1:{}", upstream.port),
        };
        // A hub with tokens on disk but disabled still polls nothing.
        let hub = test_hub(&dir, &sink, endpoints.clone(), Some(20));
        hub.configure(Some(&json!({
            "telegramBotToken": "tok", "telegramChatId": "42",
            "discordBotToken": "tok", "discordChannelId": "C",
            "slackBotToken": "tok", "slackChannelId": "S"
        })));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            upstream.hits.lock().unwrap().len(),
            0,
            "disabled gateways never poll"
        );
        assert_eq!(hub.status_value()["running"], json!(false));

        // Enabling turns the pollers on (positive control, still loopback).
        hub.configure(Some(&json!({
            "enabled": true, "port": free_port(), "token": "fail-closed-token-0123456789"
        })));
        assert!(
            wait_until(2000, || !upstream.hits.lock().unwrap().is_empty()).await,
            "enabled gateways must poll"
        );
        assert!(
            sink.messages().is_empty(),
            "empty poll results forward nothing"
        );

        hub.shutdown();
        sink.release();
        upstream.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 14. F9: loopback read bounds + constant-time token compare -----------

    #[test]
    fn constant_time_compare_matches_only_exact_strings() {
        assert!(constant_time_eq("Bearer abc123", "Bearer abc123"));
        assert!(constant_time_eq("", ""));
        assert!(!constant_time_eq("Bearer abc123", "Bearer abc124"));
        assert!(!constant_time_eq("Bearer abc123", "Bearer abc12"));
        assert!(!constant_time_eq("Bearer abc12", "Bearer abc123"));
        assert!(!constant_time_eq("", "Bearer abc123"));
        assert!(!constant_time_eq("Bearer abc123", ""));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_request_read_aborts_a_stalled_client() {
        // Audit F9: a client that sends a partial request and then stalls
        // used to pin a task + socket forever, unauthenticated. The bounded
        // read must give up instead of waiting on the socket.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n")
                .await
                .unwrap();
            // Hold the connection open without completing the request.
            tokio::time::sleep(Duration::from_secs(5)).await;
            stream
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        let started = tokio::time::Instant::now();
        let parsed = read_http_request_bounded(&mut client, Duration::from_millis(100)).await;
        assert!(parsed.is_none(), "a stalled request must not parse");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the read bound must fire promptly, took {:?}",
            started.elapsed()
        );
        server.abort();

        // A complete request still parses under the same bound.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            stream
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        let parsed = read_http_request_bounded(&mut client, Duration::from_secs(2)).await;
        let request = parsed.expect("a complete request must parse");
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/health");
        server.abort();
    }

    // -- 15. F10: gateway cursors survive a hub restart ------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_cursors_round_trip_through_the_cursor_file() {
        let dir = temp_dir();
        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);
        *hub.telegram_offset.lock().unwrap() = 42;
        *hub.last_discord_id.lock().unwrap() = "99".into();
        *hub.last_slack_ts.lock().unwrap() = "100.5".into();
        hub.persist_cursors();

        let cursor_path = dir.join("gateway-cursors.json");
        assert_eq!(file_mode(&cursor_path), 0o600, "cursors file must be 0600");
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&cursor_path).unwrap()).unwrap();
        assert_eq!(stored["telegramOffset"], json!(42));
        assert_eq!(stored["lastDiscordId"], json!("99"));
        assert_eq!(stored["lastSlackTs"], json!("100.5"));

        let sink2 = Arc::new(TestSink::default());
        let hub2 = test_hub(&dir, &sink2, GatewayEndpoints::default(), None);
        assert_eq!(*hub2.telegram_offset.lock().unwrap(), 42);
        assert_eq!(hub2.last_discord_id.lock().unwrap().as_str(), "99");
        assert_eq!(hub2.last_slack_ts.lock().unwrap().as_str(), "100.5");
        hub.shutdown();
        hub2.shutdown();
        sink.release();
        sink2.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn telegram_poll_persists_its_offset_across_restart() {
        let dir = temp_dir();
        let telegram = MockUpstream::start(|request| {
            if request.path.contains("/getUpdates") {
                (
                    200,
                    json!({"ok": true, "result": [
                        {"update_id": 10, "message": {"chat": {"id": 42}, "text": "hi"}}
                    ]}).to_string(),
                )
            } else {
                (200, json!({"ok": true}).to_string())
            }
        });
        let sink = Arc::new(TestSink::default());
        let endpoints = GatewayEndpoints {
            telegram_base: format!("http://127.0.0.1:{}", telegram.port),
            ..GatewayEndpoints::default()
        };
        let hub = test_hub(&dir, &sink, endpoints.clone(), Some(25));
        hub.configure(Some(&json!({
            "enabled": true, "port": free_port(), "token": "cursor-test-token-0123456789",
            "telegramBotToken": "123:abc", "telegramChatId": "42"
        })));
        assert!(
            wait_until(4000, || !sink.messages().is_empty()).await,
            "telegram poll never reached the renderer"
        );
        assert!(
            wait_until(2000, || *hub.telegram_offset.lock().unwrap() == 11).await,
            "offset never advanced past the served update"
        );
        hub.shutdown();
        sink.release();

        // A fresh hub on the same store must resume at the persisted offset
        // instead of re-serving update 10 as a brand-new prompt.
        let sink2 = Arc::new(TestSink::default());
        let hub2 = test_hub(&dir, &sink2, endpoints, Some(25));
        assert_eq!(
            *hub2.telegram_offset.lock().unwrap(),
            11,
            "the persisted offset must be restored on restart"
        );
        telegram.stop();
        hub2.shutdown();
        sink2.release();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- 16. F11: session/new waits for a slow renderer ------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_new_waits_for_a_slow_renderer_instead_of_returning_the_alias() {
        let dir = temp_dir();
        let sink = Arc::new(TestSink::default());
        let hub = test_hub(&dir, &sink, GatewayEndpoints::default(), None);
        let port = free_port();
        let token = "slow-new-token-0123456789";
        configure_and_wait_running(&hub, port, token).await;
        // The renderer answers 600 ms late — past the old 350 ms fallback,
        // well inside the 8 s bound every other control call uses.
        sink.auto_reply(move |hub, channel, payload| {
            if channel != "workspace:remote:new" {
                return;
            }
            let request_id = payload["requestId"].as_str().unwrap().to_string();
            let hub = Arc::clone(hub);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                hub.handle_control_reply_value(&[
                    json!(request_id),
                    json!({"ok": true, "sessionId": "s-slow", "title": "Slow chat", "projectRoot": "/tmp/slow"}),
                ]);
            });
        });
        let base = format!("http://127.0.0.1:{port}");
        let response = client()
            .post(format!("{base}/acp"))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {}}))
            .send()
            .await
            .unwrap();
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["id"], json!(2));
        assert_eq!(
            body["result"]["sessionId"],
            json!("s-slow"),
            "a merely slow renderer must not fall into the legacy alias: {body}"
        );
        assert!(body.get("error").is_none(), "no error expected: {body}");
        hub.shutdown();
        sink.release();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
