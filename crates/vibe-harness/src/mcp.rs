//! MCP (Model Context Protocol) client layer, ported from AgentCore's Swift
//! MCP module (`Sources/AgentCore/MCP/*`) plus the output bounding applied
//! by the `vibecode2-headless` MCP proxy.
//!
//! Ported pieces and their Swift sources:
//!
//! | Rust                          | Swift                                    |
//! |-------------------------------|------------------------------------------|
//! | [`McpServerConfig`]           | `MCPServerConfig.swift` (wire shape from |
//! |                               | `vibe_protocol::MCPServerSpec`)         |
//! | [`McpStdioClient`]            | `MCPStdioClient.swift`                   |
//! | [`McpHttpClient`]             | `MCPHttpClient.swift` (Streamable HTTP) |
//! | [`McpSseClient`]              | `MCPSSEClient.swift` (legacy GET /sse)   |
//! | [`McpPool`]                   | `MCPServerPool.swift`                    |
//! | OAuth (PKCE, token store,     | `MCPPKCE.swift`, `MCPOAuthCoordinator`  |
//! | callback server, coordinator, | `.swift`, `MCPCallbackServer.swift`,    |
//! | session holder) in             | `MCPTokenStore.swift`,                   |
//! | [`crate::mcp_oauth`]          | `MCPSessionHolder.swift`                 |
//! | [`trim_output`] /            | `OutputBudget.swift` (`MCPOutputBudget`) |
//! | [`bound_tool_result`]         | via `MCPProxy.swift`                    |
//! | cua policy gate ([`crate::cua`]| `CuaProxy.swift` computer-use mode — |
//! | invoked inline from the pool)  | the Swift re-exec'd a proxy binary;   |
//! |                                | see `cua.rs` for the adaptation        |
//!
//! Constants preserved from Swift (see each item for the source value):
//! - stdio framing is **newline-delimited JSON** (`MCPStdioClient` appends
//!   `"\n"` per payload and line-buffers stdout on `\n`).
//! - tool namespace delimiter `server__tool` is `"__"`
//!   (`MCPToolNaming.delimiter`).
//! - per-request timeout default **120 s** (`MCPStdioClient.request`,
//!   `MCPHttpClient.request`, `MCPSSEClient.request`); the `initialize`
//!   handshake timeout is **30 s** (hardcoded in `MCPStdioClient.connect`,
//!   `config.startupTimeout` for the HTTP/SSE clients).
//! - `tools/list` in the pool uses a **30 s** timeout
//!   (`MCPServerPool.listTools`).
//! - MCP tool output **prompt** cap default **65 536 bytes**, overridable
//!   via the `VIBECODE2_MCP_MAX_OUTPUT_BYTES` env var clamped to
//!   `[64, 1 000 000]` (`MCPOutputBudget.defaultMaxBytes` /
//!   `MCPOutputBudget.limit`). The cap bounds what reaches the model, not
//!   what the process buffers: process-side line/body caps
//!   (`MCP_MAX_LINE_BYTES`, `MCP_MAX_BODY_BYTES`) bound transport reads
//!   first (W4), so a hostile server's multi-gigabyte line cannot OOM the
//!   harness while the prompt budget looks intact.
//!
//! The HTTP/SSE clients carry the Swift OAuth hooks
//! (`setOAuthTokenProvider` / `setOAuthOnUnauthorized`): when a server has
//! an OAuth config, requests carry a provider-resolved bearer token, and a
//! **401 triggers exactly one** invalidate-refresh-retry before the error
//! surfaces (`MCPHttpClient.request`, `MCPSSEClient.postJSON`).
//!
//! Deliberately absent (Swift-side extras that are out of scope for this
//! port, and therefore not stubbed): the Xcode `mcpbridge` bridge. The
//! OAuth flow itself is ported in [`crate::mcp_oauth`] — see that module's
//! docs for the browser-less begin/complete split and the other deviations.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::oneshot;
use tokio::time::Duration;

use crate::mcp_oauth::{
    McpOAuthConfig, McpOAuthCoordinator, McpOAuthOnUnauthorized, McpOAuthTokenProvider,
};
use crate::tools::ToolSchema;

// ───────────────────────────── constants ─────────────────────────────

/// MCP protocol version sent in the `initialize` handshake
/// (Swift: `"2024-11-05"` in every client's `initParams`).
pub const PROTOCOL_VERSION: &str = "2024-11-05";

/// Client name sent in the `initialize` handshake
/// (Swift: `AppBranding.displayName`).
pub const CLIENT_NAME: &str = "VibeCode";

/// Client version sent in the `initialize` handshake
/// (Swift: `AgentCore.version`; here the harness crate version).
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Tool-name namespace delimiter: `server__tool`
/// (Swift `MCPToolNaming.delimiter`).
pub const MCP_TOOL_DELIMITER: &str = "__";

/// Default seconds to wait for the initial `initialize` handshake
/// (Swift `MCPServerConfig.startupTimeout` default, and the literal `30`
/// used by `MCPStdioClient.connect`).
pub const DEFAULT_STARTUP_TIMEOUT_SECS: f64 = 30.0;

/// Default per-request timeout for tool calls in seconds
/// (Swift `MCPStdioClient.request` / `MCPHttpClient.request` /
/// `MCPSSEClient.request` default `120`).
pub const DEFAULT_TOOL_TIMEOUT_SECS: f64 = 120.0;

/// Timeout the pool uses for `tools/list`
/// (Swift `MCPServerPool.listTools` passes `timeout: 30`).
pub const TOOLS_LIST_TIMEOUT_SECS: f64 = 30.0;

/// Timeout for the legacy SSE client's POST carrying a request
/// (Swift `MCPSSEClient.postAndMaybeFulfill` uses `120`).
const SSE_REQUEST_POST_TIMEOUT_SECS: f64 = 120.0;

/// Timeout for the legacy SSE client's notification POST
/// (Swift `MCPSSEClient.notify` uses `30`).
const SSE_NOTIFY_POST_TIMEOUT_SECS: f64 = 30.0;

/// Default bound, in bytes, for MCP tool output
/// (Swift `MCPOutputBudget.defaultMaxBytes = 65_536`).
pub const MCP_OUTPUT_DEFAULT_MAX_BYTES: usize = 65_536;

/// Env var overriding the MCP output bound
/// (Swift `MCPOutputBudget.limit(environment["VIBECODE2_MCP_MAX_OUTPUT_BYTES"])`).
pub const MCP_OUTPUT_BUDGET_ENV_VAR: &str = "VIBECODE2_MCP_MAX_OUTPUT_BYTES";

/// Minimum output bound (Swift `MCPOutputBudget.limit` clamps to `max(64, ..)`).
const MCP_OUTPUT_MIN_BYTES: usize = 64;

/// Maximum output bound (Swift `MCPOutputBudget.limit` clamps to `min(1_000_000, ..)`).
const MCP_OUTPUT_MAX_BYTES: usize = 1_000_000;

/// Process-side cap on a single stdio line (W4): the prompt budget above
/// bounds what reaches the model, but buffering was unbounded — a hostile
/// server's single multi-gigabyte line could OOM the harness before the
/// budget ever saw it. Oversized lines are dropped, never dispatched.
pub const MCP_MAX_LINE_BYTES: usize = 1_048_576;

/// Process-side cap on an HTTP response body (W4), same rationale.
pub const MCP_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// At most this many MCP servers may be configured
/// (Swift `EnginePreferences.maxServers = 50`).
pub const MAX_MCP_SERVERS: usize = 50;

/// At most this many args per stdio MCP server
/// (Swift `EnginePreferences.apply` rejects `args.count > 64`).
pub const MAX_MCP_ARGS: usize = 64;

// ───────────────────────────── errors ─────────────────────────────

/// Ported from `MCPClientError` + `MCPHttpError`. Display strings match the
/// Swift `errorDescription` values so surfaced messages read the same.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum McpError {
    /// Swift `.notConnected` — "MCP client is not connected".
    #[error("MCP client is not connected")]
    NotConnected,
    /// Swift `.processLaunchFailed` — "Failed to launch MCP bridge: {0}".
    #[error("Failed to launch MCP bridge: {0}")]
    ProcessLaunchFailed(String),
    /// Swift `.processExited` — "MCP bridge process exited (code {0})".
    #[error("MCP bridge process exited (code {0})")]
    ProcessExited(i32),
    /// Swift `.invalidResponse` — "Invalid MCP response: {0}".
    #[error("Invalid MCP response: {0}")]
    InvalidResponse(String),
    /// Swift `.serverError` — the message surfaces verbatim.
    #[error("{message}")]
    ServerError { code: i64, message: String },
    /// Swift `.timeout` — "MCP request timed out: {0}".
    #[error("MCP request timed out: {0}")]
    Timeout(String),
    /// Swift `.encodingFailed` — "Failed to encode MCP request".
    #[error("Failed to encode MCP request")]
    EncodingFailed,
    /// `MCPHttpError.invalidURL` — "Invalid MCP server URL: {0}".
    #[error("Invalid MCP server URL: {0}")]
    InvalidUrl(String),
    /// `MCPHttpError.httpStatus` — "HTTP {0}: {1}" (status + body snippet).
    #[error("HTTP {0}: {1}")]
    HttpStatus(u16, String),
    /// `MCPHttpError.noResponseBody` — kept for parity; the Swift clients
    /// define it, and the HTTP transport surfaces it when a 2xx has no body
    /// to parse.
    #[error("Server returned an empty response body")]
    NoResponseBody,
    /// `MCPHttpError.sseParseError` — "Failed to parse SSE stream: {0}".
    #[error("Failed to parse SSE stream: {0}")]
    SseParseError(String),
    /// `MCPHttpError.connectionFailed` — "MCP connection failed: {0}".
    #[error("MCP connection failed: {0}")]
    ConnectionFailed(String),
}

impl McpError {
    /// Swift maps `.serverError(code, message)` from a JSON-RPC `error`
    /// object; code defaults to `-1`, message to "Unknown MCP error".
    fn from_jsonrpc_error(error: &serde_json::Map<String, Value>) -> Self {
        Self::ServerError {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(-1),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Unknown MCP error")
                .to_string(),
        }
    }
}

// ───────────────────────────── config ─────────────────────────────

/// One configured MCP server. The seven protocol fields use the exact wire
/// shape of [`vibe_protocol::MCPServerSpec`] (`id`, `transport`, `command`,
/// `args`, `url`, `env`, `enabled`); the remaining optional fields mirror
/// Swift `MCPServerConfig`'s backward-compatible decode (decode-if-present
/// with the same defaults).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Stable identifier. Also the tool-name namespace prefix
    /// (Swift: `MCPServerConfig.id == name`).
    pub id: String,
    pub transport: vibe_protocol::MCPServerTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<vibe_protocol::NameValue>>,
    pub enabled: bool,
    /// Custom headers for HTTP/SSE requests (Swift `MCPServerConfig.headers`).
    /// An `Authorization` entry is ignored — the bearer-token path owns it
    /// (Swift `applyHeaders` skips it to match Grok Build's servers.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    /// Env var holding a bearer token (Swift `bearerTokenEnvVar`).
    #[serde(
        rename = "bearerTokenEnvVar",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub bearer_token_env_var: Option<String>,
    /// Seconds to wait for `initialize` (Swift default `30`).
    #[serde(rename = "startupTimeout", default = "default_startup_timeout")]
    pub startup_timeout: f64,
    /// Per-request tool-call timeout in seconds (Swift default `120`).
    #[serde(rename = "toolTimeout", default = "default_tool_timeout")]
    pub tool_timeout: f64,
    /// Per-tool timeout overrides in seconds (Swift `toolTimeouts`).
    #[serde(
        rename = "toolTimeouts",
        default,
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub tool_timeouts: HashMap<String, f64>,
    /// Optional OAuth configuration for this server (Swift
    /// `MCPServerConfig.oauth`). Only meaningful for HTTP/SSE servers —
    /// stdio servers don't make HTTP requests and have no use for OAuth.
    /// When present, the pool wires the HTTP/SSE client with the
    /// coordinator's token provider + 401 handler (see
    /// `MCPServerPool.connectHTTP` / `connectSSE`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<McpOAuthConfig>,
}

fn default_startup_timeout() -> f64 {
    DEFAULT_STARTUP_TIMEOUT_SECS
}

fn default_tool_timeout() -> f64 {
    DEFAULT_TOOL_TIMEOUT_SECS
}

impl From<vibe_protocol::MCPServerSpec> for McpServerConfig {
    fn from(spec: vibe_protocol::MCPServerSpec) -> Self {
        Self {
            id: spec.id,
            transport: spec.transport,
            command: spec.command,
            args: spec.args,
            url: spec.url,
            env: spec.env,
            enabled: spec.enabled,
            headers: None,
            bearer_token_env_var: None,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT_SECS,
            tool_timeout: DEFAULT_TOOL_TIMEOUT_SECS,
            tool_timeouts: HashMap::new(),
            oauth: None,
        }
    }
}

impl McpServerConfig {
    /// Resolve the timeout for one tool (Swift `toolTimeout(for:)`):
    /// per-tool override wins over the server-level scalar.
    pub fn tool_timeout_for(&self, tool: &str) -> f64 {
        if let Some(per) = self.tool_timeouts.get(tool) {
            return *per;
        }
        self.tool_timeout
    }
}

// ───────────────────────────── naming ─────────────────────────────

/// Validates an MCP tool name against the strictest cross-provider LLM
/// requirements (Swift `MCPToolNaming.validate`, pattern
/// `^[a-zA-Z_][a-zA-Z0-9_-]{0,63}$`). Returns `None` on success or the
/// error message.
pub fn validate_tool_name(name: &str) -> Option<String> {
    static PATTERN: &str = "^[a-zA-Z_][a-zA-Z0-9_-]{0,63}$";
    static REGEX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if name.is_empty() {
        return Some("tool name cannot be empty".into());
    }
    let regex = REGEX.get_or_init(|| regex::Regex::new(PATTERN).expect("static tool-name regex"));
    if !regex.is_match(name) {
        return Some(format!(
            "tool name '{name}' is invalid — must match {PATTERN} (start with letter/underscore, max 64 chars)"
        ));
    }
    None
}

/// Builds a namespaced tool name: `server__tool`
/// (Swift `MCPToolNaming.namespaced`).
pub fn namespaced_tool_name(server: &str, tool: &str) -> String {
    format!("{server}{MCP_TOOL_DELIMITER}{tool}")
}

/// True when `name` is a namespaced user-MCP tool (`server__tool`):
/// a non-empty server prefix and tool suffix around the **first** `__`
/// (Swift `ToolAuthorization.isMCPToolName`).
pub fn is_mcp_tool_name(name: &str) -> bool {
    match name.find(MCP_TOOL_DELIMITER) {
        Some(index) => index > 0 && index + MCP_TOOL_DELIMITER.len() < name.len(),
        None => false,
    }
}

/// Host-side server-name rule (Swift `EnginePreferences.isServerName`,
/// AgentCore's `^[a-zA-Z_][a-zA-Z0-9_-]{0,63}$`): 1–64 chars, starts with
/// a letter or underscore, then letters/digits/underscore/hyphen.
pub fn is_server_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    let count = name.chars().count();
    if !(1..=64).contains(&count) {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

// ───────────────────────────── discovered tools ─────────────────────────────

/// A discovered MCP tool, ready for the agent loop (Swift
/// `MCPDiscoveredTool`). `name` is the namespaced `server__tool` form.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    /// Namespaced name, e.g. "github__create_issue".
    pub name: String,
    /// Description from the server's `tools/list` response.
    pub description: String,
    /// JSON Schema for the tool's input parameters (`inputSchema`).
    pub input_schema: Value,
    /// Owning server id, for routing invocations.
    pub server: String,
}

impl McpTool {
    /// Convert the MCP `inputSchema` into the OpenAI-shaped `ToolSchema`
    /// the agent loop sends (Swift `MCPDiscoveredTool.toToolSchema`),
    /// keeping the namespaced tool name.
    pub fn to_tool_schema(&self) -> ToolSchema {
        let schema = self.input_schema.as_object();
        let properties = schema
            .and_then(|object| object.get("properties"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        // Swift: `inputSchema["required"] as? [String]` — string entries only.
        let raw_required: Vec<String> = schema
            .and_then(|object| object.get("required"))
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let mut props = serde_json::Map::new();
        for (key, raw) in &properties {
            let Some(prop) = raw.as_object() else {
                continue;
            };
            let property_type = map_json_schema_type(prop);
            let mut description = prop
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            // Surface nested object keys lightly (Swift does the same).
            if property_type == "object" {
                if let Some(nested) = prop.get("properties").and_then(Value::as_object) {
                    if !nested.is_empty() {
                        let keys = nested.keys().cloned().collect::<Vec<_>>().join(", ");
                        let note = format!("object keys: {keys}");
                        description = if description.is_empty() {
                            note
                        } else {
                            format!("{description} ({note})")
                        };
                    }
                }
            }
            let mut property = json!({
                "type": property_type,
                "description": description,
            });
            let enum_values: Vec<String> = prop
                .get("enum")
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if !enum_values.is_empty() {
                property["enum"] = json!(enum_values);
            }
            if let Some(items) = prop.get("items").and_then(Value::as_object) {
                property["items"] = json!({"type": map_json_schema_type(items)});
            }
            props.insert(key.clone(), property);
        }
        // Drop required entries whose properties failed to map.
        let required: Vec<String> = raw_required
            .into_iter()
            .filter(|name| props.contains_key(name))
            .collect();
        let description = if self.description.is_empty() {
            format!("MCP tool from server '{}'.", self.server)
        } else {
            self.description.clone()
        };
        ToolSchema {
            name: self.name.clone(),
            description,
            parameters: json!({
                "type": "object",
                "properties": props,
                "required": required,
            }),
        }
    }
}

/// Swift `MCPDiscoveredTool.mapJSONSchemaType`: scalar `type` string, then
/// a JSON-Schema union (`["string", "null"]`, preferring the first
/// non-null), defaulting to "string".
fn map_json_schema_type(prop: &serde_json::Map<String, Value>) -> String {
    if let Some(kind) = prop.get("type") {
        if let Some(scalar) = kind.as_str() {
            return normalize_json_schema_type(scalar);
        }
        // Swift `as? [String]` requires every element to be a string.
        if let Some(types) = kind.as_array() {
            let strings: Vec<&str> = types.iter().filter_map(Value::as_str).collect();
            if strings.len() == types.len() {
                let preferred = strings
                    .iter()
                    .find(|kind| **kind != "null")
                    .or_else(|| strings.first())
                    .copied()
                    .unwrap_or("string");
                return normalize_json_schema_type(preferred);
            }
        }
    }
    "string".into()
}

fn normalize_json_schema_type(kind: &str) -> String {
    match kind {
        "integer" | "number" | "boolean" | "array" | "object" => kind.to_string(),
        _ => "string".to_string(),
    }
}

// ───────────────────────────── output budget ─────────────────────────────

/// Resolves the MCP output bound: `VIBECODE2_MCP_MAX_OUTPUT_BYTES` when a
/// positive integer, else the default 65 536; clamped to `[64, 1_000_000]`
/// (Swift `MCPOutputBudget.limit`).
pub fn mcp_output_limit() -> usize {
    let raw = std::env::var(MCP_OUTPUT_BUDGET_ENV_VAR).ok();
    if let Some(value) = raw
        .as_deref()
        .filter(|text| !text.is_empty())
        .and_then(|text| text.parse::<i64>().ok())
        .filter(|value| *value > 0)
    {
        return MCP_OUTPUT_MIN_BYTES.max(MCP_OUTPUT_MAX_BYTES.min(value as usize));
    }
    MCP_OUTPUT_DEFAULT_MAX_BYTES
}

/// Deterministic, UTF-8-safe head+tail truncation (port of the sidecar's
/// `OutputBudget.trim`). Keeping both ends matters for tool output: the
/// useful failure usually sits near the end while headers live at the top.
/// The marker states exactly how many bytes were omitted.
pub fn trim_output(text: &str, max_bytes: usize) -> String {
    let limit = max_bytes;
    let data = text.as_bytes();
    if data.len() <= limit {
        return text.to_string();
    }

    let minimum_marker = "\n… [truncated]";
    if limit < minimum_marker.len() {
        return safe_prefix(data, limit);
    }
    let marker_budget_probe = format!(
        "\n… [output truncated: {} bytes omitted; showing head + tail] …\n",
        data.len()
    );
    if limit < minimum_marker.len() + 32 || marker_budget_probe.len() + 32 >= limit {
        // Compact marker that still states the omitted byte count.
        let mut reserve = 24usize;
        while reserve < limit {
            let head = safe_prefix(data, limit - reserve);
            let omitted = data.len().saturating_sub(head.len());
            let marker = format!("\n… [{omitted} B omitted]");
            if head.len() + marker.len() <= limit {
                return head + &marker;
            }
            reserve += 4;
        }
        let head_budget = limit.saturating_sub(minimum_marker.len());
        return safe_prefix(data, head_budget) + minimum_marker;
    }

    let available = limit - marker_budget_probe.len();
    let mut head_budget = ((available * 3) / 4).max(1);
    let mut tail_budget = available.saturating_sub(head_budget).max(1);
    for _ in 0..16 {
        let head = safe_prefix(data, head_budget);
        let tail = safe_suffix(data, tail_budget);
        let omitted = data
            .len()
            .saturating_sub(head.len())
            .saturating_sub(tail.len());
        let marker = format!(
            "\n… [output truncated: {omitted} bytes omitted; showing head {} B + tail {} B] …\n",
            head.len(),
            tail.len()
        );
        let combined_len = head.len() + marker.len() + tail.len();
        if combined_len <= limit {
            return head + &marker + &tail;
        }
        let over = combined_len - limit;
        if head.len() > 1 {
            head_budget = head_budget
                .saturating_sub(over)
                .min(head.len().saturating_sub(over));
        } else if tail.len() > 1 {
            tail_budget = tail_budget
                .saturating_sub(over)
                .min(tail.len().saturating_sub(over));
        } else {
            let combined = head + &marker + &tail;
            return combined.chars().take(limit).collect();
        }
    }
    // Last-resort hard cap if the marker itself was unexpectedly large.
    let fallback_marker = "… [truncated] …";
    let budget = limit.saturating_sub(fallback_marker.len());
    let fallback_tail = budget / 4;
    let fallback_head = budget - fallback_tail;
    safe_prefix(data, fallback_head) + fallback_marker + &safe_suffix(data, fallback_tail)
}

fn safe_prefix(data: &[u8], bytes: usize) -> String {
    if bytes == 0 || data.is_empty() {
        return String::new();
    }
    let mut count = bytes.min(data.len());
    while count > 0 {
        if let Ok(text) = std::str::from_utf8(&data[..count]) {
            return text.to_string();
        }
        count -= 1;
    }
    String::new()
}

fn safe_suffix(data: &[u8], bytes: usize) -> String {
    if bytes == 0 || data.is_empty() {
        return String::new();
    }
    let mut count = bytes.min(data.len());
    while count > 0 {
        if let Ok(text) = std::str::from_utf8(&data[data.len() - count..]) {
            return text.to_string();
        }
        count -= 1;
    }
    String::new()
}

fn trim_if_needed(text: &str, limit: usize) -> Option<String> {
    let trimmed = trim_output(text, limit);
    if trimmed == text {
        None
    } else {
        Some(trimmed)
    }
}

/// Bounds a JSON-RPC response object (`{"result": {..}}` or
/// `{"error": {..}}`) in place, trimming every text slot in the tool
/// result with the same head+tail elision used for shell output (port of
/// `MCPOutputBudget.boundToolResult` — returns true when something was
/// trimmed). Image and other binary blocks are left untouched.
pub fn bound_tool_result(object: &mut Value, max_bytes: usize) -> bool {
    let limit = MCP_OUTPUT_MIN_BYTES.max(max_bytes);
    let mut changed = false;

    if let Some(result) = object.get_mut("result").and_then(Value::as_object_mut) {
        if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
            let text_slots = count_text_slots(content);
            let per_text_limit = MCP_OUTPUT_MIN_BYTES.max(limit / text_slots.max(1));
            for item in content.iter_mut() {
                let Some(entry) = item.as_object_mut() else {
                    continue;
                };
                let mut item_changed = false;
                if let Some(text) = entry.get("text").and_then(Value::as_str) {
                    if let Some(trimmed) = trim_if_needed(text, per_text_limit) {
                        entry.insert("text".into(), Value::String(trimmed));
                        item_changed = true;
                    }
                }
                if let Some(resource) = entry.get_mut("resource").and_then(Value::as_object_mut) {
                    if let Some(text) = resource.get("text").and_then(Value::as_str) {
                        if let Some(trimmed) = trim_if_needed(text, per_text_limit) {
                            resource.insert("text".into(), Value::String(trimmed));
                            item_changed = true;
                        }
                    }
                }
                changed |= item_changed;
            }
        } else if let Some(text) = result.get("content").and_then(Value::as_str) {
            if let Some(trimmed) = trim_if_needed(text, limit) {
                result.insert("content".into(), Value::String(trimmed));
                changed = true;
            }
        }
    }

    if let Some(error) = object.get_mut("error").and_then(Value::as_object_mut) {
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            if let Some(trimmed) = trim_if_needed(message, limit) {
                error.insert("message".into(), Value::String(trimmed));
                changed = true;
            }
        }
    }
    changed
}

fn count_text_slots(content: &[Value]) -> usize {
    let mut count = 0;
    for item in content {
        let Some(entry) = item.as_object() else {
            continue;
        };
        if entry.get("text").map(Value::is_string).unwrap_or(false) {
            count += 1;
        }
        if let Some(resource) = entry.get("resource").and_then(Value::as_object) {
            if resource.get("text").map(Value::is_string).unwrap_or(false) {
                count += 1;
            }
        }
    }
    count
}

/// Extracts a display string from an MCP `tools/call` result payload
/// (port of `AgentLoop.mcpResultContent`): concatenate all text items in
/// the `content` array, summarize non-text ones, and fall back to
/// serializing the whole payload.
pub fn mcp_result_content(payload: &Value) -> String {
    if let Some(content) = payload.get("content").and_then(Value::as_array) {
        let texts: Vec<String> = content
            .iter()
            .filter_map(|item| {
                let kind = item.get("type").and_then(Value::as_str);
                if kind == Some("text") {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        return Some(text.to_string());
                    }
                }
                // Non-text content (images, etc.) — summarize so the model
                // knows something was returned.
                kind.map(|kind| format!("[{kind} content]"))
            })
            .collect();
        if !texts.is_empty() {
            return texts.join("\n");
        }
    }
    serde_json::to_string_pretty(payload).unwrap_or_else(|_| "[empty MCP response]".into())
}

// ───────────────────────────── JSON-RPC helpers ─────────────────────────────

fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {
            "name": CLIENT_NAME,
            "version": CLIENT_VERSION,
        },
    })
}

/// JSON-RPC 2.0 ids may be number or string; the stdio parser coerces
/// string echoes back to i64 so waiters still match (Swift `coerceID`).
fn coerce_id(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|float| float.fract() == 0.0)
                .map(|float| float as i64)
        }),
        Some(Value::String(text)) => text.parse().ok(),
        _ => None,
    }
}

/// Like [`coerce_id`] but truncates numeric values like Swift's NSNumber
/// fallback in `MCPSSEClient.jsonRPCID`.
fn json_rpc_id(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float as i64)),
        Some(Value::String(text)) => text.parse().ok(),
        _ => None,
    }
}

/// Parses one JSON-RPC line and routes it to `fulfill`
/// (Swift `MCPJSONRPCParser.parse` + `dispatchLine`). Lines that are not
/// JSON objects, or carry no usable id, are dropped silently — exactly
/// like the Swift parser returning `nil`.
fn dispatch_jsonrpc_line<F>(line: &str, fulfill: F)
where
    F: FnOnce(i64, Result<Value, McpError>),
{
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(line) else {
        return;
    };
    if let Some(error) = object.get("error").and_then(Value::as_object) {
        let Some(id) = coerce_id(object.get("id")) else {
            return;
        };
        fulfill(id, Err(McpError::from_jsonrpc_error(error)));
        return;
    }
    let Some(id) = coerce_id(object.get("id")) else {
        return;
    };
    match object.get("result").and_then(Value::as_object) {
        Some(result) => fulfill(id, Ok(Value::Object(result.clone()))),
        None => fulfill(
            id,
            Err(McpError::InvalidResponse(format!(
                "Missing result for id {id}"
            ))),
        ),
    }
}

/// Extracts the `result` object from a JSON-RPC response, mapping errors
/// (shared shape of the Swift clients' `extractResult` helpers; only the
/// missing-result message differs per call site).
fn extract_result(object: &Value, missing_result_message: &str) -> Result<Value, McpError> {
    if let Some(error) = object.get("error").and_then(Value::as_object) {
        return Err(McpError::from_jsonrpc_error(error));
    }
    match object.get("result").and_then(Value::as_object) {
        Some(result) => Ok(Value::Object(result.clone())),
        None => Err(McpError::InvalidResponse(missing_result_message.into())),
    }
}

/// SSE if the Content-Type is event-stream, or the body begins with an SSE
/// field (Swift `MCPHttpClient.looksLikeSSE`).
fn looks_like_sse(text: &str, content_type: Option<&str>) -> bool {
    if let Some(kind) = content_type.map(str::to_lowercase) {
        if kind.contains("text/event-stream") {
            return true;
        }
    }
    let trimmed = text.trim();
    trimmed.starts_with("data:")
        || trimmed.starts_with("event:")
        || trimmed.starts_with("id:")
        || trimmed.starts_with("retry:")
}

/// Parses an SSE-formatted response body from a Streamable HTTP POST
/// (Swift `MCPHttpClient.parseSSEResponse`): extract the JSON payload from
/// the `data:` lines of the block whose id matches, or the last block.
fn parse_sse_response(text: &str, expected_id: i64) -> Result<Value, McpError> {
    let mut current_data = String::new();
    let mut last_payload: Option<Value> = None;
    for line in text.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !current_data.is_empty() {
                if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&current_data) {
                    let value = Value::Object(object);
                    if value.get("id").and_then(Value::as_i64) == Some(expected_id) {
                        return extract_result(&value, "Missing 'result' in SSE response");
                    }
                    last_payload = Some(value);
                }
            }
            current_data.clear();
        } else if let Some(rest) = trimmed.strip_prefix("data:") {
            let content = rest.trim();
            if !current_data.is_empty() {
                current_data.push('\n');
            }
            current_data.push_str(content);
        }
        // `event:` and `id:` lines are ignored for single-request use.
    }
    // Handle the last event block (no trailing blank line).
    if !current_data.is_empty() {
        if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(&current_data) {
            return extract_result(&value, "Missing 'result' in SSE response");
        }
    }
    if let Some(payload) = last_payload {
        return extract_result(&payload, "Missing 'result' in SSE response");
    }
    Err(McpError::SseParseError(
        "No valid JSON found in SSE response".into(),
    ))
}

/// Parses an SSE body returned by a legacy-SSE POST (Swift
/// `MCPSSEClient.parseSSEResult`); differs from the HTTP variant by using
/// the coercing id match and its own error strings.
fn parse_sse_post_result(text: &str, expected_id: i64) -> Result<Value, McpError> {
    let mut current = String::new();
    let mut last: Option<Value> = None;
    for line in text.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !current.is_empty() {
                if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&current) {
                    let value = Value::Object(object);
                    if json_rpc_id(value.get("id")) == Some(expected_id) {
                        return extract_result(&value, "Missing 'result' in SSE message");
                    }
                    last = Some(value);
                }
            }
            current.clear();
        } else if let Some(rest) = trimmed.strip_prefix("data:") {
            let content = rest.trim();
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(content);
        }
    }
    if !current.is_empty() {
        if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(&current) {
            return extract_result(&value, "Missing 'result' in SSE message");
        }
    }
    if let Some(last) = last {
        return extract_result(&last, "Missing 'result' in SSE message");
    }
    Err(McpError::SseParseError(
        "No JSON-RPC result in POST SSE body".into(),
    ))
}

/// Resolves an `endpoint` event payload against the GET URL (Swift
/// `MCPSSEClient.resolveMessageURL`): absolute URLs pass through,
/// everything else resolves relative to the SSE URL.
fn resolve_message_url(endpoint: &str, sse_url: &reqwest::Url) -> Option<reqwest::Url> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(absolute) = reqwest::Url::parse(trimmed) {
        if absolute.host().is_some() {
            return Some(absolute);
        }
    }
    sse_url.join(trimmed).ok()
}

fn seconds(secs: f64) -> Duration {
    Duration::from_secs_f64(secs.max(0.0))
}

// ───────────────────────────── stdio client ─────────────────────────────

/// Shared per-connection state handed to the stdout reader task.
struct StdioSession {
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, McpError>>>>,
    connected: AtomicBool,
}

impl StdioSession {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(HashMap::new()),
            connected: AtomicBool::new(false),
        })
    }

    fn fulfill(&self, id: i64, result: Result<Value, McpError>) {
        if let Some(sender) = self.pending.lock().ok().and_then(|mut map| map.remove(&id)) {
            let _ = sender.send(result);
        }
    }

    fn fail_all(&self, error: McpError) {
        if let Ok(mut map) = self.pending.lock() {
            for (_, sender) in map.drain() {
                let _ = sender.send(Err(error.clone()));
            }
        }
    }
}

/// JSON-RPC 2.0 client over a subprocess stdio transport, ported from
/// `MCPStdioClient.swift`. Framing is newline-delimited JSON: each request
/// is one `serde_json` line ending in `\n`, and stdout is line-buffered
/// on `\n`. The child is killed when the client drops.
pub struct McpStdioClient {
    child: Option<Arc<Mutex<Child>>>,
    stdin: Option<Arc<tokio::sync::Mutex<ChildStdin>>>,
    session: Option<Arc<StdioSession>>,
    next_id: AtomicI64,
}

impl Default for McpStdioClient {
    fn default() -> Self {
        Self::new()
    }
}

impl McpStdioClient {
    pub fn new() -> Self {
        Self {
            child: None,
            stdin: None,
            session: None,
            next_id: AtomicI64::new(1),
        }
    }

    /// Spawn the executable and complete the MCP initialize handshake.
    ///
    /// `env` overrides are merged into the parent environment (keys
    /// present here overwrite, new keys are added) — Swift merges
    /// `ProcessInfo.environment` the same way.
    pub async fn connect(
        &mut self,
        executable: &Path,
        arguments: &[String],
        env: HashMap<String, String>,
    ) -> Result<(), McpError> {
        // Tear down any prior session first so EOF from the old process
        // cannot race the new handshake (Swift connect does the same).
        self.teardown(McpError::NotConnected);

        let mut command = Command::new(executable);
        command
            .args(arguments)
            .envs(env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            // Drain stderr to /dev/null so a chatty child cannot block on
            // an unread pipe mid-handshake (Swift: FileHandle.nullDevice).
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| McpError::ProcessLaunchFailed(error.to_string()))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::ProcessLaunchFailed("stdin was not piped".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::ProcessLaunchFailed("stdout was not piped".into()))?;

        let child = Arc::new(Mutex::new(child));
        let session = StdioSession::new();
        session.connected.store(true, Ordering::SeqCst);

        spawn_stdio_reader(stdout, Arc::clone(&session), Arc::clone(&child));

        self.child = Some(child);
        self.stdin = Some(Arc::new(tokio::sync::Mutex::new(stdin)));
        self.session = Some(session);

        // Brief yield so the child can open its end of the pipes before we
        // write initialize (Swift sleeps 30 ms to reduce cold-launch races).
        tokio::time::sleep(Duration::from_millis(30)).await;

        if !self.is_healthy() {
            let code = self.exit_code().unwrap_or(0);
            self.teardown(McpError::ProcessExited(code));
            return Err(McpError::ProcessExited(code));
        }

        if let Err(error) = self
            .request("initialize", initialize_params(), seconds(30.0))
            .await
        {
            self.teardown(error.clone());
            return Err(error);
        }
        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    /// Fails every pending request with `error`, kills the child, and
    /// drops the session (Swift `hardCloseHandles` / `teardownSession`).
    fn teardown(&mut self, error: McpError) {
        if let Some(session) = self.session.take() {
            session.connected.store(false, Ordering::SeqCst);
            session.fail_all(error);
        }
        self.stdin = None;
        if let Some(child) = self.child.take() {
            if let Ok(mut child) = child.lock() {
                let _ = child.start_kill();
            }
        }
    }
}

/// Pumps stdout lines into the pending map until EOF
/// (Swift `startReadLoop` + `handleProcessEnded`). The reader shares only
/// the session state, so dropping the client still kills the child.
fn spawn_stdio_reader(stdout: ChildStdout, session: Arc<StdioSession>, child: Arc<Mutex<Child>>) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut chunk = [0u8; 8192];
        loop {
            // Read one line, bounded (W4): once the line exceeds
            // MCP_MAX_LINE_BYTES, drain-and-discard until the newline so
            // a hostile server's single multi-gigabyte line cannot OOM
            // the harness. The oversized line is dropped, never
            // dispatched; the prompt budget below never saw it either.
            let mut buffer: Vec<u8> = Vec::new();
            let mut overflowed = false;
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if !overflowed {
                            if buffer.len() + read > MCP_MAX_LINE_BYTES {
                                overflowed = true;
                            } else {
                                buffer.extend_from_slice(&chunk[..read]);
                            }
                        }
                        if buffer.last() == Some(&b'\n')
                            || (overflowed && chunk[..read].contains(&b'\n'))
                        {
                            break;
                        }
                    }
                }
            }
            if buffer.is_empty() && !overflowed {
                break; // EOF
            }
            if overflowed {
                continue;
            }
            // A final chunk without the trailing newline is never
            // dispatched — Swift's line buffer discards it at EOF too.
            if buffer.last() != Some(&b'\n') {
                break;
            }
            buffer.pop();
            let Ok(line) = std::str::from_utf8(&buffer) else {
                continue;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let session = Arc::clone(&session);
            dispatch_jsonrpc_line(trimmed, move |id, result| {
                session.fulfill(id, result);
            });
        }
        // EOF: mirror Swift's handleProcessEnded — running children
        // report 0, exited ones their status.
        let code = match child.lock() {
            Ok(mut child) => match child.try_wait() {
                Ok(Some(status)) => exit_code(&status),
                _ => 0,
            },
            Err(_) => 0,
        };
        session.connected.store(false, Ordering::SeqCst);
        session.fail_all(McpError::ProcessExited(code));
    });
}

/// Request/notify side of the stdio client. (The read half lives in
/// `spawn_stdio_reader` above, mirroring Swift's split between the actor
/// methods and the stdout readability handler.)
impl McpStdioClient {
    /// Sends a JSON-RPC request and awaits its response, failing with
    /// `McpError::Timeout(method)` after `timeout` (Swift `request`).
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let (stdin, session) = self.io()?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        // Arm the response slot before the write so a fast reply can
        // never beat the registration (Swift has no suspension point
        // between write and registration; we make the same guarantee by
        // ordering instead).
        let receiver = Self::arm_pending(&session, id)?;
        // The stdio client always includes `params` (Swift builds the
        // payload with a params key unconditionally).
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload).map_err(|_| McpError::EncodingFailed)?;
        if let Err(error) = self.write_line(&stdin, line).await {
            if let Ok(mut map) = session.pending.lock() {
                map.remove(&id);
            }
            return Err(error);
        }

        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(McpError::NotConnected),
            Err(_) => {
                if let Ok(mut map) = session.pending.lock() {
                    map.remove(&id);
                }
                Err(McpError::Timeout(method.to_string()))
            }
        }
    }

    /// Sends a JSON-RPC notification (no id, no response expected).
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let (stdin, _session) = self.io()?;
        // The stdio client always includes `params` here too (Swift
        // `notify` builds the payload with a params key unconditionally).
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload).map_err(|_| McpError::EncodingFailed)?;
        self.write_line(&stdin, line).await
    }

    fn io(&self) -> Result<(Arc<tokio::sync::Mutex<ChildStdin>>, Arc<StdioSession>), McpError> {
        let session = self.session.clone().ok_or(McpError::NotConnected)?;
        let stdin = self.stdin.clone().ok_or(McpError::NotConnected)?;
        if !session.connected.load(Ordering::SeqCst) {
            return Err(McpError::NotConnected);
        }
        Ok((stdin, session))
    }

    /// Writes one newline-terminated JSON-RPC line. The pending map slot
    /// for the request id must already be armed before this is called, so
    /// a response that beats us back can never be missed (Swift closes the
    /// same race by registering the continuation without suspension).
    async fn write_line(
        &self,
        stdin: &Arc<tokio::sync::Mutex<ChildStdin>>,
        mut line: String,
    ) -> Result<(), McpError> {
        // Newline-delimited JSON framing (Swift `writePayload` appends
        // "\n" to every payload).
        line.push('\n');
        let mut stdin = stdin.lock().await;
        if let Err(error) = stdin.write_all(line.as_bytes()).await {
            // Swift propagates the raw FileHandle error here; the closest
            // honest mapping carries the OS message through.
            return Err(McpError::ConnectionFailed(error.to_string()));
        }
        Ok(())
    }

    /// Arms the pending-response slot for `id` so the reader can fulfill
    /// it, returning the receiver half.
    fn arm_pending(
        session: &Arc<StdioSession>,
        id: i64,
    ) -> Result<oneshot::Receiver<Result<Value, McpError>>, McpError> {
        let (sender, receiver) = oneshot::channel();
        session
            .pending
            .lock()
            .map_err(|_| McpError::NotConnected)?
            .insert(id, sender);
        Ok(receiver)
    }

    /// True while the subprocess is alive and connected (Swift `isHealthy`).
    pub fn is_healthy(&self) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        if !session.connected.load(Ordering::SeqCst) || self.stdin.is_none() {
            return false;
        }
        match self.child.as_ref().map(|child| child.lock()) {
            Some(Ok(mut child)) => matches!(child.try_wait(), Ok(None)),
            _ => false,
        }
    }

    fn exit_code(&self) -> Option<i32> {
        let mut child = self.child.as_ref()?.lock().ok()?;
        child.try_wait().ok()?.map(|status| exit_code(&status))
    }
}

impl Drop for McpStdioClient {
    fn drop(&mut self) {
        // Swift deinit cancels the read loop and terminates the process.
        self.teardown(McpError::NotConnected);
    }
}

fn exit_code(status: &std::process::ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            status.signal().unwrap_or(0)
        }
        #[cfg(not(unix))]
        {
            0
        }
    })
}

// ───────────────────────────── HTTP client (Streamable HTTP) ─────────────────────────────

#[derive(Default)]
struct HttpInner {
    base_url: Option<reqwest::Url>,
    connected: bool,
    next_id: i64,
    session_id: Option<String>,
    /// Backoff state for rapid connection failures (Swift `ThrottleState`).
    consecutive_rapid_deaths: u32,
}

struct OneRequest {
    payload: Option<Value>,
    status: Option<u16>,
    error_body: Option<String>,
}

/// MCP Streamable HTTP transport, ported from `MCPHttpClient.swift`: POST
/// JSON-RPC to the configured URL; responses are plain JSON or
/// SSE-formatted. One instance per configured HTTP server.
pub struct McpHttpClient {
    config: McpServerConfig,
    http: reqwest::Client,
    inner: Arc<Mutex<HttpInner>>,
    /// OAuth token provider (Swift `oauthTokenProvider`): returns a fresh
    /// (possibly just-refreshed) access token per request; `None` means
    /// no credentials are available and the request goes out without an
    /// `Authorization` header.
    oauth_token_provider: Option<McpOAuthTokenProvider>,
    /// Called once on HTTP 401 before the single retry so the coordinator
    /// can mark the access token expired and attempt a refresh
    /// (Swift `oauthOnUnauthorized`).
    oauth_on_unauthorized: Option<McpOAuthOnUnauthorized>,
}

impl McpHttpClient {
    pub fn new(config: McpServerConfig) -> Self {
        Self {
            config,
            http: reqwest::Client::new(),
            inner: Arc::new(Mutex::new(HttpInner {
                next_id: 1,
                ..HttpInner::default()
            })),
            oauth_token_provider: None,
            oauth_on_unauthorized: None,
        }
    }

    /// Set the OAuth token provider (Swift `setOAuthTokenProvider`). The
    /// provider wins over the static `bearerTokenEnvVar` path because it
    /// can refresh; set before `connect`.
    pub fn set_oauth_token_provider(&mut self, provider: McpOAuthTokenProvider) {
        self.oauth_token_provider = Some(provider);
    }

    /// Install the 401 handler (Swift `setOAuthOnUnauthorized`) —
    /// invalidate + refresh before the single retry.
    pub fn set_oauth_on_unauthorized(&mut self, handler: McpOAuthOnUnauthorized) {
        self.oauth_on_unauthorized = Some(handler);
    }

    /// Establish the MCP session via `initialize` + the
    /// `notifications/initialized` follow-up (Swift `connect`).
    pub async fn connect(&self) -> Result<(), McpError> {
        if self.config.transport != vibe_protocol::MCPServerTransport::Http
            || self.config.url.is_none()
        {
            return Err(McpError::ConnectionFailed(
                "Config is not a valid HTTP server".into(),
            ));
        }
        let raw = self.config.url.clone().unwrap_or_default();
        let url = reqwest::Url::parse(&raw).map_err(|_| McpError::InvalidUrl(raw.clone()))?;
        {
            let mut inner = self.inner.lock().expect("http state lock");
            inner.base_url = Some(url);
            inner.connected = false;
            inner.session_id = None;
        }
        self.request(
            "initialize",
            initialize_params(),
            seconds(self.config.startup_timeout),
        )
        .await?;
        // Swift: `try? await notify` — notification errors are swallowed.
        let _ = self.notify("notifications/initialized", json!({})).await;
        self.inner.lock().expect("http state lock").connected = true;
        Ok(())
    }

    pub fn disconnect(&self) {
        let mut inner = self.inner.lock().expect("http state lock");
        inner.connected = false;
        inner.base_url = None;
        inner.session_id = None;
        inner.consecutive_rapid_deaths = 0;
    }

    /// Sends a JSON-RPC request and awaits its response (Swift `request`).
    ///
    /// On 401 Unauthorized with an OAuth provider configured, the client
    /// calls the 401 handler once (invalidate → refresh) and retries the
    /// request exactly once (Swift's 401 → refresh → retry pattern). If
    /// the retry also fails, the *first* attempt's error surfaces.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let url = self
            .inner
            .lock()
            .expect("http state lock")
            .base_url
            .clone()
            .ok_or_else(|| McpError::ConnectionFailed("Not connected".into()))?;

        // First attempt.
        let result = self
            .send_one_request(&url, method, &params, timeout)
            .await?;
        if let Some(payload) = result.payload {
            return Ok(payload);
        }

        // If we got a 401 and have an OAuth provider, invalidate the access
        // token so the provider re-enters ensureAuthenticated → tryRefresh,
        // then retry once. A bare retry would re-send the same still-"valid"
        // token.
        if result.status == Some(401) && self.oauth_token_provider.is_some() {
            if let Some(handler) = self.oauth_on_unauthorized.clone() {
                handler().await;
            }
            let retry = self
                .send_one_request(&url, method, &params, timeout)
                .await?;
            if let Some(payload) = retry.payload {
                return Ok(payload);
            }
        }

        // Non-401 error, or 401 without OAuth, or failed retry — surface it.
        if let Some(status) = result.status {
            if !(200..=299).contains(&status) {
                return Err(McpError::HttpStatus(
                    status,
                    result.error_body.unwrap_or_else(|| "<empty>".into()),
                ));
            }
        }
        Err(McpError::ConnectionFailed(
            "Request failed with no response".into(),
        ))
    }

    /// Sends a single JSON-RPC request (Swift `sendOneRequest`): id
    /// allocation, header application, status split and body parsing.
    async fn send_one_request(
        &self,
        url: &reqwest::Url,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<OneRequest, McpError> {
        let id = {
            let mut inner = self.inner.lock().expect("http state lock");
            let id = inner.next_id;
            inner.next_id += 1;
            id
        };
        let mut payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        });
        if params
            .as_object()
            .map(|object| !object.is_empty())
            .unwrap_or(false)
        {
            payload["params"] = params.clone();
        }
        let body = serde_json::to_vec(&payload).map_err(|_| McpError::EncodingFailed)?;

        let mut request = self
            .http
            .post(url.clone())
            .timeout(timeout)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(body);
        request = self.apply_headers(request).await;

        let response = self.send_with_backoff(request).await?;
        let status = response.status().as_u16();

        if let Some(session_id) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
        {
            if !session_id.is_empty() {
                self.inner.lock().expect("http state lock").session_id =
                    Some(session_id.to_string());
            }
        }

        if (200..=299).contains(&status) {
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let bytes = response
                .bytes()
                .await
                .map_err(|error| McpError::ConnectionFailed(error.to_string()))?;
            let payload = parse_response_body(&bytes, id, content_type.as_deref())?;
            return Ok(OneRequest {
                payload: Some(payload),
                status: Some(status),
                error_body: None,
            });
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|error| McpError::ConnectionFailed(error.to_string()))?;
        let snippet = String::from_utf8(bytes.as_ref().to_vec())
            .map(|text| text.chars().take(200).collect())
            .unwrap_or_else(|_| "<binary>".into());
        Ok(OneRequest {
            payload: None,
            status: Some(status),
            error_body: Some(snippet),
        })
    }

    /// Sends a JSON-RPC notification (no id, no response expected). The
    /// response is discarded wholesale (Swift: `_ = try? await
    /// session.data(for: request)`).
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let url = self
            .inner
            .lock()
            .expect("http state lock")
            .base_url
            .clone()
            .ok_or_else(|| McpError::ConnectionFailed("Not connected".into()))?;
        let mut payload = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if params
            .as_object()
            .map(|object| !object.is_empty())
            .unwrap_or(false)
        {
            payload["params"] = params;
        }
        let body = serde_json::to_vec(&payload).map_err(|_| McpError::EncodingFailed)?;
        let mut request = self
            .http
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(body);
        request = self.apply_headers(request).await;
        // Fire-and-forget: neither transport errors nor the response body
        // surface, matching Swift's `try?` discard.
        let _ = request.send().await;
        Ok(())
    }

    /// Applies session id + configured headers + bearer token
    /// (Swift `applyHeaders`). Token resolution order:
    ///   1. OAuth token provider (if set) — the coordinator handles
    ///      proactive refresh;
    ///   2. `bearerTokenEnvVar` (legacy static env-var path).
    ///
    /// The OAuth provider wins because it can refresh; a user-configured
    /// `Authorization` header never overrides either (Grok Build parity).
    async fn apply_headers(&self, mut request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(session_id) = self
            .inner
            .lock()
            .expect("http state lock")
            .session_id
            .clone()
        {
            if !session_id.is_empty() {
                request = request.header("Mcp-Session-Id", session_id);
            }
        }
        if let Some(headers) = self.config.headers.as_ref() {
            for (key, value) in headers {
                if key.eq_ignore_ascii_case("authorization") {
                    continue;
                }
                request = request.header(key, value);
            }
        }
        if let Some(provider) = self.oauth_token_provider.clone() {
            if let Some(token) = provider().await {
                if !token.is_empty() {
                    return request.header("Authorization", format!("Bearer {token}"));
                }
            }
        }
        if let Some(env_var) = self.config.bearer_token_env_var.as_ref() {
            if let Ok(token) = std::env::var(env_var) {
                if !token.is_empty() {
                    request = request.header("Authorization", format!("Bearer {token}"));
                }
            }
        }
        request
    }

    /// Sends a request, tracking rapid connection failures: after more
    /// than two quick deaths, delay `0.5 * 2^(n-2)` capped at 30 s before
    /// surfacing the error (Swift `sendData`'s ThrottleState port).
    async fn send_with_backoff(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, McpError> {
        match request.send().await {
            Ok(response) => {
                self.inner
                    .lock()
                    .expect("http state lock")
                    .consecutive_rapid_deaths = 0;
                Ok(response)
            }
            Err(error) => {
                let deaths = {
                    let mut inner = self.inner.lock().expect("http state lock");
                    inner.consecutive_rapid_deaths += 1;
                    inner.consecutive_rapid_deaths
                };
                if deaths > 2 {
                    let delay = (0.5 * 2f64.powi(deaths as i32 - 2)).min(30.0);
                    tokio::time::sleep(seconds(delay)).await;
                }
                Err(McpError::ConnectionFailed(error.to_string()))
            }
        }
    }
}

/// Parses the HTTP response body: plain JSON or SSE
/// (Swift `MCPHttpClient.parseResponseBody`).
fn parse_response_body(
    data: &[u8],
    id: i64,
    content_type: Option<&str>,
) -> Result<Value, McpError> {
    let text = std::str::from_utf8(data)
        .map_err(|_| McpError::InvalidResponse("Response body is not valid UTF-8".into()))?;
    if looks_like_sse(text, content_type) {
        return parse_sse_response(text, id);
    }
    let json: Value = serde_json::from_slice(data)
        .map_err(|_| McpError::InvalidResponse("Response is not valid JSON".into()))?;
    if let Some(error) = json.get("error").and_then(Value::as_object) {
        return Err(McpError::from_jsonrpc_error(error));
    }
    match json.get("result").and_then(Value::as_object) {
        Some(result) => Ok(Value::Object(result.clone())),
        None => Err(McpError::InvalidResponse(
            "Missing 'result' in response".into(),
        )),
    }
}

// ───────────────────────────── legacy SSE client ─────────────────────────────

/// OAuth hooks carried by the legacy SSE transport (Swift
/// `MCPSSEClient.oauthTokenProvider` / `oauthOnUnauthorized`), threaded
/// into the GET stream and every POST.
#[derive(Clone, Default)]
struct SseAuth {
    token_provider: Option<McpOAuthTokenProvider>,
    on_unauthorized: Option<McpOAuthOnUnauthorized>,
}

/// State for one legacy SSE connection, shared with the GET stream task.
struct SseConnection {
    sse_url: reqwest::Url,
    message_url: Mutex<Option<reqwest::Url>>,
    next_id: AtomicI64,
    last_event_id: Mutex<Option<String>>,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, McpError>>>>,
    endpoint_tx: Mutex<Option<oneshot::Sender<Result<reqwest::Url, McpError>>>>,
}

impl SseConnection {
    fn new(sse_url: reqwest::Url) -> Arc<Self> {
        Arc::new(Self {
            sse_url,
            message_url: Mutex::new(None),
            next_id: AtomicI64::new(1),
            last_event_id: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            endpoint_tx: Mutex::new(None),
        })
    }

    fn fulfill(&self, id: i64, result: Result<Value, McpError>) {
        if let Some(sender) = self.pending.lock().ok().and_then(|mut map| map.remove(&id)) {
            let _ = sender.send(result);
        }
    }

    fn fail_all_pending(&self, error: McpError) {
        if let Ok(mut map) = self.pending.lock() {
            for (_, sender) in map.drain() {
                let _ = sender.send(Err(error.clone()));
            }
        }
    }

    fn note_endpoint(&self, url: reqwest::Url) {
        if let Ok(mut slot) = self.message_url.lock() {
            *slot = Some(url.clone());
        }
        if let Ok(mut slot) = self.endpoint_tx.lock() {
            if let Some(sender) = slot.take() {
                let _ = sender.send(Ok(url));
            }
        }
    }

    fn fail_endpoint_waiters(&self, error: McpError) {
        if let Ok(mut slot) = self.endpoint_tx.lock() {
            if let Some(sender) = slot.take() {
                let _ = sender.send(Err(error));
            }
        }
    }
}

/// Legacy MCP HTTP+SSE transport, ported from `MCPSSEClient.swift`:
/// GET the configured URL as `text/event-stream`, wait for the
/// `event: endpoint` block, POST JSON-RPC to that message URL, and read
/// replies as `event: message` blocks on the GET stream.
pub struct McpSseClient {
    config: McpServerConfig,
    http: reqwest::Client,
    stream: Mutex<Option<tokio::task::AbortHandle>>,
    conn: Mutex<Option<Arc<SseConnection>>>,
    oauth: SseAuth,
}

impl McpSseClient {
    pub fn new(config: McpServerConfig) -> Self {
        Self {
            config,
            http: reqwest::Client::new(),
            stream: Mutex::new(None),
            conn: Mutex::new(None),
            oauth: SseAuth::default(),
        }
    }

    /// Set the OAuth token provider (Swift `setOAuthTokenProvider`).
    pub fn set_oauth_token_provider(&mut self, provider: McpOAuthTokenProvider) {
        self.oauth.token_provider = Some(provider);
    }

    /// Install the 401 handler (Swift `setOAuthOnUnauthorized`).
    pub fn set_oauth_on_unauthorized(&mut self, handler: McpOAuthOnUnauthorized) {
        self.oauth.on_unauthorized = Some(handler);
    }

    pub async fn connect(&self) -> Result<(), McpError> {
        if self.config.transport != vibe_protocol::MCPServerTransport::Sse
            || self.config.url.is_none()
        {
            return Err(McpError::ConnectionFailed(
                "Config is not a valid SSE server".into(),
            ));
        }
        let raw = self.config.url.clone().unwrap_or_default();
        let url = reqwest::Url::parse(&raw).map_err(|_| McpError::InvalidUrl(raw.clone()))?;

        self.disconnect();
        let conn = SseConnection::new(url);
        {
            *self.conn.lock().expect("sse state lock") = Some(Arc::clone(&conn));
        }
        let handle = tokio::spawn(pump_stream(
            self.config.clone(),
            self.http.clone(),
            self.oauth.clone(),
            Arc::clone(&conn),
        ));
        *self.stream.lock().expect("sse state lock") = Some(handle.abort_handle());

        let timeout_secs = self.config.startup_timeout;
        let _endpoint = wait_for_endpoint(&conn, timeout_secs).await?;
        self.request("initialize", initialize_params(), timeout_secs)
            .await?;
        // Swift: `try? await notify` — notification errors are swallowed.
        let _ = self.notify("notifications/initialized", json!({})).await;
        Ok(())
    }

    pub fn disconnect(&self) {
        if let Some(handle) = self.stream.lock().expect("sse state lock").take() {
            handle.abort();
        }
        if let Some(conn) = self.conn.lock().expect("sse state lock").take() {
            conn.fail_endpoint_waiters(McpError::NotConnected);
            conn.fail_all_pending(McpError::NotConnected);
        }
    }

    /// Sends a JSON-RPC request: POSTs to the message URL and waits for
    /// the reply either in the POST body or on the GET stream
    /// (Swift `MCPSSEClient.request`).
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout_secs: f64,
    ) -> Result<Value, McpError> {
        let conn = self
            .conn
            .lock()
            .expect("sse state lock")
            .clone()
            .ok_or_else(|| McpError::ConnectionFailed("SSE endpoint event not received".into()))?;
        let post_url = conn
            .message_url
            .lock()
            .expect("sse state lock")
            .clone()
            .ok_or_else(|| McpError::ConnectionFailed("SSE endpoint event not received".into()))?;

        let id = conn.next_id.fetch_add(1, Ordering::SeqCst);
        // The SSE client always includes `params` (Swift builds the
        // payload with a params key unconditionally).
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let (sender, receiver) = oneshot::channel();
        if let Ok(mut map) = conn.pending.lock() {
            map.insert(id, sender);
        }

        // Timeout task (Swift registers a sleep task per pending request).
        let timeout_conn = Arc::clone(&conn);
        let timeout_method = method.to_string();
        let timeout_task = tokio::spawn(async move {
            tokio::time::sleep(seconds(timeout_secs.max(0.1))).await;
            if let Some(sender) = timeout_conn
                .pending
                .lock()
                .ok()
                .and_then(|mut map| map.remove(&id))
            {
                let _ = sender.send(Err(McpError::Timeout(timeout_method)));
            }
        });

        // POST task (Swift `postAndMaybeFulfill`).
        let post_conn = Arc::clone(&conn);
        let post_config = self.config.clone();
        let post_http = self.http.clone();
        let post_auth = self.oauth.clone();
        let post_task = tokio::spawn(async move {
            match post_json(
                &post_config,
                &post_http,
                &post_auth,
                &post_url,
                &payload,
                seconds(SSE_REQUEST_POST_TIMEOUT_SECS),
                Some(id),
            )
            .await
            {
                Ok(Some(payload)) => post_conn.fulfill(id, Ok(payload)),
                Ok(None) => {} // 202 / empty body: reply arrives on the GET stream.
                Err(error) => post_conn.fulfill(id, Err(error)),
            }
        });

        let result = match receiver.await {
            Ok(result) => result,
            Err(_) => Err(McpError::NotConnected),
        };
        timeout_task.abort();
        post_task.abort();
        result
    }

    /// Sends a JSON-RPC notification via the message URL.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let conn = self
            .conn
            .lock()
            .expect("sse state lock")
            .clone()
            .ok_or_else(|| McpError::ConnectionFailed("SSE endpoint event not received".into()))?;
        let post_url = conn
            .message_url
            .lock()
            .expect("sse state lock")
            .clone()
            .ok_or_else(|| McpError::ConnectionFailed("SSE endpoint event not received".into()))?;
        let mut payload = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if params
            .as_object()
            .map(|object| !object.is_empty())
            .unwrap_or(false)
        {
            payload["params"] = params;
        }
        post_json(
            &self.config,
            &self.http,
            &self.oauth,
            &post_url,
            &payload,
            seconds(SSE_NOTIFY_POST_TIMEOUT_SECS),
            None,
        )
        .await
        .map(|_| ())
    }
}

impl Drop for McpSseClient {
    fn drop(&mut self) {
        // Swift's actor tears the stream down on deinit; aborting the
        // pump task closes the long-lived GET connection.
        self.disconnect();
    }
}

/// Waits for the `endpoint` event (Swift `waitForEndpoint`).
async fn wait_for_endpoint(
    conn: &Arc<SseConnection>,
    timeout_secs: f64,
) -> Result<reqwest::Url, McpError> {
    if let Some(url) = conn.message_url.lock().expect("sse state lock").clone() {
        return Ok(url);
    }
    let (sender, receiver) = oneshot::channel();
    *conn.endpoint_tx.lock().expect("sse state lock") = Some(sender);
    let timeout_conn = Arc::clone(conn);
    let timeout_task = tokio::spawn(async move {
        tokio::time::sleep(seconds(timeout_secs.max(0.1))).await;
        timeout_conn.fail_endpoint_waiters(McpError::ConnectionFailed(
            "Timed out waiting for SSE endpoint event".into(),
        ));
    });
    let result = match receiver.await {
        Ok(result) => result,
        Err(_) => Err(McpError::NotConnected),
    };
    timeout_task.abort();
    result
}

/// The long-lived GET `text/event-stream` reader (Swift `pumpStream` +
/// `ingestSSELine` + `dispatchEvent`).
async fn pump_stream(
    config: McpServerConfig,
    http: reqwest::Client,
    auth: SseAuth,
    conn: Arc<SseConnection>,
) {
    let mut request = http
        .get(conn.sse_url.clone())
        .header("Accept", "text/event-stream")
        .header("Cache-Control", "no-cache");
    if let Some(last_id) = conn.last_event_id.lock().expect("sse state lock").clone() {
        if !last_id.is_empty() {
            request = request.header("Last-Event-ID", last_id);
        }
    }
    request = apply_sse_headers(&config, &auth, request).await;

    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            let error = McpError::ConnectionFailed(error.to_string());
            conn.fail_endpoint_waiters(error.clone());
            conn.fail_all_pending(error);
            return;
        }
    };
    // Swift: on 401 with an OAuth provider, invalidate the access token
    // before failing the waiters — the stream itself is not retried; a
    // reconnect (or the POST path's retry) picks up the refreshed token.
    if response.status().as_u16() == 401 && auth.token_provider.is_some() {
        if let Some(handler) = auth.on_unauthorized.clone() {
            handler().await;
        }
    }
    if !response.status().is_success() {
        let error = McpError::HttpStatus(response.status().as_u16(), "SSE GET failed".into());
        conn.fail_endpoint_waiters(error.clone());
        conn.fail_all_pending(error);
        return;
    }

    // Parse `\n`-terminated lines ourselves.
    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    let mut state = SseBlock::default();
    let mut discarding = false;
    use futures_util::StreamExt;
    loop {
        match stream.next().await {
            Some(Ok(chunk)) => {
                // W4: bound the line buffer — a single multi-gigabyte SSE
                // line must not OOM the harness before the prompt budget
                // ever sees it. Once over the cap, drop the partial line
                // and drain until the next newline.
                if discarding {
                    if let Some(position) = chunk.iter().position(|byte| *byte == b'\n') {
                        discarding = false;
                        buffer.extend_from_slice(&chunk[position + 1..]);
                    }
                    continue;
                }
                buffer.extend_from_slice(&chunk);
                if buffer.len() > MCP_MAX_LINE_BYTES && !buffer.contains(&b'\n') {
                    buffer.clear();
                    discarding = true;
                    continue;
                }
                while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
                    let mut line_bytes = buffer.drain(..=position).collect::<Vec<u8>>();
                    if line_bytes.last() == Some(&b'\n') {
                        line_bytes.pop();
                    }
                    if line_bytes.last() == Some(&b'\r') {
                        line_bytes.pop();
                    }
                    let line = String::from_utf8(line_bytes).unwrap_or_default();
                    ingest_sse_line(&line, &mut state, &conn);
                }
            }
            Some(Err(error)) => {
                let error = McpError::ConnectionFailed(error.to_string());
                conn.fail_endpoint_waiters(error.clone());
                conn.fail_all_pending(error);
                return;
            }
            None => break,
        }
    }
    if !buffer.is_empty() {
        let mut line_bytes = std::mem::take(&mut buffer);
        if line_bytes.last() == Some(&b'\r') {
            line_bytes.pop();
        }
        let line = String::from_utf8(line_bytes).unwrap_or_default();
        ingest_sse_line(&line, &mut state, &conn);
        dispatch_sse_block(state, &conn);
    }
}

#[derive(Default)]
struct SseBlock {
    event: String,
    data: String,
    id: Option<String>,
}

fn ingest_sse_line(line: &str, state: &mut SseBlock, conn: &Arc<SseConnection>) {
    if line.is_empty() {
        dispatch_sse_block(std::mem::take(state), conn);
        return;
    }
    if let Some(rest) = line.strip_prefix(':') {
        let _ = rest; // SSE comment line.
    } else if let Some(rest) = line.strip_prefix("event:") {
        state.event = rest.trim().to_string();
    } else if let Some(rest) = line.strip_prefix("data:") {
        let content = rest.trim();
        if !state.data.is_empty() {
            state.data.push('\n');
        }
        state.data.push_str(content);
        // Endpoint is a single data line; don't depend on a trailing blank
        // line. Message-shaped data dispatches early as well.
        let endpoint_ready = state.event == "endpoint" && !state.data.is_empty();
        let message_ready = (state.event.is_empty() || state.event == "message")
            && state.data.starts_with('{')
            && state.data.ends_with('}');
        if endpoint_ready || message_ready {
            dispatch_sse_block(std::mem::take(state), conn);
        }
    } else if let Some(rest) = line.strip_prefix("id:") {
        state.id = Some(rest.trim().to_string());
    }
}

fn dispatch_sse_block(state: SseBlock, conn: &Arc<SseConnection>) {
    let SseBlock { event, data, id } = state;
    if let Some(event_id) = id.as_deref().filter(|id| !id.is_empty()) {
        *conn.last_event_id.lock().expect("sse state lock") = Some(event_id.to_string());
    }
    if data.is_empty() {
        return;
    }
    if event == "endpoint" {
        match resolve_message_url(&data, &conn.sse_url) {
            Some(url) => conn.note_endpoint(url),
            None => conn.fail_endpoint_waiters(McpError::SseParseError(format!(
                "Invalid endpoint event: {data}"
            ))),
        }
        return;
    }
    // Default event type is "message" when omitted.
    if event.is_empty() || event == "message" {
        if let Ok(value) = serde_json::from_str::<Value>(&data) {
            if let Some(id) = json_rpc_id(value.get("id")) {
                let result = extract_result(&value, "Missing 'result' in SSE message");
                conn.fulfill(id, result);
            }
        }
    }
}

/// Applies configured headers + bearer token to a legacy SSE request
/// (Swift `MCPSSEClient.applyHeaders`; no session id on this transport).
/// Token resolution order matches the HTTP client: OAuth provider first,
/// then the static env-var bearer.
async fn apply_sse_headers(
    config: &McpServerConfig,
    auth: &SseAuth,
    mut request: reqwest::RequestBuilder,
) -> reqwest::RequestBuilder {
    if let Some(headers) = config.headers.as_ref() {
        for (key, value) in headers {
            if key.eq_ignore_ascii_case("authorization") {
                continue;
            }
            request = request.header(key, value);
        }
    }
    if let Some(provider) = auth.token_provider.clone() {
        if let Some(token) = provider().await {
            if !token.is_empty() {
                return request.header("Authorization", format!("Bearer {token}"));
            }
        }
    }
    if let Some(env_var) = config.bearer_token_env_var.as_ref() {
        if let Ok(token) = std::env::var(env_var) {
            if !token.is_empty() {
                request = request.header("Authorization", format!("Bearer {token}"));
            }
        }
    }
    request
}

/// POST JSON-RPC for the legacy SSE transport (Swift `postJSON`). Returns
/// `Ok(Some(payload))` when the POST body itself is the JSON-RPC result;
/// 202 or an empty body means the reply arrives on the GET stream.
///
/// On 401 with an OAuth provider, invalidates the token (401 handler),
/// rebuilds the request — re-applying headers so the provider's refreshed
/// token travels — and retries once (Swift's `postJSON` 401 branch).
async fn post_json(
    config: &McpServerConfig,
    http: &reqwest::Client,
    auth: &SseAuth,
    url: &reqwest::Url,
    payload: &Value,
    timeout: Duration,
    expect_result_for_id: Option<i64>,
) -> Result<Option<Value>, McpError> {
    let body = serde_json::to_vec(payload).map_err(|_| McpError::EncodingFailed)?;
    let build_request = || async {
        let request = http
            .post(url.clone())
            .timeout(timeout)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(body.clone());
        apply_sse_headers(config, auth, request).await
    };

    let mut request = build_request().await;
    let mut response = request
        .send()
        .await
        .map_err(|error| McpError::ConnectionFailed(error.to_string()))?;
    let mut status = response.status().as_u16();

    if status == 401 && auth.token_provider.is_some() {
        if let Some(handler) = auth.on_unauthorized.clone() {
            handler().await;
        }
        // Rebuild so apply_sse_headers re-resolves the (refreshed) token.
        request = build_request().await;
        response = request
            .send()
            .await
            .map_err(|error| McpError::ConnectionFailed(error.to_string()))?;
        status = response.status().as_u16();
    }

    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    // W4: bound the response body at the process level — the prompt
    // budget below never sees a multi-gigabyte body if the read itself
    // is capped first.
    if response
        .content_length()
        .is_some_and(|length| length > MCP_MAX_BODY_BYTES as u64)
    {
        return Err(McpError::InvalidResponse(
            "Response body exceeds the 8 MiB cap".into(),
        ));
    }
    let mut body_bytes: Vec<u8> = Vec::new();
    {
        use futures_util::StreamExt;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| McpError::ConnectionFailed(error.to_string()))?;
            if body_bytes.len() + chunk.len() > MCP_MAX_BODY_BYTES {
                return Err(McpError::InvalidResponse(
                    "Response body exceeds the 8 MiB cap".into(),
                ));
            }
            body_bytes.extend_from_slice(&chunk);
        }
    }
    let bytes: &[u8] = &body_bytes;

    if status == 202 || bytes.is_empty() {
        return Ok(None);
    }
    if !(200..=299).contains(&status) {
        let snippet = String::from_utf8(bytes.as_ref().to_vec())
            .map(|text| text.chars().take(200).collect())
            .unwrap_or_else(|_| "<binary>".into());
        return Err(McpError::HttpStatus(status, snippet));
    }
    let Some(expected) = expect_result_for_id else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes.as_ref().to_vec())
        .map_err(|_| McpError::InvalidResponse("Response body is not valid UTF-8".into()))?;
    if looks_like_sse(&text, content_type.as_deref()) {
        // POST accidentally returned an SSE body — still try to extract.
        return parse_sse_post_result(&text, expected).map(Some);
    }
    let Ok(json) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(None);
    };
    if json_rpc_id(json.get("id")) == Some(expected)
        || json.get("result").is_some()
        || json.get("error").is_some()
    {
        return extract_result(&json, "Missing 'result' in SSE message").map(Some);
    }
    Ok(None)
}

// ───────────────────────────── pool ─────────────────────────────

enum McpClient {
    Stdio(McpStdioClient),
    Http(McpHttpClient),
    Sse(McpSseClient),
}

impl McpClient {
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        match self {
            Self::Stdio(client) => client.request(method, params, timeout).await,
            Self::Http(client) => client.request(method, params, timeout).await,
            Self::Sse(client) => {
                let secs = timeout.as_secs_f64();
                client.request(method, params, secs).await
            }
        }
    }
}

/// The result of one MCP `tools/call` after output bounding and content
/// extraction (composition of Swift's proxy bounding + `mcpResultContent`).
#[derive(Debug, Clone, PartialEq)]
pub struct McpCallResult {
    /// Extracted display string for the model.
    pub content: String,
    /// True when the server reported `isError: true` (Swift: `isErr`).
    pub is_error: bool,
}

/// Manages connections to all enabled MCP servers for one agent turn,
/// ported from `MCPServerPool.swift`. Connects to each enabled server in
/// parallel, discovers tools via `tools/list`, and exposes them as
/// namespaced `server__tool` entries. One server failing never blocks
/// the others; failures land in `connection_errors`.
pub struct McpPool {
    /// Enabled server configs (Swift filters `$0.enabled` in `init`).
    servers: Vec<McpServerConfig>,
    clients: HashMap<String, McpClient>,
    tools: Vec<McpTool>,
    connection_errors: HashMap<String, String>,
    max_output_bytes: usize,
    /// Policy gate for the `cua_driver` server, when one is connected —
    /// the in-process stand-in for the sidecar's `--cua-proxy` child
    /// (Swift `EnginePreferences.serverConfig` wrapped the cua server's
    /// argv; here the same interception runs inline in
    /// [`McpPool::call_result`]). See [`crate::cua`].
    cua_gate: Option<Arc<crate::cua::CuaGate>>,
}

impl McpPool {
    /// Connects to every enabled server in parallel and discovers tools.
    /// Each server connects independently — a failure on one doesn't
    /// block the others, and failures land in `connection_errors`
    /// (Swift `connectAll`).
    pub async fn connect(servers: Vec<McpServerConfig>) -> Self {
        Self::connect_with_oauth(servers, None).await
    }

    /// [`McpPool::connect`], wiring OAuth for servers that carry an
    /// [`McpOAuthConfig`]: the HTTP/SSE client gets the coordinator's
    /// token provider + 401 handler, and a non-interactive
    /// `ensure_authenticated` (refresh only, no browser) runs before
    /// connecting (Swift `MCPServerPool.connectHTTP` / `connectSSE`).
    pub async fn connect_with_oauth(
        servers: Vec<McpServerConfig>,
        oauth: Option<Arc<McpOAuthCoordinator>>,
    ) -> Self {
        Self::connect_with_cua(servers, oauth, None).await
    }

    /// [`McpPool::connect_with_oauth`], carrying the per-app computer-use
    /// policy for the `cua_driver` server (the in-process replacement for
    /// the `VIBECODE2_CUA_POLICY` / `VIBECODE2_CUA_AUDIT` env vars the
    /// Swift set on the proxy-wrapped server config).
    pub async fn connect_with_cua(
        servers: Vec<McpServerConfig>,
        oauth: Option<Arc<McpOAuthCoordinator>>,
        cua: Option<crate::cua::CuaPolicyConfig>,
    ) -> Self {
        let enabled: Vec<McpServerConfig> = servers
            .into_iter()
            .filter(|server| server.enabled)
            .collect();
        let max_output_bytes = mcp_output_limit();
        let cua_gate = build_cua_gate(&enabled, cua.as_ref());

        let futures = enabled
            .iter()
            .map(|server| connect_one(server, oauth.clone()));
        let results = futures_util::future::join_all(futures).await;

        let mut clients = HashMap::new();
        let mut tools = Vec::new();
        let mut connection_errors = HashMap::new();
        let mut connected = Vec::new();
        for (server, (client, discovered, error)) in enabled.iter().zip(results) {
            // Swift keeps a successfully connected client even when the
            // subsequent tools/list failed — the server stays callable.
            if let Some(client) = client {
                connected.push(server.clone());
                clients.insert(server.id.clone(), client);
            }
            tools.extend(discovered);
            if let Some(error) = error {
                connection_errors.insert(server.id.clone(), error);
            }
        }

        Self {
            servers: connected,
            clients,
            tools,
            connection_errors,
            max_output_bytes,
            cua_gate,
        }
    }

    /// OpenAI-shaped schemas for every discovered MCP tool
    /// (`server__tool` names).
    pub fn tools(&self) -> Vec<ToolSchema> {
        self.tools.iter().map(McpTool::to_tool_schema).collect()
    }

    /// Raw discovered tools, namespaced.
    pub fn discovered_tools(&self) -> &[McpTool] {
        &self.tools
    }

    /// Connection failures keyed by server id (empty when all connected).
    pub fn connection_errors(&self) -> &HashMap<String, String> {
        &self.connection_errors
    }

    /// Invokes a tool by its namespaced `server__tool` name, routing to
    /// the right server's client (Swift `invokeTool`).
    pub async fn invoke(
        &self,
        namespaced_name: &str,
        arguments: Value,
    ) -> Result<McpCallResult, McpError> {
        // Split on the FIRST `__` so `demo__foo__bar` routes to server
        // `demo`, tool `foo__bar` (Swift matches `isMCPToolName` here).
        let Some(index) = namespaced_name.find(MCP_TOOL_DELIMITER) else {
            return Err(McpError::InvalidResponse(format!(
                "Tool name '{namespaced_name}' is not namespaced"
            )));
        };
        let server = &namespaced_name[..index];
        let tool = &namespaced_name[index + MCP_TOOL_DELIMITER.len()..];
        if server.is_empty() || tool.is_empty() {
            return Err(McpError::InvalidResponse(format!(
                "Tool name '{namespaced_name}' has empty server or tool part"
            )));
        }
        self.call_result(server, tool, arguments).await
    }

    /// Invokes `tool` on `server_id` and returns the bounded, extracted
    /// tool output.
    pub async fn call(
        &self,
        server_id: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<String, McpError> {
        self.call_result(server_id, tool, arguments)
            .await
            .map(|result| result.content)
    }

    async fn call_result(
        &self,
        server_id: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<McpCallResult, McpError> {
        // Resolve the per-tool timeout from the server config (per-tool
        // map → server scalar), falling back to the Swift default 120 s
        // when the server config went missing.
        let timeout_secs = self
            .servers
            .iter()
            .find(|server| server.id == server_id)
            .map(|server| server.tool_timeout_for(tool))
            .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS);
        let Some(client) = self.clients.get(server_id) else {
            // Swift falls through stdio/http/sse lookups to `.notConnected`.
            return Err(McpError::NotConnected);
        };
        let mut params = json!({
            "name": tool,
            "arguments": arguments,
        });

        // CUA policy interception — the in-process port of the sidecar's
        // CuaProxy: the Swift re-exec'd a policy wrapper between AgentCore
        // and the cua server and piped JSON-RPC through it; the harness
        // owns the client, so the same decision runs inline here. A local
        // denial comes back as the proxy's `isError` result, not a
        // transport failure.
        let cua_signature = match self.cua_gate_for(server_id) {
            Some(gate) => match gate.process_call(tool, &mut params) {
                Ok(signature) => signature,
                Err(text) => return Ok(McpCallResult { content: text, is_error: true }),
            },
            // Unreachable through the connect paths (they always arm a
            // gate for the cua server); refuse rather than pass through.
            None if server_id == crate::cua::CUA_SERVER_ID => {
                return Ok(McpCallResult {
                    content: "cua_driver policy gate is not armed; the call was refused.".into(),
                    is_error: true,
                });
            }
            None => None,
        };

        let response = client
            .request("tools/call", params, seconds(timeout_secs))
            .await;
        let payload = match response {
            Ok(payload) => payload,
            Err(McpError::ServerError { code, message }) => {
                // The CUA repeat-failure guard tracks the failed outcome.
                if let Some(gate) = self.cua_gate_for(server_id) {
                    gate.observe_outcome(cua_signature.as_deref(), true, &message);
                }
                // The host proxy bounds oversized error messages too.
                let message = trim_output(&message, self.max_output_bytes);
                return Err(McpError::ServerError { code, message });
            }
            Err(error) => {
                if let Some(gate) = self.cua_gate_for(server_id) {
                    gate.observe_outcome(cua_signature.as_deref(), true, &error.to_string());
                }
                return Err(error);
            }
        };
        // Bound oversized tool output like the vibecode2-headless proxy
        // does (MCPOutputBudget.boundToolResult on the JSON-RPC object).
        let mut bounded = json!({ "result": payload });
        bound_tool_result(&mut bounded, self.max_output_bytes);
        let bounded = bounded.get("result").cloned().unwrap_or(Value::Null);
        let content = mcp_result_content(&bounded);
        let is_error = content.starts_with("MCP error:")
            || bounded
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        // Swift Tracker.observe: the tool-call outcome arms or clears the
        // repeat-failure guard (message = joined text, else the Swift's
        // "CUA tool call failed" fallback).
        if let Some(gate) = self.cua_gate_for(server_id) {
            let message = if content.trim().is_empty() {
                "CUA tool call failed".to_string()
            } else {
                content.clone()
            };
            gate.observe_outcome(cua_signature.as_deref(), is_error, &message);
        }
        Ok(McpCallResult { content, is_error })
    }

    /// The policy gate for `server_id`, when it is the cua server.
    fn cua_gate_for(&self, server_id: &str) -> Option<&Arc<crate::cua::CuaGate>> {
        if server_id == crate::cua::CUA_SERVER_ID {
            self.cua_gate.as_ref()
        } else {
            None
        }
    }

    /// Tears down every connected client (Swift `disconnectAll`). Stdio
    /// children are killed; HTTP/SSE connections drop with their clients.
    pub fn disconnect(&mut self) {
        self.clients.clear();
        self.tools.clear();
    }
}

/// Arms the cua policy gate when an enabled `cua_driver` server is being
/// connected (Swift `EnginePreferences.serverConfig` wraps exactly this
/// server id). `cua` carries the desk's validated policy + audit path;
/// without it the gate reproduces the Swift proxy's missing-env default
/// (`decodePolicy(nil)`: default allow, no rules, audit off) — a
/// `cua_driver` server is never left unenforced.
fn build_cua_gate(
    enabled: &[McpServerConfig],
    cua: Option<&crate::cua::CuaPolicyConfig>,
) -> Option<Arc<crate::cua::CuaGate>> {
    let server = enabled
        .iter()
        .find(|server| server.id == crate::cua::CUA_SERVER_ID)?;
    let gate = match cua {
        Some(config) => Arc::new(crate::cua::CuaGate::new(
            config.policy.clone(),
            Some(config.audit_path.clone()),
        )),
        None => Arc::new(crate::cua::CuaGate::new(
            vibe_protocol::ComputerUseSettings {
                default_app_access: vibe_protocol::ComputerUseAccess::Allow,
                apps: Vec::new(),
            },
            None,
        )),
    };
    // Swift CuaProxy.run logs the child command line as a "start" audit
    // record when the proxy launches (stdio only — that is the mode where
    // the Swift spawned a child).
    if server.transport == vibe_protocol::MCPServerTransport::Stdio {
        if let Some(command) = server
            .command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
        {
            let args = server.args.as_deref().unwrap_or(&[]).join(" ");
            gate.audit_event("_proxy", command, "start", &args);
        }
    }
    Some(gate)
}

/// Connects to one server and discovers its tools (Swift `connectOne` +
/// `connectStdio` / `connectHTTP` / `connectSSE`). Returns the live client
/// when the connection succeeded (even if `tools/list` later failed),
/// the discovered tools, and an optional connection error.
async fn connect_one(
    server: &McpServerConfig,
    oauth: Option<Arc<McpOAuthCoordinator>>,
) -> (Option<McpClient>, Vec<McpTool>, Option<String>) {
    match server.transport {
        vibe_protocol::MCPServerTransport::Stdio => {
            let Some(command) = server
                .command
                .as_deref()
                .map(str::trim)
                .filter(|command| !command.is_empty())
            else {
                return (
                    None,
                    Vec::new(),
                    Some("Missing or invalid command path".into()),
                );
            };
            let Some(executable) = resolve_executable(command) else {
                return (
                    None,
                    Vec::new(),
                    Some(format!("Missing or invalid command path: {command}")),
                );
            };
            let env: HashMap<String, String> = server
                .env
                .as_deref()
                .map(|entries| {
                    entries
                        .iter()
                        .map(|entry| (entry.name.clone(), entry.value.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let mut client = McpStdioClient::new();
            if let Err(error) = client
                .connect(&executable, server.args.as_deref().unwrap_or(&[]), env)
                .await
            {
                return (
                    None,
                    Vec::new(),
                    Some(format!("stdio connect failed: {error}")),
                );
            }
            let client = McpClient::Stdio(client);
            let (discovered, error) = list_tools(&client, server).await;
            (Some(client), discovered, error)
        }
        vibe_protocol::MCPServerTransport::Http => {
            let mut client = McpHttpClient::new(server.clone());
            wire_http_oauth(&mut client, oauth.as_ref(), server).await;
            if let Err(error) = client.connect().await {
                return (
                    None,
                    Vec::new(),
                    Some(format!("HTTP connect failed: {error}")),
                );
            }
            let client = McpClient::Http(client);
            let (discovered, error) = list_tools(&client, server).await;
            (Some(client), discovered, error)
        }
        vibe_protocol::MCPServerTransport::Sse => {
            let mut client = McpSseClient::new(server.clone());
            wire_sse_oauth(&mut client, oauth.as_ref(), server).await;
            if let Err(error) = client.connect().await {
                return (
                    None,
                    Vec::new(),
                    Some(format!("SSE connect failed: {error}")),
                );
            }
            let client = McpClient::Sse(client);
            let (discovered, error) = list_tools(&client, server).await;
            (Some(client), discovered, error)
        }
    }
}

/// Wire a server's OAuth config into an HTTP client before connecting
/// (Swift `MCPServerPool.connectHTTP`): token provider + 401 handler,
/// then a non-interactive `ensure_authenticated` (refresh only —
/// `_ = try? await` in Swift; if it fails, the connect itself will 401
/// and the client's retry path handles it). The interactive (browser)
/// flow is never triggered at turn start — fail closed in non-interactive
/// mode, matching Grok Build.
async fn wire_http_oauth(
    client: &mut McpHttpClient,
    oauth: Option<&Arc<McpOAuthCoordinator>>,
    server: &McpServerConfig,
) {
    if let (Some(oauth), Some(config), Some(url)) =
        (oauth, server.oauth.as_ref(), server.url.as_deref())
    {
        client.set_oauth_token_provider(oauth.token_provider(&server.id, url, config.clone()));
        client.set_oauth_on_unauthorized(oauth.on_unauthorized(&server.id, url));
        let _ = oauth
            .ensure_authenticated(&server.id, url, config, false)
            .await;
    }
}

/// Mirror of [`wire_http_oauth`] for the legacy SSE client
/// (Swift `MCPServerPool.connectSSE`).
async fn wire_sse_oauth(
    client: &mut McpSseClient,
    oauth: Option<&Arc<McpOAuthCoordinator>>,
    server: &McpServerConfig,
) {
    if let (Some(oauth), Some(config), Some(url)) =
        (oauth, server.oauth.as_ref(), server.url.as_deref())
    {
        client.set_oauth_token_provider(oauth.token_provider(&server.id, url, config.clone()));
        client.set_oauth_on_unauthorized(oauth.on_unauthorized(&server.id, url));
        let _ = oauth
            .ensure_authenticated(&server.id, url, config, false)
            .await;
    }
}

/// Calls `tools/list` on a connected server and maps the results to
/// namespaced [`McpTool`]s (Swift `MCPServerPool.listTools`). Invalid and
/// unnamed tools are skipped; a server that lists tools but fails every
/// name check surfaces a connection error.
async fn list_tools(
    client: &McpClient,
    server: &McpServerConfig,
) -> (Vec<McpTool>, Option<String>) {
    let payload = match client
        .request("tools/list", json!({}), seconds(TOOLS_LIST_TIMEOUT_SECS))
        .await
    {
        Ok(payload) => payload,
        Err(error) => return (Vec::new(), Some(format!("tools/list failed: {error}"))),
    };
    let Some(tool_list) = payload.get("tools").and_then(Value::as_array) else {
        return (
            Vec::new(),
            Some(
                "tools/list returned no tools array (server connected but discovery failed)".into(),
            ),
        );
    };
    let mut mapped = Vec::new();
    let mut skipped = 0;
    for tool in tool_list {
        let Some(name) = tool.get("name").and_then(Value::as_str) else {
            skipped += 1;
            continue;
        };
        if validate_tool_name(name).is_some() {
            skipped += 1;
            continue;
        }
        mapped.push(McpTool {
            name: namespaced_tool_name(&server.id, name),
            description: tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            input_schema: tool.get("inputSchema").cloned().unwrap_or(json!({})),
            server: server.id.clone(),
        });
    }
    if mapped.is_empty() && !tool_list.is_empty() {
        return (
            Vec::new(),
            Some(format!(
                "tools/list returned {} tool(s) but none passed name validation",
                tool_list.len()
            )),
        );
    }
    let _ = skipped;
    (mapped, None)
}

/// Resolves a stdio `command` to an executable path (Swift
/// `MCPServerPool.resolveExecutableURL`): `~` expansion, absolute paths
/// pass through unverified, bare names search `PATH` then the common
/// locations `/usr/bin`, `/bin`, `/usr/local/bin`, `/opt/homebrew/bin`.
pub fn resolve_executable(command: &str) -> Option<PathBuf> {
    let expanded = if command == "~" {
        std::env::var("HOME").unwrap_or_else(|_| command.to_string())
    } else if let Some(rest) = command.strip_prefix("~/") {
        match std::env::var("HOME") {
            Ok(home) => format!("{home}/{rest}"),
            Err(_) => command.to_string(),
        }
    } else {
        command.to_string()
    };
    if expanded.starts_with('/') {
        return Some(PathBuf::from(expanded));
    }
    let path_env = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/local/bin".into());
    let mut dirs: Vec<PathBuf> = path_env
        .split(':')
        .filter(|part| !part.is_empty())
        .map(PathBuf::from)
        .collect();
    for extra in ["/usr/bin", "/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
        dirs.push(PathBuf::from(extra));
    }
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        if !seen.insert(dir.clone()) {
            continue;
        }
        let candidate = dir.join(&expanded);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

// ───────────────────────────── tests ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// Mock MCP stdio server: a small JSON-RPC loop over stdin/stdout,
    /// newline-delimited like a real stdio MCP server.
    const MOCK_MCP_SERVER_PY: &str = r#"
import json, os, sys, time

def send(obj):
    sys.stdout.write(json.dumps(obj))
    sys.stdout.write("\n")
    sys.stdout.flush()

TOOLS = [
    {"name": "echo", "description": "Echo text back",
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
    {"name": "big_output", "description": "Return a huge string",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "boom", "description": "Always fails",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "env_probe", "description": "Return an env var",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "slow", "description": "Sleeps before answering",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "iserr", "description": "Reports isError",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "huge_line", "description": "Emits a >1 MiB garbage line before answering",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "9bad", "description": "Invalid tool name",
     "inputSchema": {"type": "object", "properties": {}}},
]

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    mid = msg["id"]
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "serverInfo": {"name": "mock", "version": "1"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}})
    elif method == "tools/call":
        name = msg.get("params", {}).get("name", "")
        if name == "echo":
            text = msg.get("params", {}).get("arguments", {}).get("text", "")
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"content": [{"type": "text", "text": "echo: " + text}]}})
        elif name == "big_output":
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"content": [{"type": "text", "text": "A" * 200000}]}})
        elif name == "boom":
            send({"jsonrpc": "2.0", "id": mid,
                  "error": {"code": -32000, "message": "boom failed"}})
        elif name == "env_probe":
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"content": [{"type": "text",
                      "text": os.environ.get("MOCK_TEST_ENV_VALUE", "<unset>")}]}})
        elif name == "slow":
            time.sleep(30)
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"content": [{"type": "text", "text": "finally"}]}})
        elif name == "huge_line":
            # A single line far past the process-side cap: the reader must
            # drop it and still deliver the valid response below (W4).
            sys.stdout.write("X" * 1500000)
            sys.stdout.write("\n")
            sys.stdout.flush()
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"content": [{"type": "text", "text": "after-huge-line"}]}})
        elif name == "iserr":
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"content": [{"type": "text", "text": "tool-level failure"}],
                             "isError": True}})
        else:
            send({"jsonrpc": "2.0", "id": mid,
                  "error": {"code": -32602, "message": "Unknown tool: " + name}})
    else:
        send({"jsonrpc": "2.0", "id": mid,
              "error": {"code": -32601, "message": "Method not found: " + str(method)}})
"#;

    fn stdio_mock_config(dir: &tempfile::TempDir, enabled: bool) -> McpServerConfig {
        let script = dir.path().join("mock_mcp_server.py");
        std::fs::write(&script, MOCK_MCP_SERVER_PY).unwrap();
        McpServerConfig {
            id: "mock".into(),
            transport: vibe_protocol::MCPServerTransport::Stdio,
            command: Some("python3".into()),
            args: Some(vec![script.to_string_lossy().to_string()]),
            env: Some(vec![vibe_protocol::NameValue {
                name: "MOCK_TEST_ENV_VALUE".into(),
                value: "hello-from-config".into(),
            }]),
            url: None,
            enabled,
            headers: None,
            bearer_token_env_var: None,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT_SECS,
            tool_timeout: DEFAULT_TOOL_TIMEOUT_SECS,
            tool_timeouts: HashMap::new(),
            oauth: None,
        }
    }

    // ── naming / validation ──

    #[test]
    fn naming_rules_match_swift() {
        // Swift MCPToolNaming: valid names pass, invalid ones explain why.
        assert_eq!(validate_tool_name("echo"), None);
        assert_eq!(validate_tool_name("_private_tool"), None);
        assert_eq!(validate_tool_name(&"a".repeat(64)), None);
        assert!(validate_tool_name("").unwrap().contains("cannot be empty"));
        assert!(validate_tool_name("9bad").unwrap().contains("9bad"));
        assert!(validate_tool_name("has space").unwrap().contains("invalid"));
        assert!(validate_tool_name(&"a".repeat(65))
            .unwrap()
            .contains("invalid"));

        assert_eq!(
            namespaced_tool_name("github", "create_issue"),
            "github__create_issue"
        );

        // Swift isMCPToolName: non-empty parts around the FIRST `__`.
        assert!(is_mcp_tool_name("demo__foo__bar"));
        assert!(!is_mcp_tool_name("__leading"));
        assert!(!is_mcp_tool_name("trailing__"));
        assert!(!is_mcp_tool_name("nodelimiter"));
        assert!(!is_mcp_tool_name(""));

        // Swift EnginePreferences.isServerName.
        assert!(is_server_name("github"));
        assert!(is_server_name("_local"));
        assert!(is_server_name(&"a".repeat(64)));
        assert!(!is_server_name("9bad"));
        assert!(!is_server_name(""));
        assert!(!is_server_name("has space"));
        assert!(!is_server_name(&"a".repeat(65)));
    }

    // ── output budget ──

    #[test]
    fn output_trim_is_bounded_head_tail_and_marker() {
        // No-op under the limit.
        assert_eq!(trim_output("short", 100), "short");
        // Tiny limits fall back to a plain prefix.
        assert_eq!(trim_output("abcdefg", 3), "abc");
        // Head + tail elision with the omitted-byte marker.
        let text = format!("head{}tail", "x".repeat(10_000));
        let trimmed = trim_output(&text, 512);
        assert!(trimmed.len() <= 512, "trim must honor the byte cap");
        assert!(trimmed.starts_with("head"));
        assert!(trimmed.ends_with("tail"));
        assert!(trimmed.contains("bytes omitted; showing head"), "{trimmed}");
        // Compact marker path for mid-sized limits still states omissions.
        let compact = trim_output(&text, 60);
        assert!(compact.len() <= 60);
        assert!(compact.contains("B omitted]"));
    }

    #[test]
    fn output_budget_splits_limit_across_text_slots() {
        let long = "y".repeat(40_000);
        let mut object = json!({
            "result": {"content": [
                {"type": "text", "text": long.clone()},
                {"type": "text", "text": long.clone()},
            ]}
        });
        let limit = 65_536;
        assert!(bound_tool_result(&mut object, limit));
        let texts: Vec<&str> = object["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["text"].as_str().unwrap())
            .collect();
        // Two text slots → each is trimmed to ~limit/2, never the full limit.
        for text in &texts {
            assert!(text.len() <= limit / 2 + 64);
            assert!(text.contains("bytes omitted"));
        }
        // Untouched when already within budget.
        let mut small = json!({"result": {"content": [{"type": "text", "text": "ok"}]}});
        assert!(!bound_tool_result(&mut small, limit));
        // Error messages are bounded with the full limit.
        let mut error = json!({"error": {"code": -1, "message": "e".repeat(200_000)}});
        assert!(bound_tool_result(&mut error, limit));
        assert!(error["error"]["message"].as_str().unwrap().len() <= limit);
    }

    // ── stdio transport via the pool ──

    #[tokio::test]
    async fn stdio_pool_connect_lists_namespaced_tools() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let pool = McpPool::connect(vec![stdio_mock_config(&dir, true)]).await;
            assert!(
                pool.connection_errors().is_empty(),
                "unexpected errors: {:?}",
                pool.connection_errors()
            );
            let schemas = pool.tools();
            let names: Vec<&str> = schemas.iter().map(|s| s.name.as_str()).collect();
            for expected in [
                "mock__echo",
                "mock__big_output",
                "mock__boom",
                "mock__env_probe",
                "mock__slow",
                "mock__iserr",
            ] {
                assert!(names.contains(&expected), "missing {expected} in {names:?}");
            }
            // The invalid `9bad` name is skipped from discovery.
            assert!(!names.iter().any(|name| name.contains("9bad")));
            // Schemas carry the description and mapped JSON Schema shape.
            let echo = schemas.iter().find(|s| s.name == "mock__echo").unwrap();
            assert_eq!(echo.description, "Echo text back");
            assert_eq!(echo.parameters["properties"]["text"]["type"], "string");
            assert_eq!(echo.parameters["required"], json!(["text"]));
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_tools_call_roundtrip_and_env_overrides() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let pool = McpPool::connect(vec![stdio_mock_config(&dir, true)]).await;
            // Canned result from the mock server.
            let echoed = pool
                .call("mock", "echo", json!({"text": "round trip"}))
                .await
                .unwrap();
            assert_eq!(echoed, "echo: round trip");
            // Server env overrides reach the child process.
            let probed = pool.call("mock", "env_probe", json!({})).await.unwrap();
            assert_eq!(probed, "hello-from-config");
            // The invoke path splits `server__tool` on the first `__`.
            let result = pool
                .invoke("mock__echo", json!({"text": "namespaced"}))
                .await
                .unwrap();
            assert_eq!(result.content, "echo: namespaced");
            assert!(!result.is_error);
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_output_cap_enforced_on_oversized_result() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let pool = McpPool::connect(vec![stdio_mock_config(&dir, true)]).await;
            let content = pool.call("mock", "big_output", json!({})).await.unwrap();
            let limit = mcp_output_limit();
            assert!(
                content.len() <= limit,
                "capped content {} must stay under the {} byte budget",
                content.len(),
                limit
            );
            assert!(content.starts_with('A'));
            assert!(content.ends_with('A'));
            assert!(
                content.contains("bytes omitted"),
                "the marker must state the elision"
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_oversized_line_is_dropped_and_session_survives() {
        // W4: a single >1 MiB line must be dropped at the process level
        // (bounded buffer) without breaking the session — the next valid
        // response for the same request still fulfills.
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let pool = McpPool::connect(vec![stdio_mock_config(&dir, true)]).await;
            assert!(
                pool.connection_errors().is_empty(),
                "unexpected errors: {:?}",
                pool.connection_errors()
            );
            let content = pool.call("mock", "huge_line", json!({})).await.unwrap();
            assert_eq!(content, "after-huge-line");
            // The session is still usable after the oversized line.
            let echo = pool.call("mock", "echo", json!({"text": "still-alive"})).await.unwrap();
            assert_eq!(echo, "echo: still-alive");
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_jsonrpc_error_maps_to_server_error() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let pool = McpPool::connect(vec![stdio_mock_config(&dir, true)]).await;
            let error = pool.call("mock", "boom", json!({})).await.unwrap_err();
            assert_eq!(
                error,
                McpError::ServerError {
                    code: -32000,
                    message: "boom failed".into(),
                }
            );
            // The message surfaces verbatim (Swift .serverError display).
            assert_eq!(error.to_string(), "boom failed");
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_iserror_flag_propagates() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let pool = McpPool::connect(vec![stdio_mock_config(&dir, true)]).await;
            let result = pool.invoke("mock__iserr", json!({})).await.unwrap();
            assert_eq!(result.content, "tool-level failure");
            assert!(result.is_error, "isError: true must propagate");
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_timeout_maps_to_timeout_error() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let mut config = stdio_mock_config(&dir, true);
            // Per-tool override wins over the 120 s server scalar
            // (Swift toolTimeout(for:) precedence).
            config.tool_timeouts.insert("slow".into(), 1.0);
            let pool = McpPool::connect(vec![config]).await;
            let error = pool.call("mock", "slow", json!({})).await.unwrap_err();
            assert_eq!(error, McpError::Timeout("tools/call".into()));
        };
        tokio::time::timeout(Duration::from_secs(15), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn disabled_server_skipped_and_unknown_routing_errors() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let configs = vec![stdio_mock_config(&dir, true), {
                // Registered but disabled: never connected, no tools.
                let mut disabled = stdio_mock_config(&dir, false);
                disabled.id = "ghost".into();
                disabled
            }];
            let pool = McpPool::connect(configs).await;
            let names: Vec<String> = pool.tools().into_iter().map(|t| t.name).collect();
            assert!(!names.iter().any(|name| name.starts_with("ghost__")));
            assert!(!pool.connection_errors().contains_key("ghost"));

            // Unknown server → NotConnected (Swift falls through the
            // client lookups to .notConnected).
            let error = pool.call("ghost", "echo", json!({})).await.unwrap_err();
            assert_eq!(error, McpError::NotConnected);

            // Un-namespaced invoke is rejected with the Swift message.
            let error = pool.invoke("echo", json!({})).await.unwrap_err();
            assert_eq!(
                error,
                McpError::InvalidResponse("Tool name 'echo' is not namespaced".into())
            );

            // Unknown tool on a connected server → the server's own
            // JSON-RPC error maps through.
            let error = pool.call("mock", "nope", json!({})).await.unwrap_err();
            assert_eq!(
                error,
                McpError::ServerError {
                    code: -32602,
                    message: "Unknown tool: nope".into(),
                }
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_launch_failure_recorded_in_pool_errors() {
        let body = async {
            let mut config = stdio_mock_config(&tempfile::tempdir().unwrap(), true);
            config.command = Some("/nonexistent/vibecode3-mcp-mock-binary".into());
            let pool = McpPool::connect(vec![config]).await;
            let errors = pool.connection_errors();
            let message = errors.get("mock").expect("launch failure recorded");
            assert!(
                message.starts_with("stdio connect failed:"),
                "unexpected message: {message}"
            );
            assert!(pool.tools().is_empty());
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stdio_missing_command_recorded_without_launch() {
        let mut config = stdio_mock_config(&tempfile::tempdir().unwrap(), true);
        config.command = Some("   ".into());
        let pool = McpPool::connect(vec![config]).await;
        assert_eq!(
            pool.connection_errors().get("mock").map(String::as_str),
            Some("Missing or invalid command path")
        );
    }

    #[tokio::test]
    async fn stdio_child_killed_when_pool_drops() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let config = stdio_mock_config(&dir, true);
            let script = config.args.as_ref().unwrap()[0].clone();
            let mut client = McpStdioClient::new();
            client
                .connect(
                    &resolve_executable("python3").unwrap(),
                    &[script],
                    HashMap::new(),
                )
                .await
                .unwrap();
            assert!(client.is_healthy());
            let pid = client
                .child
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .id()
                .expect("child pid");
            drop(client);
            // The child must die (and be reaped by the reader/kill-on-drop)
            // once the client drops.
            let exited = tokio::time::timeout(Duration::from_secs(5), async {
                while process_alive(pid) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await;
            assert!(exited.is_ok(), "child must exit after the client drops");
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    /// `ps -p <pid>` probe: the process is gone once it no longer appears.
    fn process_alive(pid: u32) -> bool {
        std::process::Command::new("ps")
            .arg("-p")
            .arg(pid.to_string())
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    // ── HTTP transport (Streamable HTTP) ──

    type MockResponse = (u16, &'static str, String);

    async fn read_http_request(
        mut socket: TcpStream,
    ) -> Option<(TcpStream, String, String, HashMap<String, String>, Value)> {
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
        let request_line = lines.next()?;
        let mut parts = request_line.split(' ');
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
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
        let mut body_bytes = buffer[header_end + 4..].to_vec();
        while body_bytes.len() < content_length {
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                break;
            }
            body_bytes.extend_from_slice(&chunk[..read]);
        }
        body_bytes.truncate(content_length);
        let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
        Some((socket, method, path, headers, body))
    }

    async fn write_http_response(
        mut socket: TcpStream,
        status: u16,
        content_type: &str,
        body: &str,
    ) {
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

    fn mock_jsonrpc_response(body: &Value, result: Value) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": body.get("id").cloned().unwrap_or(json!(0)),
            "result": result,
        })
        .to_string()
    }

    /// Spawns a one-request-per-connection HTTP mock and returns its
    /// address plus every captured request (headers + parsed JSON body).
    async fn spawn_http_mock(
        handler: impl Fn(&Value) -> MockResponse + Send + 'static,
    ) -> (
        std::net::SocketAddr,
        Arc<Mutex<Vec<HashMap<String, String>>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_writer = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let Some((socket, method, path, headers, body)) = read_http_request(socket).await
                else {
                    continue;
                };
                let _ = (method, path);
                {
                    let mut seen = seen_writer.lock().unwrap();
                    seen.push(headers.clone());
                }
                let (status, content_type, response_body) = handler(&body);
                write_http_response(socket, status, content_type, &response_body).await;
            }
        });
        (addr, seen)
    }

    fn http_mock_config(addr: std::net::SocketAddr, token_env: Option<&str>) -> McpServerConfig {
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("X-Mock-Header".to_string(), "yes".to_string());
        McpServerConfig {
            id: "httpmock".into(),
            transport: vibe_protocol::MCPServerTransport::Http,
            command: None,
            args: None,
            url: Some(format!("http://{addr}/mcp")),
            env: None,
            enabled: true,
            headers: Some(headers),
            bearer_token_env_var: token_env.map(str::to_string),
            startup_timeout: DEFAULT_STARTUP_TIMEOUT_SECS,
            tool_timeout: DEFAULT_TOOL_TIMEOUT_SECS,
            tool_timeouts: HashMap::new(),
            oauth: None,
        }
    }

    fn http_mock_tools_result() -> Value {
        json!({
            "tools": [{
                "name": "echo",
                "description": "Echo over HTTP",
                "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
            }]
        })
    }

    #[tokio::test]
    async fn http_transport_sends_headers_and_parses_json_response() {
        std::env::set_var("VIBECODE3_TEST_MCP_TOKEN", "secret-token-abc");
        let body = async {
            let (addr, seen) = spawn_http_mock(|body| {
                let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => (
                        200,
                        "application/json",
                        mock_jsonrpc_response(
                            body,
                            json!({"protocolVersion": "2024-11-05", "capabilities": {}}),
                        ),
                    ),
                    "tools/list" => (
                        200,
                        "application/json",
                        mock_jsonrpc_response(body, http_mock_tools_result()),
                    ),
                    "tools/call" => (
                        200,
                        "application/json",
                        mock_jsonrpc_response(
                            body,
                            json!({"content": [{"type": "text", "text": "http says hi"}]}),
                        ),
                    ),
                    _ => (202, "application/json", String::new()),
                }
            })
            .await;
            let pool = McpPool::connect(vec![http_mock_config(
                addr,
                Some("VIBECODE3_TEST_MCP_TOKEN"),
            )])
            .await;
            assert!(
                pool.connection_errors().is_empty(),
                "unexpected errors: {:?}",
                pool.connection_errors()
            );
            let names: Vec<String> = pool.tools().into_iter().map(|t| t.name).collect();
            assert_eq!(names, vec!["httpmock__echo".to_string()]);

            let content = pool
                .call("httpmock", "echo", json!({"text": "hi"}))
                .await
                .unwrap();
            assert_eq!(content, "http says hi");

            // Verify the wire headers the client actually sent.
            let requests = seen.lock().unwrap().clone();
            let initialize = requests
                .iter()
                .find(|headers| headers.contains_key("authorization"))
                .expect("at least one authorized request");
            assert_eq!(
                initialize.get("authorization").map(String::as_str),
                Some("Bearer secret-token-abc")
            );
            assert_eq!(
                initialize.get("content-type").map(String::as_str),
                Some("application/json")
            );
            assert_eq!(
                initialize.get("accept").map(String::as_str),
                Some("application/json, text/event-stream")
            );
            assert_eq!(
                initialize.get("x-mock-header").map(String::as_str),
                Some("yes")
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
        std::env::remove_var("VIBECODE3_TEST_MCP_TOKEN");
    }

    #[tokio::test]
    async fn http_transport_parses_sse_response_body() {
        let body = async {
            let (addr, _seen) = spawn_http_mock(|request_body| {
                let method = request_body
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match method {
                    "initialize" => (
                        200,
                        "application/json",
                        mock_jsonrpc_response(request_body, json!({"capabilities": {}})),
                    ),
                    "tools/list" => (
                        200,
                        "application/json",
                        mock_jsonrpc_response(request_body, http_mock_tools_result()),
                    ),
                    // Streamable HTTP servers may answer a POST with an
                    // SSE body — the client must parse the data lines.
                    "tools/call" => {
                        let id = request_body.get("id").cloned().unwrap_or(json!(0));
                        let sse = format!(
                            "event: message\ndata: {}\n\n",
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {"content": [{"type": "text", "text": "sse says hi"}]},
                            })
                        );
                        (200, "text/event-stream", sse)
                    }
                    _ => (202, "application/json", String::new()),
                }
            })
            .await;
            let pool = McpPool::connect(vec![http_mock_config(addr, None)]).await;
            assert!(
                pool.connection_errors().is_empty(),
                "unexpected errors: {:?}",
                pool.connection_errors()
            );
            let content = pool.call("httpmock", "echo", json!({})).await.unwrap();
            assert_eq!(content, "sse says hi");
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_server_error_maps_to_http_status() {
        let body = async {
            let (addr, _seen) = spawn_http_mock(|request_body| {
                let method = request_body
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match method {
                    "initialize" => (
                        200,
                        "application/json",
                        mock_jsonrpc_response(request_body, json!({"capabilities": {}})),
                    ),
                    "tools/list" => (500, "text/plain", "internal explosion".to_string()),
                    _ => (202, "application/json", String::new()),
                }
            })
            .await;
            let pool = McpPool::connect(vec![http_mock_config(addr, None)]).await;
            let errors = pool.connection_errors();
            let message = errors.get("httpmock").expect("connect error recorded");
            assert!(
                message.contains("HTTP 500"),
                "unexpected message: {message}"
            );
            assert!(message.contains("internal explosion"));
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    // ── legacy SSE transport ──

    /// Mock legacy HTTP+SSE server: GET /sse opens the event stream and
    /// emits `event: endpoint`; POSTs to /messages answer 202 with the
    /// JSON-RPC reply written onto the GET stream.
    async fn spawn_sse_mock() -> (
        std::net::SocketAddr,
        Arc<Mutex<Vec<HashMap<String, String>>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_writer = Arc::clone(&seen);
        let stream_writer: Arc<tokio::sync::Mutex<Option<tokio::net::tcp::OwnedWriteHalf>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let Some((socket, method, path, headers, body)) = read_http_request(socket).await
                else {
                    continue;
                };
                {
                    let mut seen = seen_writer.lock().unwrap();
                    seen.push(headers.clone());
                }
                let _ = path;
                if method == "GET" {
                    let (read_half, mut write_half) = socket.into_split();
                    let head =
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
                    let _ = write_half.write_all(head.as_bytes()).await;
                    let _ = write_half
                        .write_all(b"event: endpoint\ndata: /messages\n\n")
                        .await;
                    *stream_writer.lock().await = Some(write_half);
                    tokio::spawn(async move {
                        let mut read_half = read_half;
                        let mut sink = [0u8; 512];
                        loop {
                            match read_half.read(&mut sink).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                    });
                    continue;
                }
                // POST /messages — answer on the GET stream.
                if let Some(id) = body.get("id").cloned() {
                    let result = match body.get("method").and_then(Value::as_str) {
                        Some("initialize") => json!({"capabilities": {}}),
                        Some("tools/list") => http_mock_tools_result(),
                        Some("tools/call") => json!({
                            "content": [{"type": "text", "text": "sse stream reply"}]
                        }),
                        _ => Value::Null,
                    };
                    let message = format!(
                        "event: message\ndata: {}\n\n",
                        json!({"jsonrpc": "2.0", "id": id, "result": result})
                    );
                    let mut slot = stream_writer.lock().await;
                    if let Some(writer) = slot.as_mut() {
                        let _ = writer.write_all(message.as_bytes()).await;
                    }
                }
                // Answer the POST itself with 202: the reply arrived above.
                write_http_response(socket, 202, "application/json", "").await;
            }
        });
        (addr, seen)
    }

    #[tokio::test]
    async fn legacy_sse_transport_endpoint_and_stream_replies() {
        let body = async {
            let (addr, seen) = spawn_sse_mock().await;
            let mut config = http_mock_config(addr, None);
            config.id = "legacy".into();
            config.transport = vibe_protocol::MCPServerTransport::Sse;
            config.url = Some(format!("http://{addr}/sse"));
            let pool = McpPool::connect(vec![config]).await;
            assert!(
                pool.connection_errors().is_empty(),
                "unexpected errors: {:?}",
                pool.connection_errors()
            );
            let names: Vec<String> = pool.tools().into_iter().map(|t| t.name).collect();
            assert_eq!(names, vec!["legacy__echo".to_string()]);

            let content = pool
                .call("legacy", "echo", json!({"text": "hi"}))
                .await
                .unwrap();
            assert_eq!(content, "sse stream reply");

            // The GET stream request carried the SSE accept headers.
            let requests = seen.lock().unwrap().clone();
            let get = requests
                .iter()
                .find(|headers| {
                    headers.get("accept").map(String::as_str) == Some("text/event-stream")
                })
                .expect("SSE GET request captured");
            assert_eq!(
                get.get("cache-control").map(String::as_str),
                Some("no-cache")
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    // ── OAuth 401 refresh + retry (Swift MCPHttpClient.request /
    //     MCPSSEClient.postJSON + MCPServerPool wiring) ──

    use crate::mcp_oauth::test_support::{parse_form_body, spawn_standard_token_mock};
    use crate::mcp_oauth::{McpOAuthCredential, McpTokenStore};

    fn now_secs() -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    /// Mock MCP HTTP server answering 401 unless the request carries the
    /// accepted bearer token (`None` = accept anything). Captures the
    /// headers of every JSON-RPC POST in order.
    async fn spawn_oauth_gated_http_mock(
        accepted_bearer: Option<&'static str>,
        always_401: bool,
    ) -> (
        std::net::SocketAddr,
        Arc<Mutex<Vec<HashMap<String, String>>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_writer = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let Some((socket, _method, _path, headers, body)) = read_http_request(socket).await
                else {
                    continue;
                };
                {
                    let mut seen = seen_writer.lock().unwrap();
                    seen.push(headers.clone());
                }
                let gate_ok = match accepted_bearer {
                    Some(bearer) => {
                        headers.get("authorization").map(String::as_str) == Some(bearer)
                    }
                    None => true,
                };
                if always_401 || !gate_ok {
                    write_http_response(socket, 401, "text/plain", "unauthorized").await;
                    continue;
                }
                let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                let (status, content_type, response_body) = match method {
                    "initialize" => (
                        200,
                        "application/json",
                        mock_jsonrpc_response(&body, json!({"capabilities": {}})),
                    ),
                    "tools/list" => (
                        200,
                        "application/json",
                        mock_jsonrpc_response(&body, http_mock_tools_result()),
                    ),
                    "tools/call" => (
                        200,
                        "application/json",
                        mock_jsonrpc_response(
                            &body,
                            json!({"content": [{"type": "text", "text": "oauth http reply"}]}),
                        ),
                    ),
                    _ => (202, "application/json", String::new()),
                };
                write_http_response(socket, status, content_type, &response_body).await;
            }
        });
        (addr, seen)
    }

    /// OAuth config for a mock MCP server whose token endpoint is the
    /// standard token mock.
    fn mock_oauth_config(token_addr: std::net::SocketAddr) -> crate::mcp_oauth::McpOAuthConfig {
        crate::mcp_oauth::McpOAuthConfig {
            client_id: "cid".into(),
            authorization_url: format!("http://{token_addr}/authorize"),
            token_url: format!("http://{token_addr}/token"),
            scopes: vec![],
            client_secret: None,
            callback_port: None,
        }
    }

    /// A still-valid credential (no proactive refresh) whose access token
    /// the mock MCP server rejects — the exact state that forces the 401
    /// → invalidate → refresh → retry path.
    fn seed_stale_live_credential(
        coordinator: &crate::mcp_oauth::McpOAuthCoordinator,
        server_url: &str,
    ) {
        let key = crate::mcp_oauth::McpOAuthCoordinator::token_key("httpmock", server_url);
        coordinator.token_store().save(
            &key,
            &McpOAuthCredential::new(
                "cid",
                "stale-access",
                Some("rt-1".into()),
                vec![],
                Some(now_secs() + 3600.0),
            ),
        ).unwrap();
    }

    #[tokio::test]
    async fn http_oauth_401_refreshes_once_and_retries_through_pool() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = std::sync::Arc::new(crate::mcp_oauth::McpOAuthCoordinator::new(
                McpTokenStore::default_path(dir.path()),
            ));
            let (mcp_addr, seen) =
                spawn_oauth_gated_http_mock(Some("Bearer refreshed-access"), false).await;
            let (token_addr, token_seen) = spawn_standard_token_mock().await;
            let server_url = format!("http://{mcp_addr}/mcp");
            let mut config = http_mock_config(mcp_addr, None);
            config.oauth = Some(mock_oauth_config(token_addr));
            seed_stale_live_credential(&coordinator, &server_url);

            let pool = McpPool::connect_with_oauth(vec![config], Some(coordinator.clone())).await;
            assert!(
                pool.connection_errors().is_empty(),
                "unexpected errors: {:?}",
                pool.connection_errors()
            );
            let names: Vec<String> = pool.tools().into_iter().map(|t| t.name).collect();
            assert_eq!(names, vec!["httpmock__echo".to_string()]);
            let content = pool
                .call("httpmock", "echo", json!({"text": "hi"}))
                .await
                .unwrap();
            assert_eq!(content, "oauth http reply");

            // Exactly ONE refresh happened (during the single 401 retry).
            let token_requests = token_seen.lock().unwrap();
            assert_eq!(token_requests.len(), 1);
            let params = parse_form_body(&token_requests[0].1);
            assert_eq!(params.get("grant_type").unwrap(), "refresh_token");
            assert_eq!(params.get("refresh_token").unwrap(), "rt-1");
            assert_eq!(params.get("client_id").unwrap(), "cid");

            // The wire: first request carried the stale token, everything
            // after the 401-retry carries the refreshed one.
            let requests = seen.lock().unwrap().clone();
            assert!(requests.len() >= 3, "{requests:?}");
            assert_eq!(
                requests[0].get("authorization").map(String::as_str),
                Some("Bearer stale-access")
            );
            assert_eq!(
                requests[1].get("authorization").map(String::as_str),
                Some("Bearer refreshed-access")
            );
            assert_eq!(
                requests[2].get("authorization").map(String::as_str),
                Some("Bearer refreshed-access")
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn http_oauth_401_fails_honestly_after_one_retry() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = std::sync::Arc::new(crate::mcp_oauth::McpOAuthCoordinator::new(
                McpTokenStore::default_path(dir.path()),
            ));
            // Server rejects EVERYTHING, including the refreshed token.
            let (mcp_addr, seen) = spawn_oauth_gated_http_mock(None, true).await;
            let (token_addr, token_seen) = spawn_standard_token_mock().await;
            let server_url = format!("http://{mcp_addr}/mcp");
            let mut config = http_mock_config(mcp_addr, None);
            config.oauth = Some(mock_oauth_config(token_addr));
            seed_stale_live_credential(&coordinator, &server_url);

            let pool = McpPool::connect_with_oauth(vec![config], Some(coordinator.clone())).await;
            let errors = pool.connection_errors();
            let message = errors.get("httpmock").expect("connect error recorded");
            assert!(
                message.contains("HTTP 401"),
                "first attempt's status must surface: {message}"
            );
            assert!(message.contains("unauthorized"));

            // One retry only: initialize + its single retry, nothing more.
            let requests = seen.lock().unwrap().len();
            assert_eq!(requests, 2, "original + exactly one retry");
            // Exactly one refresh for that request (the retried request's
            // provider call found the fresh token and did not refresh again).
            assert_eq!(token_seen.lock().unwrap().len(), 1);
            assert!(pool.tools().is_empty());
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    /// Mock legacy SSE server with per-request-type bearer gating: the GET
    /// stream and the message POSTs each accept only the required bearer
    /// (`None` = ungated). Captures GET headers and POST headers in order.
    #[allow(clippy::type_complexity)]
    async fn spawn_oauth_gated_sse_mock(
        get_requires: Option<&'static str>,
        post_requires: Option<&'static str>,
    ) -> (
        std::net::SocketAddr,
        Arc<Mutex<Vec<HashMap<String, String>>>>,
        Arc<Mutex<Vec<HashMap<String, String>>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gets: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
        let posts: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
        let gets_writer = Arc::clone(&gets);
        let posts_writer = Arc::clone(&posts);
        let stream_writer: Arc<tokio::sync::Mutex<Option<tokio::net::tcp::OwnedWriteHalf>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let Some((socket, method, _path, headers, body)) = read_http_request(socket).await
                else {
                    continue;
                };
                let authorized = |required: Option<&'static str>| match required {
                    Some(bearer) => headers.get("authorization").map(String::as_str) == Some(bearer),
                    None => true,
                };
                if method == "GET" {
                    gets_writer.lock().unwrap().push(headers.clone());
                    if !authorized(get_requires) {
                        write_http_response(socket, 401, "text/plain", "unauthorized").await;
                        continue;
                    }
                    let (read_half, mut write_half) = socket.into_split();
                    let head =
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
                    let _ = write_half.write_all(head.as_bytes()).await;
                    let _ = write_half
                        .write_all(b"event: endpoint\ndata: /messages\n\n")
                        .await;
                    *stream_writer.lock().await = Some(write_half);
                    tokio::spawn(async move {
                        let mut read_half = read_half;
                        let mut sink = [0u8; 512];
                        loop {
                            match read_half.read(&mut sink).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                    });
                    continue;
                }
                posts_writer.lock().unwrap().push(headers.clone());
                if !authorized(post_requires) {
                    write_http_response(socket, 401, "application/json", "").await;
                    continue;
                }
                if let Some(id) = body.get("id").cloned() {
                    let result = match body.get("method").and_then(Value::as_str) {
                        Some("initialize") => json!({"capabilities": {}}),
                        Some("tools/list") => http_mock_tools_result(),
                        Some("tools/call") => json!({
                            "content": [{"type": "text", "text": "sse oauth reply"}]
                        }),
                        _ => Value::Null,
                    };
                    let message = format!(
                        "event: message\ndata: {}\n\n",
                        json!({"jsonrpc": "2.0", "id": id, "result": result})
                    );
                    let mut slot = stream_writer.lock().await;
                    if let Some(writer) = slot.as_mut() {
                        let _ = writer.write_all(message.as_bytes()).await;
                    }
                }
                write_http_response(socket, 202, "application/json", "").await;
            }
        });
        (addr, gets, posts)
    }

    fn sse_oauth_config(addr: std::net::SocketAddr, token_addr: std::net::SocketAddr) -> McpServerConfig {
        let mut config = http_mock_config(addr, None);
        config.id = "httpmock".into();
        config.transport = vibe_protocol::MCPServerTransport::Sse;
        config.url = Some(format!("http://{addr}/sse"));
        config.oauth = Some(mock_oauth_config(token_addr));
        config
    }

    #[tokio::test]
    async fn sse_oauth_get_401_invalidates_then_fails_closed() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = std::sync::Arc::new(crate::mcp_oauth::McpOAuthCoordinator::new(
                McpTokenStore::default_path(dir.path()),
            ));
            // The GET stream demands the refreshed token; the seeded
            // credential only has the stale one.
            let (addr, _gets, _posts) =
                spawn_oauth_gated_sse_mock(Some("Bearer refreshed-access"), None).await;
            let (token_addr, token_seen) = spawn_standard_token_mock().await;
            let server_url = format!("http://{addr}/sse");
            let config = sse_oauth_config(addr, token_addr);
            seed_stale_live_credential(&coordinator, &server_url);

            let pool = McpPool::connect_with_oauth(vec![config], Some(coordinator.clone())).await;
            let errors = pool.connection_errors();
            let message = errors.get("httpmock").expect("connect error recorded");
            assert!(
                message.contains("HTTP 401") && message.contains("SSE GET failed"),
                "unexpected message: {message}"
            );

            // The GET path invalidates but never refreshes (Swift's
            // pumpStream calls the 401 handler, then fails the waiters).
            assert_eq!(token_seen.lock().unwrap().len(), 0);
            let key = crate::mcp_oauth::McpOAuthCoordinator::token_key("httpmock", &server_url);
            let cred = coordinator.token_store().load(&key).expect("credential kept");
            assert!(cred.is_expired(), "401 must invalidate the stored access token");
            assert!(pool.tools().is_empty());
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sse_oauth_post_401_refreshes_once_and_retries() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = std::sync::Arc::new(crate::mcp_oauth::McpOAuthCoordinator::new(
                McpTokenStore::default_path(dir.path()),
            ));
            // GET ungated; message POSTs demand the refreshed token.
            let (addr, _gets, posts) = spawn_oauth_gated_sse_mock(None, Some("Bearer refreshed-access")).await;
            let (token_addr, token_seen) = spawn_standard_token_mock().await;
            let server_url = format!("http://{addr}/sse");
            let config = sse_oauth_config(addr, token_addr);
            seed_stale_live_credential(&coordinator, &server_url);

            let pool = McpPool::connect_with_oauth(vec![config], Some(coordinator.clone())).await;
            assert!(
                pool.connection_errors().is_empty(),
                "unexpected errors: {:?}",
                pool.connection_errors()
            );
            let names: Vec<String> = pool.tools().into_iter().map(|t| t.name).collect();
            assert_eq!(names, vec!["httpmock__echo".to_string()]);
            let content = pool
                .call("httpmock", "echo", json!({"text": "hi"}))
                .await
                .unwrap();
            assert_eq!(content, "sse oauth reply");

            // Exactly one refresh, triggered by the initialize POST's 401.
            assert_eq!(token_seen.lock().unwrap().len(), 1);
            // First POST carried the stale token; the single retry and all
            // later POSTs carry the refreshed one.
            let posts = posts.lock().unwrap().clone();
            assert!(posts.len() >= 3, "{posts:?}");
            assert_eq!(
                posts[0].get("authorization").map(String::as_str),
                Some("Bearer stale-access")
            );
            assert_eq!(
                posts[1].get("authorization").map(String::as_str),
                Some("Bearer refreshed-access")
            );
            assert_eq!(
                posts[2].get("authorization").map(String::as_str),
                Some("Bearer refreshed-access")
            );
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    // ── pure helpers ──

    #[test]
    fn executable_resolution_matches_swift_paths() {
        // Absolute paths pass through unverified (Swift checks the prefix).
        assert_eq!(
            resolve_executable("/usr/local/bin/mcpbridge"),
            Some(PathBuf::from("/usr/local/bin/mcpbridge"))
        );
        // Bare names resolve through PATH (python3 exists on the test host).
        let python = resolve_executable("python3").expect("python3 on PATH");
        assert!(python.is_absolute());
        // Unknown bare commands do not resolve.
        assert_eq!(
            resolve_executable("vibecode3-no-such-mock-binary-xyz"),
            None
        );
    }

    #[test]
    fn config_wire_shape_matches_protocol_spec() {
        // The seven protocol fields decode from the MCPServerSpec wire
        // shape; Swift extras stay optional with Swift defaults.
        let spec: McpServerConfig = serde_json::from_value(json!({
            "id": "github",
            "transport": "http",
            "url": "https://mcp.example.com/sse",
            "enabled": true
        }))
        .unwrap();
        assert_eq!(spec.transport, vibe_protocol::MCPServerTransport::Http);
        assert_eq!(spec.startup_timeout, DEFAULT_STARTUP_TIMEOUT_SECS);
        assert_eq!(spec.tool_timeout, DEFAULT_TOOL_TIMEOUT_SECS);
        assert!(spec.tool_timeouts.is_empty());
        assert!(spec.bearer_token_env_var.is_none());

        // Round-trips through the protocol spec conversion.
        let protocol = vibe_protocol::MCPServerSpec {
            id: "mock".into(),
            transport: vibe_protocol::MCPServerTransport::Stdio,
            command: Some("python3".into()),
            args: Some(vec!["-u".into()]),
            url: None,
            env: Some(vec![vibe_protocol::NameValue {
                name: "K".into(),
                value: "V".into(),
            }]),
            enabled: true,
        };
        let converted = McpServerConfig::from(protocol);
        assert_eq!(converted.id, "mock");
        assert_eq!(converted.args.as_deref(), Some(&["-u".to_string()][..]));
        assert_eq!(converted.env.as_ref().unwrap()[0].name, "K");

        // Timeout precedence: per-tool map wins, server scalar otherwise.
        let mut config = converted;
        assert_eq!(config.tool_timeout_for("anything"), 120.0);
        config.tool_timeouts.insert("slow".into(), 1.0);
        assert_eq!(config.tool_timeout_for("slow"), 1.0);
        assert_eq!(config.tool_timeout_for("other"), 120.0);
    }

    #[test]
    fn sse_helpers_match_swift_semantics() {
        // looksLikeSSE: content-type wins, then body field prefixes.
        assert!(looks_like_sse("data: {}", Some("text/event-stream")));
        assert!(looks_like_sse("data: {}", None));
        assert!(looks_like_sse("event: message", None));
        assert!(!looks_like_sse(
            "{\"jsonrpc\":\"2.0\"}",
            Some("application/json")
        ));

        let base = reqwest::Url::parse("http://127.0.0.1:1/sse").unwrap();
        assert_eq!(
            resolve_message_url("/messages", &base),
            Some(reqwest::Url::parse("http://127.0.0.1:1/messages").unwrap())
        );
        assert_eq!(
            resolve_message_url("https://other.example/rpc", &base),
            Some(reqwest::Url::parse("https://other.example/rpc").unwrap())
        );
        assert_eq!(resolve_message_url("", &base), None);
        assert_eq!(resolve_message_url("   ", &base), None);

        // parse_sse_response prefers the block whose id matches.
        let text = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-1,\"message\":\"first\"}}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"second\"}]}}\n\n";
        let payload = parse_sse_response(text, 2).unwrap();
        assert_eq!(payload["content"][0]["text"], "second");
        let error = parse_sse_response(text, 1).unwrap_err();
        assert_eq!(
            error,
            McpError::ServerError {
                code: -1,
                message: "first".into()
            }
        );
    }

    // ── cua policy gate through the pool (Swift CuaProxy, in-process) ──

    /// Mock cua-driver stdio server: lists `apps`/`computer`/`browser`/
    /// `fail` tools and echoes the full `tools/call` params back as the
    /// result text, so tests can assert on what actually crossed the wire
    /// (including the injected `_meta`). `fail` reports isError.
    const CUA_MOCK_SERVER_PY: &str = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj))
    sys.stdout.write("\n")
    sys.stdout.flush()

TOOLS = [
    {"name": "apps", "description": "Select or launch an app",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "computer", "description": "Act on the selected app",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "browser", "description": "Target a browser",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "fail", "description": "Always fails",
     "inputSchema": {"type": "object", "properties": {}}},
]

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    mid = msg["id"]
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "serverInfo": {"name": "cua-mock", "version": "1"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}})
    elif method == "tools/call":
        name = msg.get("params", {}).get("name", "")
        if name == "fail":
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"content": [{"type": "text", "text": "cua exploded"}],
                             "isError": True}})
        else:
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"content": [{"type": "text",
                      "text": json.dumps(msg.get("params", {}))}]}})
    else:
        send({"jsonrpc": "2.0", "id": mid,
              "error": {"code": -32601, "message": "Method not found"}})
"#;

    fn cua_mock_config(dir: &tempfile::TempDir) -> McpServerConfig {
        let script = dir.path().join("cua_mock_server.py");
        std::fs::write(&script, CUA_MOCK_SERVER_PY).unwrap();
        McpServerConfig {
            id: crate::cua::CUA_SERVER_ID.into(),
            transport: vibe_protocol::MCPServerTransport::Stdio,
            command: Some("python3".into()),
            args: Some(vec![script.to_string_lossy().to_string()]),
            env: None,
            url: None,
            enabled: true,
            headers: None,
            bearer_token_env_var: None,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT_SECS,
            tool_timeout: DEFAULT_TOOL_TIMEOUT_SECS,
            tool_timeouts: HashMap::new(),
            oauth: None,
        }
    }

    fn cua_test_policy() -> vibe_protocol::ComputerUseSettings {
        vibe_protocol::ComputerUseSettings {
            default_app_access: vibe_protocol::ComputerUseAccess::Deny,
            apps: vec![vibe_protocol::ComputerUseAppRule {
                app: "Calculator".into(),
                access: vibe_protocol::ComputerUseAccess::Allow,
            }],
        }
    }

    #[tokio::test]
    async fn cua_pool_enforces_policy_audits_and_decorates_meta() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let audit = dir.path().join("engine").join("cua-audit.jsonl");
            let config = cua_mock_config(&dir);
            let pool = McpPool::connect_with_cua(
                vec![config],
                None,
                Some(crate::cua::CuaPolicyConfig {
                    policy: cua_test_policy(),
                    audit_path: audit.clone(),
                }),
            )
            .await;
            assert!(
                pool.connection_errors().is_empty(),
                "unexpected errors: {:?}",
                pool.connection_errors()
            );
            // The pool surfaces the namespaced cua tools.
            let names: Vec<String> = pool.tools().into_iter().map(|t| t.name).collect();
            assert!(names.contains(&"cua_driver__apps".to_string()));

            // Denied launch: decided locally, the mock never sees it.
            let denied = pool
                .invoke("cua_driver__apps", json!({"launch": "Safari"}))
                .await
                .unwrap();
            assert!(denied.is_error);
            assert!(
                denied.content.contains(
                    "Denied by VibeCode2 computer-use policy: Safari is not on the allow-list (default app access is deny)."
                ),
                "{}",
                denied.content
            );

            // Allowed launch: forwarded, and the mock echoes the params it
            // received — proving the Codex-style `_meta` decoration crossed
            // the wire exactly like the Swift proxy's.
            let allowed = pool
                .invoke("cua_driver__apps", json!({"launch": "Calculator", "focus": true}))
                .await
                .unwrap();
            assert!(!allowed.is_error);
            let echoed: Value = serde_json::from_str(&allowed.content).unwrap();
            assert_eq!(echoed["name"], "apps");
            assert_eq!(echoed["arguments"]["launch"], "Calculator");
            assert_eq!(echoed["_meta"]["vibecode2/computerUse"]["decision"], "allow");
            assert_eq!(echoed["_meta"]["vibecode2/computerUse"]["defaultAppAccess"], "deny");
            assert_eq!(echoed["_meta"]["vibecode2/computerUse"]["app"], "Calculator");
            assert_eq!(echoed["_meta"]["confirmation_policies"]["computer_use"], "allow");

            // With Calculator selected, computer actions follow the allow rule.
            let acted = pool.invoke("cua_driver__computer", json!({})).await.unwrap();
            assert!(!acted.is_error);

            // The audit JSONL has the proxy start record plus one record
            // per decision (every forwarded call audits too), in order,
            // in the Swift shape.
            let text = std::fs::read_to_string(&audit).unwrap();
            let records: Vec<Value> = text
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(records.len(), 4, "{text}");
            assert_eq!(records[0]["tool"], "_proxy");
            assert_eq!(records[0]["decision"], "start");
            assert_eq!(records[0]["app"], "python3");
            assert_eq!(
                records[0]["reason"],
                dir.path().join("cua_mock_server.py").to_string_lossy().to_string()
            );
            assert_eq!(records[1]["tool"], "apps");
            assert_eq!(records[1]["app"], "Safari");
            assert_eq!(records[1]["decision"], "deny");
            assert_eq!(records[2]["tool"], "apps");
            assert_eq!(records[2]["app"], "Calculator");
            assert_eq!(records[2]["decision"], "allow");
            assert_eq!(records[3]["tool"], "computer");
            assert_eq!(records[3]["app"], "Calculator");
            assert_eq!(records[3]["decision"], "allow");
            let keys: Vec<&str> = records[1]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(keys, ["app", "decision", "reason", "timestamp", "tool"]);
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cua_pool_refuses_identical_failed_retry() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let pool = McpPool::connect_with_cua(
                vec![cua_mock_config(&dir)],
                None,
                Some(crate::cua::CuaPolicyConfig {
                    policy: vibe_protocol::ComputerUseSettings {
                        default_app_access: vibe_protocol::ComputerUseAccess::Allow,
                        apps: Vec::new(),
                    },
                    audit_path: dir.path().join("cua-audit.jsonl"),
                }),
            )
            .await;
            // The mock reports isError for `fail`.
            let first = pool
                .invoke("cua_driver__fail", json!({"attempt": 1}))
                .await
                .unwrap();
            assert!(first.is_error);
            assert_eq!(first.content, "cua exploded");
            // The identical retry is refused locally with the last error.
            let retry = pool
                .invoke("cua_driver__fail", json!({"attempt": 1}))
                .await
                .unwrap();
            assert!(retry.is_error);
            assert!(
                retry.content.contains(
                    "Refusing to repeat the identical cua_driver `fail` call that just failed. Last error: cua exploded. Take a fresh observation or change the action instead."
                ),
                "{}",
                retry.content
            );
            // Changed arguments are forwarded again.
            let changed = pool
                .invoke("cua_driver__fail", json!({"attempt": 2}))
                .await
                .unwrap();
            assert_eq!(changed.content, "cua exploded");
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cua_pool_without_policy_config_defaults_to_allow() {
        // Swift decodePolicy(nil): default allow, empty rules, audit off.
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let pool = McpPool::connect(vec![cua_mock_config(&dir)]).await;
            assert!(
                pool.connection_errors().is_empty(),
                "unexpected errors: {:?}",
                pool.connection_errors()
            );
            let result = pool
                .invoke("cua_driver__computer", json!({}))
                .await
                .unwrap();
            assert!(!result.is_error, "{}", result.content);
            // No audit path configured: no audit file appears.
            assert!(!dir.path().join("cua-audit.jsonl").exists());
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }
}
