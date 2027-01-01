//! Hook dispatch — Rust port of AgentCore's `HookDispatcher.swift`.
//!
//! Source of truth (port semantics verbatim, do not invent):
//! * `Sources/AgentCore/Hooks/HookDispatcher.swift` — event names, config
//!   parsing, matcher grammar, the stdin envelope, timeout handling and the
//!   PreToolUse decision parsing.
//! * `Sources/AgentCore/Hooks/HookConfigStore.swift` — the nested
//!   `{ "hooks": { "<EventName>": [ { "matcher": …, "hooks": […] } ] } }`
//!   file format (with a sibling `disabledHooks` map of the same shape).
//! * `vibecode2-headless/EnginePreferences.swift` (`EngineHooks`) — the desk
//!   writes `<engineHome>/hooks.json` in that format with handler names
//!   prefixed `vibecode2:<id>`; the VibeCode3 desk uses `vibecode3:<id>`.
//!   Handler names are opaque to the dispatcher (Swift parity).
//!
//! # Command protocol (Swift parity)
//!
//! * Commands run via `/bin/zsh -c <command>` (AgentCore uses `/bin/sh -c`;
//!   the VibeCode3 harness runs every shell through `/bin/zsh`, so the port
//!   follows the harness convention instead of Swift's).
//! * stdin: JSON envelope `{ "tool_name", "hook_event_name", "phase",
//!   "payload", "arguments_summary", "result_summary", "cwd", … }` where
//!   `payload` is the serialized event payload (arguments JSON for
//!   PreToolUse, a 200-char result summary for PostToolUse, the prompt for
//!   UserPromptSubmit, the stop reason for Stop).
//! * env (Swift keys) `VIBECODER_PROJECT_DIR`, `CLAUDE_PROJECT_DIR`,
//!   `GROK_WORKSPACE_ROOT`, `VIBECODER_HOOK_EVENT`, `GROK_HOOK_EVENT`,
//!   `VIBECODER_HOOK_TOOL`, `VIBECODER_HOOK_NAME`, `GROK_HOOK_NAME` — plus
//!   `VIBECODE3_*` mirrors for VibeCode3-native hooks.
//! * exit 0 + no stdout JSON → allow (no decision).
//! * exit 2 → deny, stderr/stdout as reason.
//! * stdout JSON: `{"decision": "allow"|"deny"|"block", "reason": …}` or
//!   Claude-style `hookSpecificOutput.permissionDecision`
//!   (`allow|ask|deny`) and PreToolUse `updatedInput` /
//!   `updated_input` (object or JSON string, top-level or nested).
//! * Stop JSON: `{"continue": true, "additionalContext": …}`.
//! * spawn/timeout/parse failures fail open (allow) and are recorded in
//!   [`HookOutcome::errors`], never silently dropped.
//! * Per-hook timeout default 5s (AgentCore `defaultTimeoutSeconds`),
//!   clamped to a 0.5s minimum, kill on expiry.
//!
//! # Unported Swift behaviors (explicit, never silently faked)
//!
//! * **`appendLog` file logging** (`pre-tool.log`, `post-tool.log`,
//!   `lifecycle.log` under the hooks dir): not ported — this dispatcher
//!   must have no filesystem side effects. The equivalent log lines are
//!   surfaced in [`HookOutcome::summary`] for the engine to log.
//! * **Hooks-dir discovery and the project-hook opt-in policy**
//!   (`~/.vibecoder/hooks` etc., `allowProjectFileHooks`,
//!   `VIBECODER_ALLOW_PROJECT_HOOKS`, marker files): replaced by the
//!   engine-owned config path passed to [`HookDispatcher::load_config`].
//! * **`Tool(pattern)` rule-syntax matchers** (AgentCore
//!   `Safety/HookMatcher.swift` + `PermissionRuleMatch`, CC `Bash(git *)`
//!   grammar): detected per [`is_rule_syntax`], the group is skipped and the
//!   skip is recorded in [`HookOutcome::unported`]. Without this module a
//!   rule-syntax matcher is an invalid regex that never matches, so skipping
//!   matches observable Swift behavior while telling the truth about it.
//! * **Extra AgentCore events** (Notification, PermissionRequest,
//!   PostToolUseFailure, PostToolBatch, SessionEnd, StopFailure,
//!   SubagentStart/Stop, PreCompact, PostCompact): outside this port's
//!   event set. Their config keys are skipped, not errors, and noted in
//!   [`HookDispatcher::load_notes`].
//! * **PostToolUse / Stop call-site wiring** (AgentCore
//!   `decorateWithPostToolHooks` turning a post-deny into an error tool
//!   result, AgentLoop honoring Stop `continue` at most
//!   [`MAX_STOP_CONTINUATIONS`] times): those events are informational in
//!   this port — output is captured in [`HookOutcome`] and the engine
//!   decides. [`HookDispatcher::should_continue_after_stop`] ports the
//!   AgentLoop helper for when that wiring lands.
//! * **Timeout kill signal**: AgentCore sends SIGTERM and reaps for 1s; this
//!   port SIGKILLs (tokio `start_kill`) and reaps for 1s. AgentCore's
//!   cross-process `logLock` has no analogue because nothing is logged to
//!   disk here.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Default per-hook timeout in seconds (AgentCore `defaultTimeoutSeconds`).
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 5.0;
/// Minimum per-hook timeout (AgentCore clamps with `max(0.5, timeout)`).
pub const MIN_TIMEOUT_SECONDS: f64 = 0.5;
/// Exit code that means explicit deny (Claude/Grok convention).
pub const DENY_EXIT_CODE: i32 = 2;
/// Max stdout/stderr bytes retained per hook run (AgentCore `maxCaptureBytes`).
pub const MAX_CAPTURE_BYTES: usize = 64 * 1024;
/// AgentCore `maxStopContinuations`: the loop must honor Stop `continue` at
/// most this many times.
pub const MAX_STOP_CONTINUATIONS: u32 = 3;
/// Envelope `payload` / `arguments_summary` truncation (Swift `prefix(8_000)`).
const PAYLOAD_MAX_CHARS: usize = 8_000;
/// Stop envelope `reason` truncation (Swift `prefix(2_000)`).
const STOP_REASON_MAX_CHARS: usize = 2_000;
/// Default reason when a hook asks for approval without a message (AgentCore
/// `appliedPreToolDecision`).
const ASK_DEFAULT_REASON: &str = "Hook requested user approval before this tool can run.";

// ─────────────────────────────── events ───────────────────────────────

/// Hook lifecycle events. The serialization name is the PascalCase string
/// AgentCore uses for the hooks.json config key and the envelope's
/// `hook_event_name` (`"PreToolUse"`, `"SessionStart"`, …, matching
/// `EngineHooks.engineEvent`); the camelCase / snake_case aliases the Swift
/// parser accepts (`"preToolUse"`, `"pre_tool_use"`, `"pre"`, …) deserialize
/// to the same variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HookEvent {
    #[serde(
        rename = "SessionStart",
        alias = "sessionStart",
        alias = "session_start"
    )]
    SessionStart,
    #[serde(
        rename = "UserPromptSubmit",
        alias = "userPromptSubmit",
        alias = "user_prompt_submit",
        alias = "beforeSubmitPrompt"
    )]
    UserPromptSubmit,
    #[serde(
        rename = "PreToolUse",
        alias = "preToolUse",
        alias = "pre_tool_use",
        alias = "pre"
    )]
    PreToolUse,
    #[serde(
        rename = "PostToolUse",
        alias = "postToolUse",
        alias = "post_tool_use",
        alias = "post"
    )]
    PostToolUse,
    #[serde(rename = "Stop", alias = "stop")]
    Stop,
}

impl HookEvent {
    /// The AgentCore event-name constant (`HookDispatcher.eventPreToolUse` …).
    pub fn as_str(self) -> &'static str {
        match self {
            HookEvent::SessionStart => "SessionStart",
            HookEvent::UserPromptSubmit => "UserPromptSubmit",
            HookEvent::PreToolUse => "PreToolUse",
            HookEvent::PostToolUse => "PostToolUse",
            HookEvent::Stop => "Stop",
        }
    }

    /// Envelope `phase` label (AgentCore `phaseLabel`): pre / post for tool
    /// events, else the event name itself.
    fn phase_label(self) -> &'static str {
        match self {
            HookEvent::PreToolUse => "pre",
            HookEvent::PostToolUse => "post",
            other => other.as_str(),
        }
    }

    /// The log `phase` AgentCore uses for this event's lifecycle log.
    fn log_phase(self) -> &'static str {
        match self {
            HookEvent::PreToolUse => "pre",
            HookEvent::PostToolUse => "post",
            HookEvent::SessionStart => "session_start",
            HookEvent::UserPromptSubmit => "user_prompt_submit",
            HookEvent::Stop => "stop",
        }
    }

    /// Config key aliases, nested-map order (AgentCore `parseConfigJSON`,
    /// plus the `preToolUse`/`postToolUse` spellings the settings layer's
    /// `canonicalEventName` accepts).
    fn nested_keys(self) -> &'static [&'static str] {
        match self {
            HookEvent::PreToolUse => &["PreToolUse", "pre_tool_use", "pre", "preToolUse"],
            HookEvent::PostToolUse => &["PostToolUse", "post_tool_use", "post", "postToolUse"],
            HookEvent::SessionStart => &["SessionStart", "session_start", "sessionStart"],
            HookEvent::UserPromptSubmit => &[
                "UserPromptSubmit",
                "user_prompt_submit",
                "userPromptSubmit",
                "beforeSubmitPrompt",
            ],
            HookEvent::Stop => &["Stop", "stop"],
        }
    }

    /// Config key aliases, flat-root order (AgentCore `parseConfigJSON`).
    fn flat_keys(self) -> &'static [&'static str] {
        match self {
            HookEvent::PreToolUse => &["pre", "PreToolUse"],
            HookEvent::PostToolUse => &["post", "PostToolUse"],
            HookEvent::SessionStart => &["session_start", "SessionStart", "sessionStart"],
            HookEvent::UserPromptSubmit => &[
                "user_prompt_submit",
                "UserPromptSubmit",
                "userPromptSubmit",
                "beforeSubmitPrompt",
            ],
            HookEvent::Stop => &["stop", "Stop"],
        }
    }
}

// ─────────────────────────────── config ───────────────────────────────

/// One command hook (AgentCore `HookHandlerSpec`; `type` is always
/// `"command"` — non-command handlers are skipped at parse time).
#[derive(Debug, Clone, PartialEq)]
pub struct HookHandlerSpec {
    pub command: String,
    /// Timeout in seconds; defaults to [`DEFAULT_TIMEOUT_SECONDS`], clamped
    /// to [`MIN_TIMEOUT_SECONDS`].
    pub timeout_seconds: f64,
    /// Handler name; defaults to `command-<index>`. The desk marks its own
    /// entries `vibecode3:<id>` (Swift `vibecode2:<id>`); opaque here.
    pub name: String,
}

/// A matcher plus its handlers (AgentCore `HookMatcherGroup`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HookMatcherGroup {
    /// Tool-name matcher: empty/`*` = all, `a|b`/`a,b` = exact list, else
    /// unanchored regex. `None`/empty matches everything (Swift parity).
    pub matcher: Option<String>,
    pub handlers: Vec<HookHandlerSpec>,
}

/// Parsed hooks.json config for the ported event set. Entries under
/// `disabledHooks` parse into a separate config that is never dispatched
/// (AgentCore dispatches only the `hooks` map; the disabled map is host
/// read-back state, kept here so callers can inspect it).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HookConfig {
    pub pre: Vec<HookMatcherGroup>,
    pub post: Vec<HookMatcherGroup>,
    pub session_start: Vec<HookMatcherGroup>,
    pub user_prompt_submit: Vec<HookMatcherGroup>,
    pub stop: Vec<HookMatcherGroup>,
}

impl HookConfig {
    pub fn groups(&self, event: HookEvent) -> &[HookMatcherGroup] {
        match event {
            HookEvent::PreToolUse => &self.pre,
            HookEvent::PostToolUse => &self.post,
            HookEvent::SessionStart => &self.session_start,
            HookEvent::UserPromptSubmit => &self.user_prompt_submit,
            HookEvent::Stop => &self.stop,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.pre.is_empty()
            && self.post.is_empty()
            && self.session_start.is_empty()
            && self.user_prompt_submit.is_empty()
            && self.stop.is_empty()
    }
}

// ─────────────────────────────── results ───────────────────────────────

/// The typed decision the engine can act on. `Deny` and `Ask` both fail
/// closed at the tool gate (AgentCore `appliedPreToolDecision`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Allow,
    AllowWithMessage(String),
    Ask { reason: String },
    Deny { reason: String },
}

/// One executed hook command and everything it produced.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HookRun {
    pub hook_name: String,
    pub command: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    /// Spawn failure or timeout note (AgentCore `CommandRunResult.failed`);
    /// fail-open, recorded here rather than swallowed.
    pub failure: Option<String>,
    /// Either pipe exceeded the 64 KiB capture cap; the decision was read
    /// from truncated output (T10). Recorded distinctly so an allow
    /// produced past the cap is never indistinguishable from a clean one.
    pub cap_overflow: bool,
}

/// Result of dispatching one event.
///
/// `decision` is `Some` only for [`HookEvent::PreToolUse`] — the one event
/// with an engine-acted decision. PostToolUse / SessionStart /
/// UserPromptSubmit / Stop are informational: output is captured in `runs`
/// and `messages`, the log-worthy summary (the lines AgentCore would have
/// appended to its hook logs) is in `summary`, and no decision is made.
#[derive(Debug, Clone, PartialEq)]
pub struct HookOutcome {
    pub event: HookEvent,
    /// The string matchers ran against (tool name, `*`, or Stop reason).
    pub subject: String,
    pub decision: Option<HookDecision>,
    /// PreToolUse `updatedInput`/`updated_input` as JSON text (Swift
    /// `PreToolHookResult.updatedInputJSON`). Kept even on deny, matching
    /// `preToolDetailed`'s raw result; the applied decision drops it.
    pub updated_input_json: Option<String>,
    /// Merged `additionalContext`/`additional_context` from hook JSON.
    pub additional_context: Option<String>,
    /// Stop `continue` flag (informational; loop wiring is the engine's).
    pub stop_should_continue: bool,
    /// Non-blocking / informational hook messages.
    pub messages: Vec<String>,
    /// One record per executed hook command, in dispatch order.
    pub runs: Vec<HookRun>,
    /// Spawn/timeout failures (fail-open, AgentCore `command-fail` lines).
    pub errors: Vec<String>,
    /// Skipped-with-reason entries for unported Swift behavior.
    pub unported: Vec<String>,
    /// The lines AgentCore's `appendLog` would have written.
    pub summary: String,
}

impl HookOutcome {
    /// The reason a tool call must not run (`Deny` or `Ask`), if any.
    pub fn blocking_reason(&self) -> Option<&str> {
        match &self.decision {
            Some(HookDecision::Deny { reason }) | Some(HookDecision::Ask { reason }) => {
                Some(reason)
            }
            _ => None,
        }
    }

    pub fn is_denied(&self) -> bool {
        matches!(self.decision, Some(HookDecision::Deny { .. }))
    }

    pub fn ran_any(&self) -> bool {
        !self.runs.is_empty()
    }
}

// ─────────────────────────────── dispatcher ───────────────────────────────

/// File-based hook dispatcher. Immutable after construction (owned data
/// only), so `&self` dispatch is `Send + Sync` friendly with no locks.
#[derive(Debug, Clone)]
pub struct HookDispatcher {
    config: HookConfig,
    /// Entries under `disabledHooks` — parsed, never dispatched.
    disabled: HookConfig,
    /// Entries from a sibling `deny-tools.txt` (AgentCore deny layer 1).
    deny_tools: Vec<String>,
    config_path: Option<PathBuf>,
    /// Preferred hook cwd (worktree/project analog of AgentCore's
    /// `lifecycleCWD`); falls back to the config file's parent, then the
    /// process cwd.
    cwd: Option<PathBuf>,
    notes: Vec<String>,
}

impl Default for HookDispatcher {
    fn default() -> Self {
        Self::empty()
    }
}

impl HookDispatcher {
    /// An empty dispatcher: no hooks, everything allows.
    pub fn empty() -> Self {
        Self {
            config: HookConfig::default(),
            disabled: HookConfig::default(),
            deny_tools: Vec::new(),
            config_path: None,
            cwd: None,
            notes: Vec::new(),
        }
    }

    /// Build from a JSON value in the hooks.json format (unknown event keys
    /// are skipped, not errors). Invalid structure fails open to empty.
    pub fn from_value(value: Value) -> Self {
        let mut notes = Vec::new();
        let (config, disabled) = parse_config_root(&value, &mut notes);
        let mut dispatcher = Self::empty();
        dispatcher.config = config;
        dispatcher.disabled = disabled;
        dispatcher.notes = notes;
        dispatcher
    }

    /// Load from a hooks.json file. A missing file is an empty config (the
    /// engine owns the path and may not have written it yet); an unreadable
    /// or malformed file fails open to empty with a note in
    /// [`Self::load_notes`]. A sibling `deny-tools.txt` is loaded the way
    /// AgentCore reads one from its hooks dir.
    pub fn load_config(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        let mut dispatcher = Self::empty();
        dispatcher.config_path = Some(path.to_path_buf());
        if let Some(parent) = path.parent() {
            if parent.is_dir() {
                if let Ok(text) = std::fs::read_to_string(parent.join("deny-tools.txt")) {
                    dispatcher.deny_tools = parse_deny_tools(&text);
                }
            }
        }
        match std::fs::read_to_string(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // No hooks.json → no hooks (AgentCore `loadConfig` fail-open).
            }
            Err(error) => {
                dispatcher.notes.push(format!(
                    "hooks.json unreadable: {error} (fail-open: empty config)"
                ));
            }
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Err(error) => dispatcher.notes.push(format!(
                    "hooks.json parse failed: {error} (fail-open: empty config)"
                )),
                Ok(value) => {
                    let (config, disabled) = parse_config_root(&value, &mut dispatcher.notes);
                    dispatcher.config = config;
                    dispatcher.disabled = disabled;
                }
            },
        }
        dispatcher
    }

    /// Set the preferred hook cwd (the worktree/project root). Falls back to
    /// the config file's parent directory when this path does not exist,
    /// mirroring AgentCore's `lifecycleCWD` existence checks (a missing cwd
    /// would otherwise fail every spawn and silently fail hooks open).
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    /// Parse-time notes: skipped unknown event keys, malformed-config
    /// fail-opens. Informational, never fatal.
    pub fn load_notes(&self) -> &[String] {
        &self.notes
    }

    /// The parsed enabled config.
    pub fn config(&self) -> &HookConfig {
        &self.config
    }

    /// Entries under `disabledHooks` (parsed, never dispatched).
    pub fn disabled_config(&self) -> &HookConfig {
        &self.disabled
    }

    /// Entries from the sibling `deny-tools.txt`, if any.
    pub fn deny_tools(&self) -> &[String] {
        &self.deny_tools
    }

    fn groups_for(&self, event: HookEvent) -> &[HookMatcherGroup] {
        self.config.groups(event)
    }

    fn effective_cwd(&self) -> Option<PathBuf> {
        if let Some(cwd) = self.cwd.as_ref().filter(|cwd| cwd.is_dir()) {
            return Some(cwd.clone());
        }
        if let Some(parent) = self
            .config_path
            .as_ref()
            .and_then(|path| path.parent())
            .filter(|parent| parent.is_dir())
        {
            return Some(parent.to_path_buf());
        }
        std::env::current_dir().ok()
    }

    /// Dispatch one event: run every matching hook command, sequentially
    /// (AgentCore order), and reduce the results.
    ///
    /// * `tool_name`: `Some(name)` for Pre/PostToolUse; `None` for lifecycle
    ///   events (envelope `tool_name` is then `""`, matcher subject `*` —
    ///   Stop matchers run against the payload per `stopDetailed`).
    /// * `payload`: the event payload. A JSON string is used verbatim (prompt
    ///   text, result summary); other values are serialized to compact JSON,
    ///   which is exactly the arguments summary AgentCore sends for
    ///   PreToolUse.
    pub async fn dispatch(
        &self,
        event: HookEvent,
        tool_name: Option<&str>,
        payload: &Value,
    ) -> HookOutcome {
        let tool = tool_name.unwrap_or("");
        let payload_str = payload_string(payload);
        match event {
            HookEvent::PreToolUse => self.dispatch_pre_tool(tool, &payload_str).await,
            HookEvent::PostToolUse => {
                self.dispatch_informational(event, tool, tool, &payload_str)
                    .await
            }
            HookEvent::SessionStart | HookEvent::UserPromptSubmit => {
                self.dispatch_informational(event, tool, "*", &payload_str)
                    .await
            }
            // AgentCore `stopDetailed` matches Stop groups against the reason.
            HookEvent::Stop => self.dispatch_stop(tool, &payload_str).await,
        }
    }

    /// AgentCore `shouldContinueAfterStop`: Stop `continue` is honored only
    /// while a non-empty `additionalContext` exists and the continuation
    /// count is below [`MAX_STOP_CONTINUATIONS`].
    pub fn should_continue_after_stop(
        &self,
        outcome: &HookOutcome,
        continuation_count: u32,
    ) -> bool {
        if outcome.event != HookEvent::Stop || !outcome.stop_should_continue {
            return false;
        }
        if continuation_count >= MAX_STOP_CONTINUATIONS {
            return false;
        }
        outcome
            .additional_context
            .as_deref()
            .map(|ctx| !ctx.trim().is_empty())
            .unwrap_or(false)
    }

    // ── PreToolUse (AgentCore `preToolDetailed` + `appliedPreToolDecision`) ──

    async fn dispatch_pre_tool(&self, tool: &str, payload_str: &str) -> HookOutcome {
        let mut outcome = HookOutcome {
            event: HookEvent::PreToolUse,
            subject: tool.to_string(),
            decision: None,
            updated_input_json: None,
            additional_context: None,
            stop_should_continue: false,
            messages: Vec::new(),
            runs: Vec::new(),
            errors: Vec::new(),
            unported: Vec::new(),
            summary: String::new(),
        };

        // Layer 1: deny-tools.txt, exact name or `*` (AgentCore deny list).
        if let Some(reason) = self.deny_tools_reason(tool) {
            outcome.decision = Some(HookDecision::Deny {
                reason: reason.clone(),
            });
            outcome.messages.push(reason);
            outcome.summary = format!("pre deny-tools {tool}");
            return outcome;
        }

        let mut lines = vec![format!("pre {tool} {}", take_chars(payload_str, 120))];

        let mut merged_pd: Option<String> = None;
        let mut merged_updated: Option<String> = None;
        let mut merged_ctx: Option<String> = None;
        let mut merged_msg: Option<String> = None;
        let mut saw_ask = false;

        for group in self.groups_for(HookEvent::PreToolUse) {
            match matcher_matches(group.matcher.as_deref(), tool, payload_str) {
                MatcherOutcome::NoMatch => continue,
                MatcherOutcome::Match => {}
            }
            for handler in &group.handlers {
                let run = self
                    .run_hook(handler, HookEvent::PreToolUse, tool, payload_str)
                    .await;
                let parsed =
                    interpret_pre_tool_output(&run, &handler.name, tool, &mut outcome.errors);
                if let Some(message) = parsed.message.as_deref().filter(|m| !m.is_empty()) {
                    outcome.messages.push(message.to_string());
                }
                outcome.runs.push(run);
                if !parsed.allow {
                    lines.push(format!(
                        "command-deny {} {tool}: {}",
                        handler.name,
                        parsed.message.as_deref().unwrap_or_default()
                    ));
                    // First deny wins (AgentCore returns the raw result).
                    outcome.decision = Some(HookDecision::Deny {
                        reason: trimmed_non_empty(parsed.message.as_deref())
                            .unwrap_or_else(|| "Denied by hook".to_string()),
                    });
                    // Swift `preToolDetailed` keeps these on the raw result.
                    outcome.updated_input_json = parsed.updated_input_json;
                    outcome.additional_context = parsed.additional_context;
                    outcome.summary = lines.join("\n");
                    return outcome;
                }
                if parsed
                    .permission_decision
                    .as_deref()
                    .is_some_and(|pd| pd.eq_ignore_ascii_case("ask"))
                {
                    saw_ask = true;
                }
                if let Some(updated) = parsed.updated_input_json.clone().filter(|j| !j.is_empty()) {
                    merged_updated = Some(updated);
                }
                merged_ctx =
                    merge_context(merged_ctx.as_deref(), parsed.additional_context.as_deref());
                if let Some(message) = parsed.message.clone().filter(|m| !m.is_empty()) {
                    merged_msg = Some(message);
                }
                if let Some(pd) = parsed
                    .permission_decision
                    .clone()
                    .filter(|pd| !pd.is_empty() && !pd.eq_ignore_ascii_case("ask"))
                {
                    merged_pd = Some(pd);
                }
            }
        }
        if saw_ask {
            merged_pd = Some("ask".to_string());
        }

        // AgentCore `appliedPreToolDecision`: deny and ask both fail closed.
        let pd_lower = merged_pd.as_deref().map(|pd| pd.to_ascii_lowercase());
        outcome.decision = Some(match pd_lower.as_deref() {
            Some("deny") => HookDecision::Deny {
                reason: trimmed_non_empty(merged_msg.as_deref())
                    .unwrap_or_else(|| "Denied by hook".to_string()),
            },
            Some("ask") => HookDecision::Ask {
                reason: trimmed_non_empty(merged_msg.as_deref())
                    .unwrap_or_else(|| ASK_DEFAULT_REASON.to_string()),
            },
            _ => match trimmed_non_empty(merged_msg.as_deref()) {
                Some(message) => HookDecision::AllowWithMessage(message),
                None => HookDecision::Allow,
            },
        });
        outcome.updated_input_json = trimmed_non_empty(merged_updated.as_deref());
        outcome.additional_context = merged_ctx;
        outcome.summary = lines.join("\n");
        outcome
    }

    // ── Informational events (AgentCore `runLifecycle` / `postTool`) ──

    async fn dispatch_informational(
        &self,
        event: HookEvent,
        tool: &str,
        subject: &str,
        payload_str: &str,
    ) -> HookOutcome {
        let mut outcome = HookOutcome {
            event,
            subject: subject.to_string(),
            decision: None,
            updated_input_json: None,
            additional_context: None,
            stop_should_continue: false,
            messages: Vec::new(),
            runs: Vec::new(),
            errors: Vec::new(),
            unported: Vec::new(),
            summary: String::new(),
        };
        // AgentCore `runHandler` labels the suffix with the event name when
        // no tool name is present.
        let label = if tool.is_empty() {
            event.as_str()
        } else {
            tool
        };
        // Swift logs pre/post with the tool name, lifecycle events with the
        // event name (`appendLog` call sites).
        let header = match event {
            HookEvent::PreToolUse | HookEvent::PostToolUse => {
                format!(
                    "{} {tool} {}",
                    event.log_phase(),
                    take_chars(payload_str, 160)
                )
            }
            other => format!(
                "{} {} {}",
                other.log_phase(),
                other.as_str(),
                take_chars(payload_str, 160)
            ),
        };
        let mut lines = vec![header];

        for group in self.groups_for(event) {
            match matcher_matches(group.matcher.as_deref(), subject, payload_str) {
                MatcherOutcome::NoMatch => continue,
                MatcherOutcome::Match => {}
            }
            for handler in &group.handlers {
                let run = self.run_hook(handler, event, tool, payload_str).await;
                let decision =
                    interpret_command_output(&run, &handler.name, label, &mut outcome.errors);
                outcome.runs.push(run);
                if !decision.allow {
                    // First deny wins in AgentCore; informational here — the
                    // message is captured, no engine-facing decision is made.
                    let message = decision
                        .message
                        .clone()
                        .unwrap_or_else(|| "Denied by hook".to_string());
                    lines.push(format!(
                        "command-deny {} {}: {message}",
                        handler.name,
                        event.as_str()
                    ));
                    outcome.messages.push(message);
                    outcome.summary = lines.join("\n");
                    return outcome;
                }
                if let Some(message) = decision.message.clone().filter(|m| !m.is_empty()) {
                    outcome.messages.push(message);
                }
            }
        }
        outcome.summary = lines.join("\n");
        outcome
    }

    // ── Stop (AgentCore `stopDetailed`) ──

    async fn dispatch_stop(&self, tool: &str, payload_str: &str) -> HookOutcome {
        let mut outcome = HookOutcome {
            event: HookEvent::Stop,
            subject: payload_str.to_string(),
            decision: None,
            updated_input_json: None,
            additional_context: None,
            stop_should_continue: false,
            messages: Vec::new(),
            runs: Vec::new(),
            errors: Vec::new(),
            unported: Vec::new(),
            summary: format!("stop Stop {}", take_chars(payload_str, 160)),
        };

        for group in self.groups_for(HookEvent::Stop) {
            match matcher_matches(group.matcher.as_deref(), payload_str, payload_str) {
                MatcherOutcome::NoMatch => continue,
                MatcherOutcome::Match => {}
            }
            for handler in &group.handlers {
                let run = self
                    .run_hook(handler, HookEvent::Stop, tool, payload_str)
                    .await;
                let parsed = interpret_stop_output(&run, &handler.name, &mut outcome.errors);
                outcome.runs.push(run);
                if let Some(message) = parsed.message.clone().filter(|m| !m.is_empty()) {
                    outcome.messages.push(message);
                }
                if !parsed.allow {
                    outcome.summary.push_str(&format!(
                        "\ncommand-deny {} Stop: {}",
                        handler.name,
                        parsed.message.as_deref().unwrap_or_default()
                    ));
                    return outcome;
                }
                if parsed.should_continue {
                    outcome.stop_should_continue = true;
                }
                outcome.additional_context = merge_context(
                    outcome.additional_context.as_deref(),
                    parsed.additional_context.as_deref(),
                );
            }
        }
        outcome
    }

    // ── execution (AgentCore `executeHandler` / `runCommand`) ──

    fn envelope(&self, event: HookEvent, tool: &str, payload_str: &str) -> Value {
        let payload = take_chars(payload_str, PAYLOAD_MAX_CHARS);
        let cwd = self
            .effective_cwd()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut envelope = json!({
            "tool_name": tool,
            "hook_event_name": event.as_str(),
            "phase": event.phase_label(),
            "payload": payload,
            "arguments_summary": if event == HookEvent::PreToolUse { payload.clone() } else { String::new() },
            "result_summary": if event == HookEvent::PostToolUse { payload.clone() } else { String::new() },
            "cwd": cwd,
        });
        match event {
            // AgentCore call-site extras: UserPromptSubmit carries `prompt`,
            // Stop carries `reason`.
            HookEvent::UserPromptSubmit => {
                envelope["prompt"] = Value::String(payload);
            }
            HookEvent::Stop => {
                envelope["reason"] = Value::String(take_chars(payload_str, STOP_REASON_MAX_CHARS));
            }
            _ => {}
        }
        envelope
    }

    async fn run_hook(
        &self,
        handler: &HookHandlerSpec,
        event: HookEvent,
        tool: &str,
        payload_str: &str,
    ) -> HookRun {
        let mut run = HookRun {
            hook_name: handler.name.clone(),
            command: handler.command.clone(),
            ..HookRun::default()
        };
        let envelope = self.envelope(event, tool, payload_str);
        let Ok(envelope_bytes) = serde_json::to_vec(&envelope) else {
            run.failure = Some("envelope encode failed".to_string());
            return run;
        };

        let cwd = self.effective_cwd();
        let cwd_display = cwd
            .as_ref()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default();

        let mut command = tokio::process::Command::new("/bin/zsh");
        command.arg("-c").arg(handler.command.trim());
        if let Some(dir) = &cwd {
            command.current_dir(dir);
        }
        // Swift parity env keys, plus VIBECODE3_* mirrors.
        command
            .env("VIBECODER_PROJECT_DIR", &cwd_display)
            .env("CLAUDE_PROJECT_DIR", &cwd_display)
            .env("GROK_WORKSPACE_ROOT", &cwd_display)
            .env("VIBECODE3_PROJECT_DIR", &cwd_display)
            .env("VIBECODER_HOOK_EVENT", event.as_str())
            .env("GROK_HOOK_EVENT", event.as_str())
            .env("VIBECODE3_HOOK_EVENT", event.as_str())
            .env("VIBECODER_HOOK_TOOL", tool)
            .env("VIBECODE3_HOOK_TOOL", tool)
            .env("VIBECODER_HOOK_NAME", &handler.name)
            .env("GROK_HOOK_NAME", &handler.name)
            .env("VIBECODE3_HOOK_NAME", &handler.name);
        // AgentCore prepends its hooks dir to PATH so relative hook script
        // names resolve; the config file's parent is this port's hooks dir.
        if let Some(parent) = self
            .config_path
            .as_ref()
            .and_then(|path| path.parent())
            .map(|parent| parent.to_string_lossy().to_string())
        {
            let path = std::env::var("PATH").unwrap_or_default();
            command.env("PATH", format!("{parent}:{path}"));
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                run.failure = Some(format!("spawn failed: {error}"));
                return run;
            }
        };

        let stdin = child.stdin.take();
        let writer = tokio::spawn(async move {
            if let Some(mut stdin) = stdin {
                // Best-effort: a child that exits early breaks the pipe
                // (AgentCore ignores write errors the same way).
                let _ = stdin.write_all(&envelope_bytes).await;
                // Dropping stdin closes the pipe.
            }
        });

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let duration = Duration::from_secs_f64(handler.timeout_seconds);

        let joined = tokio::time::timeout(duration, async {
            // Drain both pipes while the child runs so large output cannot
            // deadlock it (AgentCore drains via readability handlers).
            let stdout_fut = async {
                match stdout_pipe {
                    Some(pipe) => read_capped(pipe).await,
                    None => (Vec::new(), false),
                }
            };
            let stderr_fut = async {
                match stderr_pipe {
                    Some(pipe) => read_capped(pipe).await,
                    None => (Vec::new(), false),
                }
            };
            tokio::join!(stdout_fut, stderr_fut, child.wait())
        })
        .await;

        match joined {
            Err(_) => {
                // Kill on expiry (AgentCore SIGTERMs then reaps 1s; this
                // port SIGKILLs — see the module docs).
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
                writer.abort();
                run.timed_out = true;
                run.failure = Some(format!(
                    "timed out after {}s",
                    handler.timeout_seconds as i64
                ));
            }
            Ok((stdout, stderr, status)) => {
                let _ = writer.await;
                run.exit_code = status.ok().and_then(|status| status.code());
                run.cap_overflow = stdout.1 || stderr.1;
                run.stdout = String::from_utf8(stdout.0).unwrap_or_default();
                run.stderr = String::from_utf8(stderr.0).unwrap_or_default();
            }
        }
        run
    }

    // ── deny-tools.txt (AgentCore deny layer 1) ──

    fn deny_tools_reason(&self, tool: &str) -> Option<String> {
        for name in &self.deny_tools {
            if name == tool || name == "*" {
                return Some(format!("Denied by project hook deny-tools.txt: {tool}"));
            }
        }
        None
    }
}

// ─────────────────────────────── config parsing ───────────────────────────────

/// One event's matcher groups from a key list (first present key wins,
/// matching AgentCore's `??` alias chains).
fn event_groups(
    source: &serde_json::Map<String, Value>,
    keys: &[&'static str],
) -> Vec<HookMatcherGroup> {
    for key in keys {
        if let Some(value) = source.get(*key) {
            return parse_matcher_groups(Some(value));
        }
    }
    Vec::new()
}

fn config_from(
    source: &serde_json::Map<String, Value>,
    keys: fn(HookEvent) -> &'static [&'static str],
) -> HookConfig {
    HookConfig {
        pre: event_groups(source, keys(HookEvent::PreToolUse)),
        post: event_groups(source, keys(HookEvent::PostToolUse)),
        session_start: event_groups(source, keys(HookEvent::SessionStart)),
        user_prompt_submit: event_groups(source, keys(HookEvent::UserPromptSubmit)),
        stop: event_groups(source, keys(HookEvent::Stop)),
    }
}

fn parse_config_root(root: &Value, notes: &mut Vec<String>) -> (HookConfig, HookConfig) {
    let Some(map) = root.as_object() else {
        return (HookConfig::default(), HookConfig::default());
    };
    // Nested: { "hooks": { "PreToolUse": […], "sessionStart": […], … } }.
    // Flat: { "pre": […], "session_start": […], … } (AgentCore fallback).
    let config = match map.get("hooks").and_then(Value::as_object) {
        Some(hooks) => {
            note_unknown_event_keys(hooks, notes, "hooks");
            config_from(hooks, HookEvent::nested_keys)
        }
        None => config_from(map, HookEvent::flat_keys),
    };
    // `disabledHooks` (same shape as `hooks`, written by the desk for its
    // read-back) parses but is never dispatched. All flat aliases are
    // already contained in the nested key lists.
    let disabled = match map.get("disabledHooks").and_then(Value::as_object) {
        Some(disabled) => {
            note_unknown_event_keys(disabled, notes, "disabledHooks");
            config_from(disabled, HookEvent::nested_keys)
        }
        None => HookConfig::default(),
    };
    (config, disabled)
}

/// Keys that are not in the ported event set are skipped, not errors; the
/// note makes the skip visible (AgentCore parses them into unused slots).
fn note_unknown_event_keys(
    map: &serde_json::Map<String, Value>,
    notes: &mut Vec<String>,
    where_: &str,
) {
    for key in map.keys() {
        let known = [
            HookEvent::SessionStart,
            HookEvent::UserPromptSubmit,
            HookEvent::PreToolUse,
            HookEvent::PostToolUse,
            HookEvent::Stop,
        ]
        .iter()
        .any(|event| {
            event
                .nested_keys()
                .iter()
                .chain(event.flat_keys())
                .any(|known_key| *known_key == key.as_str())
        });
        if !known {
            notes.push(format!(
                "skipped unknown event key '{key}' under {where_} (not in the Rust port event set)"
            ));
        }
    }
}

/// AgentCore `parseMatcherGroups`: matcher groups `[{matcher, hooks: […]}]`
/// or a flat handler list `[{matcher, command, …}]`.
fn parse_matcher_groups(value: Option<&Value>) -> Vec<HookMatcherGroup> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut groups: Vec<HookMatcherGroup> = Vec::new();
    for item in items {
        let Some(dict) = item.as_object() else {
            continue;
        };
        if let Some(handlers_value) = dict.get("hooks").and_then(Value::as_array) {
            let matcher = dict
                .get("matcher")
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut handlers = Vec::new();
            for (index, handler_value) in handlers_value.iter().enumerate() {
                if let Some(spec) = parse_handler(handler_value, index) {
                    handlers.push(spec);
                }
            }
            if !handlers.is_empty() {
                groups.push(HookMatcherGroup { matcher, handlers });
            }
            continue;
        }
        if let Some(spec) = parse_handler(item, groups.len()) {
            groups.push(HookMatcherGroup {
                matcher: dict
                    .get("matcher")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                handlers: vec![spec],
            });
        }
    }
    groups
}

/// AgentCore `parseHandler`: command handlers only, default timeout 5s
/// (min 0.5s), default name `command-<index>`.
fn parse_handler(value: &Value, index: usize) -> Option<HookHandlerSpec> {
    let dict = value.as_object()?;
    let handler_type = dict
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .unwrap_or_else(|| "command".to_string());
    if handler_type != "command" {
        return None;
    }
    let command = dict
        .get("command")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if command.is_empty() {
        return None;
    }

    let timeout = ["timeout", "timeoutSeconds", "timeout_seconds"]
        .iter()
        .find_map(|key| dict.get(*key).and_then(numeric_value))
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS);

    let name = dict
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("command-{index}"));

    Some(HookHandlerSpec {
        command,
        timeout_seconds: timeout.max(MIN_TIMEOUT_SECONDS),
        name,
    })
}

fn numeric_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// AgentCore `denyToolsDecision` file parsing: exact tool name or `*` per
/// line, `#` comments (whole-line and inline).
fn parse_deny_tools(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut names = Vec::new();
    for line in normalized.split('\n') {
        let mut name = line.trim();
        if name.is_empty() || name.starts_with('#') {
            continue;
        }
        if let Some(hash) = name.find('#') {
            name = name[..hash].trim();
        }
        if name.is_empty() {
            continue;
        }
        names.push(name.to_string());
    }
    names
}

// ─────────────────────────────── matcher ───────────────────────────────

enum MatcherOutcome {
    Match,
    NoMatch,
}

/// AgentCore `HookMatcherRule.isRuleSyntax`: balanced parentheses.
fn is_rule_syntax(matcher: Option<&str>) -> bool {
    let Some(matcher) = matcher else {
        return false;
    };
    if !(matcher.contains('(') && matcher.contains(')')) {
        return false;
    }
    let mut depth = 0i32;
    for ch in matcher.chars() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

/// AgentCore `matcherMatches`: empty/`*`/absent → all; `a|b`/`a,b` exact
/// list; safe single token → exact; else unanchored regex with exact-string
/// fallback when the regex does not compile.
/// One parsed `Tool(pattern)` matcher rule (AgentCore
/// `HookMatcherRule`): an optional tool name plus an optional pattern
/// matched against the payload subject.
#[derive(Debug, Clone, PartialEq)]
struct HookMatcherRule {
    tool_name: Option<String>,
    pattern: Option<String>,
}

impl HookMatcherRule {
    /// Parse a whole matcher string into rules (Swift `HookMatcherRule.parse`):
    /// split on top-level `|`/`,` separators (parentheses protected), each
    /// part parsed as `Name(pattern)` or a bare token.
    fn parse(matcher: Option<&str>) -> Vec<HookMatcherRule> {
        let Some(raw) = matcher.map(str::trim).filter(|raw| !raw.is_empty() && *raw != "*") else {
            return vec![HookMatcherRule {
                tool_name: None,
                pattern: None,
            }];
        };
        let parts = split_top_level(raw);
        if parts.is_empty() {
            return vec![HookMatcherRule {
                tool_name: None,
                pattern: None,
            }];
        }
        parts.into_iter().map(|part| parse_rule_part(&part)).collect::<Vec<_>>()
    }

    /// Does this rule match the fired tool and (when a pattern is present)
    /// the payload? Fail-closed: a rule WITH a pattern never matches when
    /// payload is nil; a rule naming a tool never matches when the event has
    /// no tool subject.
    fn matches(&self, invoked_tool: Option<&str>, payload: Option<&str>) -> bool {
        if let Some(tool_name) = &self.tool_name {
            let Some(invoked) = invoked_tool else {
                return false;
            };
            if !tool_names_match(tool_name, invoked) {
                return false;
            }
        }
        if let Some(pattern) = &self.pattern {
            let Some(payload) = payload else {
                return false;
            };
            return command_matches(
                &Self::command_subject(payload),
                pattern,
            );
        }
        true
    }

    /// Evaluate a whole matcher string: any parsed rule matching → true.
    fn matches_str(matcher: Option<&str>, tool_name: Option<&str>, payload: Option<&str>) -> bool {
        Self::parse(matcher)
            .iter()
            .any(|rule| rule.matches(tool_name, payload))
    }

    /// Pattern-match subject extraction: tool-input JSON exposes `command`
    /// (shell tools) or `file_path`/`path` (file tools); anything else
    /// matches against the raw payload text.
    fn command_subject(payload: &str) -> String {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(payload) {
            for key in ["command", "file_path", "path"] {
                if let Some(text) = map.get(key).and_then(Value::as_str) {
                    return text.to_string();
                }
            }
        }
        payload.to_string()
    }
}

fn split_top_level(raw: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut depth: i32 = 0;
    for ch in raw.chars() {
        match ch {
            '(' => {
                depth += 1;
                current.push(ch);
            }
            ')' => {
                if depth > 0 {
                    depth -= 1;
                }
                current.push(ch);
            }
            '|' | ',' if depth == 0 => {
                parts.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    parts.push(current.trim().to_string());
    parts.into_iter().filter(|part| !part.is_empty()).collect()
}

fn parse_rule_part(part: &str) -> HookMatcherRule {
    let Some(open) = part.find('(') else {
        return HookMatcherRule {
            tool_name: Some(part.trim().to_string()),
            pattern: None,
        };
    };
    let name = part[..open].trim().to_string();
    let mut inner = &part[open + 1..];
    if inner.ends_with(')') {
        inner = &inner[..inner.len() - 1];
    }
    let pattern = inner.trim();
    HookMatcherRule {
        tool_name: if name.is_empty() { None } else { Some(name) },
        pattern: if pattern.is_empty() {
            None
        } else {
            Some(pattern.to_string())
        },
    }
}

/// `PermissionRuleMatch.toolNamesMatch`: exact, alias group, or the
/// Claude-tool-name mapping (case-insensitive, `Name(...)` stripped).
fn tool_names_match(rule_tool: &str, invoked: &str) -> bool {
    if rule_tool == invoked {
        return true;
    }
    const ALIASES: &[(&str, &[&str])] = &[
        ("run_shell", &["run_shell", "run_shell_command", "Bash", "bash"]),
        (
            "run_shell_command",
            &["run_shell", "run_shell_command", "Bash", "bash"],
        ),
        ("Bash", &["run_shell", "run_shell_command", "Bash", "bash"]),
        ("bash", &["run_shell", "run_shell_command", "Bash", "bash"]),
        ("fetch_url", &["fetch_url", "WebFetch", "webfetch"]),
        ("WebFetch", &["fetch_url", "WebFetch", "webfetch"]),
        ("web_search", &["web_search", "WebSearch", "websearch"]),
        ("WebSearch", &["web_search", "WebSearch", "websearch"]),
    ];
    if let Some((_, group)) = ALIASES.iter().find(|(name, _)| *name == rule_tool) {
        if group.contains(&invoked) {
            return true;
        }
    }
    map_claude_tool_name(rule_tool).is_some_and(|mapped| mapped == invoked)
}

/// `PermissionRuleMatch.mapClaudeToolName`: the Claude tool-name table
/// (case-insensitive, `Name(...)` stripped); underscore names pass through.
fn map_claude_tool_name(raw: &str) -> Option<String> {
    let name = raw.split('(').next().unwrap_or(raw);
    match name.to_ascii_lowercase().as_str() {
        "read" | "readfile" => Some("read_file".to_string()),
        "write" | "writefile" => Some("write_file".to_string()),
        "edit" | "editfile" | "multiedit" => Some("edit_file".to_string()),
        "bash" | "shell" => Some("run_shell".to_string()),
        "grep" => Some("grep_code".to_string()),
        "glob" => Some("glob_files".to_string()),
        "ls" | "list" => Some("list_directory".to_string()),
        "webfetch" | "fetch" => Some("fetch_url".to_string()),
        "websearch" => Some("web_search".to_string()),
        "task" | "agent" => Some("task".to_string()),
        _ if name.contains('_') || name.contains("__") => Some(name.to_string()),
        _ => None,
    }
}

/// `PermissionRuleMatch.commandMatches`: prefix/`:*` rules and `*` wildcard
/// rules, evaluated against the full command and each shell segment.
fn command_matches(command: &str, rule_content: &str) -> bool {
    let content = rule_content.trim();
    if content.is_empty() {
        return true;
    }
    let subjects = command_subjects(command);
    if content.ends_with(":*") || !content.contains('*') {
        let prefix = strip_prefix_marker(content);
        return subjects.iter().any(|subject| command_has_prefix(subject, &prefix));
    }
    subjects.iter().any(|subject| wildcard_matches(content, subject))
}

fn command_has_prefix(command: &str, prefix: &str) -> bool {
    let subject = command.trim();
    subject == prefix || subject.starts_with(&format!("{prefix} ")) || subject.starts_with(&format!("{prefix}\t"))
}

fn strip_prefix_marker(raw: &str) -> String {
    let t = raw.trim();
    if t.ends_with(":*") {
        t[..t.len() - 2].to_string()
    } else {
        t.to_string()
    }
}

fn wildcard_matches(pattern: &str, subject: &str) -> bool {
    // Split on '*', escape each literal part, join with '.*', anchor both
    // ends (Swift `wildcardMatches` via NSRegularExpression).
    let mut regex = String::from("^");
    for (i, part) in pattern.split('*').enumerate() {
        if i > 0 {
            regex.push_str(".*");
        }
        regex.push_str(&regex::escape(part));
    }
    regex.push('$');
    regex::Regex::new(&regex).is_ok_and(|re| re.is_match(subject))
}

/// The full command plus each shell segment as a candidate subject
/// (Swift `commandSubjects` over `SafeBash.segments`).
fn command_subjects(command: &str) -> Vec<String> {
    let trimmed = command.trim().to_string();
    let mut subjects = vec![trimmed];
    for segment in shell_segments(command) {
        let t = segment.trim().to_string();
        if !t.is_empty() && !subjects.contains(&t) {
            subjects.push(t);
        }
    }
    subjects
}

/// `SafeBash.segments`: split on `&&`, `||`, `;`, `|`, and newlines outside
/// quotes; backslash escapes preserved inside quotes.
fn shell_segments(command: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        if escape {
            current.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && (in_single || in_double) {
            current.push(ch);
            escape = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            current.push(ch);
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            current.push(ch);
            continue;
        }
        if !in_single && !in_double {
            if ch == '&' && chars.peek() == Some(&'&') {
                chars.next();
                let t = current.trim().to_string();
                if !t.is_empty() {
                    parts.push(t);
                }
                current.clear();
                continue;
            }
            if ch == '|' && chars.peek() == Some(&'|') {
                chars.next();
                let t = current.trim().to_string();
                if !t.is_empty() {
                    parts.push(t);
                }
                current.clear();
                continue;
            }
            if matches!(ch, ';' | '|' | '\n') {
                let t = current.trim().to_string();
                if !t.is_empty() {
                    parts.push(t);
                }
                current.clear();
                continue;
            }
        }
        current.push(ch);
    }
    let t = current.trim().to_string();
    if !t.is_empty() {
        parts.push(t);
    }
    if parts.is_empty() {
        vec![command.trim().to_string()]
    } else {
        parts
    }
}

fn matcher_matches(matcher: Option<&str>, tool_name: &str, payload: &str) -> MatcherOutcome {
    if is_rule_syntax(matcher) {
        // CC `Tool(pattern)` rule syntax (AgentCore `HookMatcherRule`):
        // evaluate the parsed rules against the tool and payload instead
        // of skipping the group — a deny hook behind a rule matcher must
        // still run (T11).
        return if HookMatcherRule::matches_str(matcher, Some(tool_name), Some(payload)) {
            MatcherOutcome::Match
        } else {
            MatcherOutcome::NoMatch
        };
    }
    let Some(raw) = matcher.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return MatcherOutcome::Match;
    };
    if raw == "*" {
        return MatcherOutcome::Match;
    }
    let exact_safe = raw
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '|' | ' ' | ','));
    if exact_safe && (raw.contains('|') || raw.contains(',')) {
        let matched = raw
            .split(['|', ','])
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .any(|part| part == tool_name);
        return if matched {
            MatcherOutcome::Match
        } else {
            MatcherOutcome::NoMatch
        };
    }
    if exact_safe {
        return if raw == tool_name {
            MatcherOutcome::Match
        } else {
            MatcherOutcome::NoMatch
        };
    }
    match regex::Regex::new(raw) {
        Ok(re) if re.is_match(tool_name) => MatcherOutcome::Match,
        Ok(_) => MatcherOutcome::NoMatch,
        // Invalid regex → exact-string comparison (AgentCore fallback).
        Err(_) => {
            if raw == tool_name {
                MatcherOutcome::Match
            } else {
                MatcherOutcome::NoMatch
            }
        }
    }
}

// ─────────────────────────────── output parsing ───────────────────────────────

fn payload_string(payload: &Value) -> String {
    match payload {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Swift `prefix(n)` counts grapheme clusters; chars are the closest Rust
/// approximation.
fn take_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn first_non_empty(a: &str, b: &str) -> Option<String> {
    let a = a.trim();
    if !a.is_empty() {
        return Some(a.to_string());
    }
    let b = b.trim();
    if !b.is_empty() {
        return Some(b.to_string());
    }
    None
}

fn trimmed_non_empty(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// AgentCore `mergeContext`: newline join, empty incoming keeps existing.
fn merge_context(existing: Option<&str>, incoming: Option<&str>) -> Option<String> {
    let Some(incoming) = incoming.map(str::trim).filter(|t| !t.is_empty()) else {
        return existing.map(str::to_string);
    };
    match existing.map(str::trim).filter(|t| !t.is_empty()) {
        None => Some(incoming.to_string()),
        Some(previous) => Some(format!("{previous}\n{incoming}")),
    }
}

/// AgentCore `extractJSONObject`: pure JSON or a blob with leading/trailing
/// noise (first `{` … last `}`).
fn extract_json_object(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(trimmed) {
        return Some(Value::Object(object));
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if start >= end {
        return None;
    }
    match serde_json::from_str::<Value>(&trimmed[start..=end]) {
        Ok(Value::Object(object)) => Some(Value::Object(object)),
        _ => None,
    }
}

fn hook_string_field(object: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(Value::String(raw)) = object.get(*key) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn specific_output(object: &Value) -> Option<&serde_json::Map<String, Value>> {
    object.get("hookSpecificOutput").and_then(Value::as_object)
}

/// AgentCore `hookContinueFlag`: bool, number or "true"/"1"/"yes" string.
fn hook_continue_flag(object: &Value) -> bool {
    match object.get("continue") {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(text)) => {
            matches!(text.trim().to_lowercase().as_str(), "true" | "1" | "yes")
        }
        _ => false,
    }
}

/// AgentCore `hookAdditionalContext`: top level then hookSpecificOutput.
fn hook_additional_context(object: &Value) -> Option<String> {
    if let Some(found) = hook_string_field(object, &["additionalContext", "additional_context"]) {
        return Some(found);
    }
    specific_output(object).and_then(|specific| {
        hook_string_field(
            &Value::Object(specific.clone()),
            &["additionalContext", "additional_context"],
        )
    })
}

/// AgentCore `hookPermissionDecision` (normalized to allow/ask/deny).
fn hook_permission_decision(object: &Value) -> Option<String> {
    let raw = hook_string_field(object, &["permissionDecision", "permission_decision"]).or_else(
        || {
            specific_output(object).and_then(|specific| {
                hook_string_field(
                    &Value::Object(specific.clone()),
                    &["permissionDecision", "permission_decision"],
                )
            })
        },
    )?;
    Some(
        match raw.to_lowercase().as_str() {
            "allow" | "approve" => "allow",
            "ask" => "ask",
            "deny" | "block" => "deny",
            other => other,
        }
        .to_string(),
    )
}

/// AgentCore `hookReason`.
fn hook_reason(object: &Value) -> Option<String> {
    if let Some(found) = hook_string_field(
        object,
        &[
            "reason",
            "message",
            "permissionDecisionReason",
            "stopReason",
        ],
    ) {
        return Some(found);
    }
    specific_output(object).and_then(|specific| {
        hook_string_field(
            &Value::Object(specific.clone()),
            &["permissionDecisionReason", "reason", "message"],
        )
    })
}

/// AgentCore `hookUpdatedInputJSON` + `encodeUpdatedInput`: `updatedInput` /
/// `updated_input` as object, array, or JSON string (top level or nested);
/// scalars other than strings are dropped.
fn hook_updated_input_json(object: &Value) -> Option<String> {
    let encode = |value: &Value| -> Option<String> {
        match value {
            Value::Null => None,
            Value::String(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            Value::Object(_) | Value::Array(_) => serde_json::to_string(value).ok(),
            _ => None,
        }
    };
    if let Some(encoded) = object
        .get("updatedInput")
        .or_else(|| object.get("updated_input"))
        .and_then(encode)
    {
        return Some(encoded);
    }
    specific_output(object).and_then(|specific| {
        specific
            .get("updatedInput")
            .or_else(|| specific.get("updated_input"))
            .and_then(encode)
    })
}

/// AgentCore `hookDecisionIsDeny`.
fn hook_decision_is_deny(object: &Value) -> bool {
    if let Some(Value::String(decision)) = object.get("decision") {
        let decision = decision.to_lowercase();
        if decision == "deny" || decision == "block" {
            return true;
        }
    }
    hook_permission_decision(object).as_deref() == Some("deny")
}

/// AgentCore `parseDecisionJSON` (the simple allow/deny protocol used by
/// PostToolUse and lifecycle events).
fn parse_decision_json(text: &str) -> Option<SimpleDecision> {
    let object = extract_json_object(text)?;
    // Grok-style: { "decision": "deny"|"allow"|"block", "reason": … }.
    if let Some(Value::String(decision)) = object.get("decision") {
        let reason = hook_string_field(&object, &["reason", "message", "permissionDecisionReason"]);
        let decision = decision.to_lowercase();
        if decision == "deny" || decision == "block" {
            return Some(SimpleDecision {
                allow: false,
                message: Some(reason.unwrap_or_else(|| "Denied by hook".to_string())),
            });
        }
        if decision == "allow" {
            return Some(SimpleDecision {
                allow: true,
                message: reason,
            });
        }
    }
    // Claude-style nested permissionDecision.
    if let Some(specific) = specific_output(&object) {
        if let Some(Value::String(pd)) = specific.get("permissionDecision") {
            let reason = hook_string_field(
                &Value::Object(specific.clone()),
                &["permissionDecisionReason", "reason"],
            );
            let pd = pd.to_lowercase();
            if pd == "deny" || pd == "block" {
                return Some(SimpleDecision {
                    allow: false,
                    message: Some(reason.unwrap_or_else(|| "Denied by hook".to_string())),
                });
            }
            if pd == "allow" {
                return Some(SimpleDecision {
                    allow: true,
                    message: reason,
                });
            }
        }
    }
    // Top-level permissionDecision: deny/block only.
    if let Some(Value::String(pd)) = object.get("permissionDecision") {
        let reason = hook_string_field(&object, &["permissionDecisionReason", "reason"]);
        let pd = pd.to_lowercase();
        if pd == "deny" || pd == "block" {
            return Some(SimpleDecision {
                allow: false,
                message: Some(reason.unwrap_or_else(|| "Denied by hook".to_string())),
            });
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
struct SimpleDecision {
    allow: bool,
    message: Option<String>,
}

impl SimpleDecision {
    fn allow() -> Self {
        Self {
            allow: true,
            message: None,
        }
    }
}

/// AgentCore `interpretCommandOutput`.
fn interpret_command_output(
    run: &HookRun,
    hook_name: &str,
    label: &str,
    errors: &mut Vec<String>,
) -> SimpleDecision {
    if let Some(failure) = &run.failure {
        errors.push(format!("command-fail {hook_name}: {failure}"));
        return SimpleDecision::allow();
    }
    let exit_code = run.exit_code.unwrap_or(-1);
    if exit_code == DENY_EXIT_CODE {
        let reason = first_non_empty(&run.stdout, &run.stderr)
            .map(|text| strip_json_noise(&text))
            .unwrap_or_else(|| format!("Denied by hook {hook_name} (exit {DENY_EXIT_CODE})"));
        return SimpleDecision {
            allow: false,
            message: Some(format!("{reason} [hook:{hook_name} tool:{label}]")),
        };
    }
    if let Some(decision) =
        parse_decision_json(&run.stdout).or_else(|| parse_decision_json(&run.stderr))
    {
        return decision;
    }
    if exit_code != 0 {
        if let Some(message) = first_non_empty(&run.stderr, &run.stdout) {
            return SimpleDecision {
                allow: true,
                message: Some(format!(
                    "hook {hook_name} exit {exit_code}: {}",
                    take_chars(&message, 200)
                )),
            };
        }
        return SimpleDecision::allow();
    }
    SimpleDecision::allow()
}

/// AgentCore `stripJSONNoise`.
fn strip_json_noise(text: &str) -> String {
    if let Some(decision) = parse_decision_json(text) {
        if let Some(message) = decision.message.filter(|m| !m.is_empty()) {
            return message;
        }
    }
    text.trim().to_string()
}

#[derive(Debug, Clone, PartialEq, Default)]
struct PreToolParsed {
    allow: bool,
    permission_decision: Option<String>,
    updated_input_json: Option<String>,
    additional_context: Option<String>,
    message: Option<String>,
}

impl PreToolParsed {
    fn allow() -> Self {
        Self {
            allow: true,
            ..Self::default()
        }
    }
}

/// AgentCore `parsePreToolHookJSON`.
fn parse_pre_tool_hook_json(text: &str) -> Option<PreToolParsed> {
    let object = extract_json_object(text)?;
    let pd = hook_permission_decision(&object);
    let ctx = hook_additional_context(&object);
    let updated = hook_updated_input_json(&object);
    let reason = hook_reason(&object);
    if hook_decision_is_deny(&object) {
        return Some(PreToolParsed {
            allow: false,
            permission_decision: Some("deny".to_string()),
            updated_input_json: updated,
            additional_context: ctx,
            message: Some(reason.unwrap_or_else(|| "Denied by hook".to_string())),
        });
    }
    Some(PreToolParsed {
        allow: true,
        permission_decision: pd,
        updated_input_json: updated,
        additional_context: ctx,
        message: reason,
    })
}

/// AgentCore `interpretPreToolOutput` (spawn/timeout fail-open included).
fn interpret_pre_tool_output(
    run: &HookRun,
    hook_name: &str,
    tool_name: &str,
    errors: &mut Vec<String>,
) -> PreToolParsed {
    if run.cap_overflow {
        // T10: the decision was read from truncated output. Record the
        // overflow distinctly so the allow is never indistinguishable from a
        // clean one; the decision itself still follows the fail-open parity
        // below (only an explicit deny or exit 2 blocks).
        errors.push(format!(
            "cap-overflow {hook_name}: hook output exceeded the 64 KiB capture cap; decision read from truncated output"
        ));
    }
    if let Some(failure) = &run.failure {
        errors.push(format!("command-fail {hook_name}: {failure}"));
        return PreToolParsed::allow();
    }
    let exit_code = run.exit_code.unwrap_or(-1);
    if exit_code == DENY_EXIT_CODE {
        let parsed =
            parse_pre_tool_hook_json(&run.stdout).or_else(|| parse_pre_tool_hook_json(&run.stderr));
        let reason = parsed
            .as_ref()
            .and_then(|parsed| parsed.message.clone())
            .or_else(|| {
                first_non_empty(&run.stdout, &run.stderr).map(|text| strip_json_noise(&text))
            })
            .unwrap_or_else(|| format!("Denied by hook {hook_name} (exit {DENY_EXIT_CODE})"));
        return PreToolParsed {
            allow: false,
            permission_decision: Some("deny".to_string()),
            updated_input_json: parsed
                .as_ref()
                .and_then(|parsed| parsed.updated_input_json.clone()),
            additional_context: parsed
                .as_ref()
                .and_then(|parsed| parsed.additional_context.clone()),
            message: Some(format!("{reason} [hook:{hook_name} tool:{tool_name}]")),
        };
    }
    if let Some(parsed) =
        parse_pre_tool_hook_json(&run.stdout).or_else(|| parse_pre_tool_hook_json(&run.stderr))
    {
        if !parsed.allow {
            return PreToolParsed {
                allow: false,
                permission_decision: Some("deny".to_string()),
                updated_input_json: parsed.updated_input_json,
                additional_context: parsed.additional_context,
                message: Some(format!(
                    "{} [hook:{hook_name} tool:{tool_name}]",
                    parsed
                        .message
                        .clone()
                        .unwrap_or_else(|| "Denied by hook".to_string())
                )),
            };
        }
        return parsed;
    }
    if exit_code != 0 {
        if let Some(message) = first_non_empty(&run.stderr, &run.stdout) {
            return PreToolParsed {
                allow: true,
                message: Some(format!(
                    "hook {hook_name} exit {exit_code}: {}",
                    take_chars(&message, 200)
                )),
                ..PreToolParsed::allow()
            };
        }
        return PreToolParsed::allow();
    }
    PreToolParsed::allow()
}

#[derive(Debug, Clone, PartialEq, Default)]
struct StopParsed {
    allow: bool,
    should_continue: bool,
    additional_context: Option<String>,
    message: Option<String>,
}

impl StopParsed {
    fn allow() -> Self {
        Self {
            allow: true,
            ..Self::default()
        }
    }
}

/// AgentCore `parseStopHookJSON`.
fn parse_stop_hook_json(text: &str) -> Option<StopParsed> {
    let object = extract_json_object(text)?;
    let ctx = hook_additional_context(&object);
    let reason = hook_reason(&object);
    if hook_decision_is_deny(&object) {
        return Some(StopParsed {
            allow: false,
            should_continue: false,
            additional_context: ctx,
            message: Some(reason.unwrap_or_else(|| "Denied by hook".to_string())),
        });
    }
    Some(StopParsed {
        allow: true,
        should_continue: hook_continue_flag(&object),
        additional_context: ctx,
        message: reason,
    })
}

/// AgentCore `interpretStopOutput`.
fn interpret_stop_output(run: &HookRun, hook_name: &str, errors: &mut Vec<String>) -> StopParsed {
    if let Some(failure) = &run.failure {
        errors.push(format!("command-fail {hook_name}: {failure}"));
        return StopParsed::allow();
    }
    let exit_code = run.exit_code.unwrap_or(-1);
    if exit_code == DENY_EXIT_CODE {
        let parsed =
            parse_stop_hook_json(&run.stdout).or_else(|| parse_stop_hook_json(&run.stderr));
        let reason = parsed
            .as_ref()
            .and_then(|parsed| parsed.message.clone())
            .or_else(|| {
                first_non_empty(&run.stdout, &run.stderr).map(|text| strip_json_noise(&text))
            })
            .unwrap_or_else(|| format!("Denied by hook {hook_name} (exit {DENY_EXIT_CODE})"));
        return StopParsed {
            allow: false,
            should_continue: false,
            additional_context: parsed.and_then(|parsed| parsed.additional_context),
            message: Some(format!("{reason} [hook:{hook_name} tool:Stop]")),
        };
    }
    if let Some(parsed) =
        parse_stop_hook_json(&run.stdout).or_else(|| parse_stop_hook_json(&run.stderr))
    {
        if !parsed.allow {
            return StopParsed {
                allow: false,
                should_continue: false,
                additional_context: parsed.additional_context,
                message: Some(format!(
                    "{} [hook:{hook_name} tool:Stop]",
                    parsed
                        .message
                        .clone()
                        .unwrap_or_else(|| "Denied by hook".to_string())
                )),
            };
        }
        return parsed;
    }
    if exit_code != 0 {
        if let Some(message) = first_non_empty(&run.stderr, &run.stdout) {
            return StopParsed {
                allow: true,
                message: Some(format!(
                    "hook {hook_name} exit {exit_code}: {}",
                    take_chars(&message, 200)
                )),
                ..StopParsed::allow()
            };
        }
        return StopParsed::allow();
    }
    StopParsed::allow()
}

/// Read a pipe capped at [`MAX_CAPTURE_BYTES`]. Once the cap is reached the
/// pipe keeps draining (discard) until EOF so a chatty child cannot block in
/// `write()` and time out — the drain the AgentCore readability handlers
/// provide. Returns the capped bytes plus whether the cap was exceeded: the
/// decision may have been read from truncated output, so the caller records
/// that distinctly instead of silently allowing (T10).
async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut pipe: R) -> (Vec<u8>, bool) {
    let mut buffer: Vec<u8> = Vec::new();
    let mut capped = false;
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if buffer.len() >= MAX_CAPTURE_BYTES {
                    // Past the cap: keep draining so the child never blocks.
                    capped = true;
                } else {
                    let room = MAX_CAPTURE_BYTES - buffer.len();
                    buffer.extend_from_slice(&chunk[..read.min(room)]);
                    if read > room {
                        capped = true;
                    }
                }
            }
        }
    }
    (buffer, capped)
}

// ─────────────────────────────── tests ───────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A single PreToolUse command hook with an optional matcher.
    fn pre_hook(command: &str, matcher: Option<&str>) -> Value {
        let mut group = json!({ "hooks": [{ "type": "command", "command": command }] });
        if let Some(matcher) = matcher {
            group["matcher"] = json!(matcher);
        }
        json!({ "hooks": { "PreToolUse": [group] } })
    }

    // ── config parsing ──

    #[test]
    fn config_parses_nested_hooks_json_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        std::fs::write(
            &file,
            r#"{
                "hooks": {
                    "PreToolUse": [{"matcher": "run_shell", "hooks": [{"type": "command", "command": "echo pre", "timeout": 2, "name": "h1"}]}],
                    "PostToolUse": [{"hooks": [{"command": "echo post"}]}],
                    "SessionStart": [{"hooks": [{"command": "echo s"}]}],
                    "UserPromptSubmit": [{"hooks": [{"command": "echo u"}]}],
                    "Stop": [{"hooks": [{"command": "echo t"}]}]
                },
                "disabledHooks": {"PreToolUse": [{"hooks": [{"command": "echo off"}]}]}
            }"#,
        )
        .unwrap();
        let dispatcher = HookDispatcher::load_config(&file);
        let config = dispatcher.config();
        assert_eq!(config.pre.len(), 1);
        assert_eq!(config.pre[0].matcher.as_deref(), Some("run_shell"));
        assert_eq!(config.pre[0].handlers.len(), 1);
        assert_eq!(config.pre[0].handlers[0].command, "echo pre");
        assert_eq!(config.pre[0].handlers[0].timeout_seconds, 2.0);
        assert_eq!(config.pre[0].handlers[0].name, "h1");
        assert_eq!(config.post[0].handlers[0].command, "echo post");
        assert_eq!(
            config.post[0].handlers[0].timeout_seconds,
            DEFAULT_TIMEOUT_SECONDS
        );
        assert_eq!(config.post[0].handlers[0].name, "command-0");
        assert_eq!(config.session_start.len(), 1);
        assert_eq!(config.user_prompt_submit.len(), 1);
        assert_eq!(config.stop.len(), 1);
        assert_eq!(dispatcher.disabled_config().pre.len(), 1);
        assert!(dispatcher.deny_tools().is_empty());
        assert!(dispatcher.load_notes().is_empty());
    }

    #[test]
    fn config_accepts_key_aliases_and_skips_unknown_events() {
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {
                "preToolUse":       [{"hooks": [{"command": "echo a"}]}],
                "post_tool_use":    [{"hooks": [{"command": "echo b"}]}],
                "sessionStart":     [{"hooks": [{"command": "echo c"}]}],
                "user_prompt_submit": [{"hooks": [{"command": "echo d"}]}],
                "stop":             [{"hooks": [{"command": "echo e"}]}],
                "Notification":     [{"hooks": [{"command": "echo n"}]}],
                "PreCompact":       [{"hooks": [{"command": "echo p"}]}],
                "bogusEvent":       [{"hooks": [{"command": "echo x"}]}]
            }
        }));
        let config = dispatcher.config();
        assert_eq!(config.pre.len(), 1);
        assert_eq!(config.post.len(), 1);
        assert_eq!(config.session_start.len(), 1);
        assert_eq!(config.user_prompt_submit.len(), 1);
        assert_eq!(config.stop.len(), 1);
        let notes = dispatcher.load_notes();
        assert_eq!(notes.len(), 3, "unknown event keys are skipped with a note");
        assert!(notes.iter().any(|note| note.contains("Notification")));
        assert!(notes.iter().any(|note| note.contains("bogusEvent")));
    }

    #[test]
    fn config_parses_flat_root_keys() {
        let dispatcher = HookDispatcher::from_value(json!({
            "pre": [{"matcher": "run_shell", "hooks": [{"command": "echo a"}]}],
            "session_start": [{"hooks": [{"command": "echo b"}]}],
            "stop": [{"hooks": [{"command": "echo c"}]}]
        }));
        let config = dispatcher.config();
        assert_eq!(config.pre.len(), 1);
        assert_eq!(config.pre[0].matcher.as_deref(), Some("run_shell"));
        assert_eq!(config.session_start.len(), 1);
        assert_eq!(config.stop.len(), 1);
    }

    #[test]
    fn config_skips_non_command_handlers_and_parses_flat_handlers() {
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {
                "PreToolUse": [
                    {"hooks": [
                        {"type": "http", "command": "x"},
                        {"command": "   "},
                        {"command": "echo ok"}
                    ]},
                    {"matcher": "read_file", "command": "echo flat"}
                ]
            }
        }));
        let config = dispatcher.config();
        assert_eq!(config.pre.len(), 2);
        assert_eq!(config.pre[0].matcher, None);
        assert_eq!(config.pre[0].handlers.len(), 1);
        assert_eq!(config.pre[0].handlers[0].command, "echo ok");
        assert_eq!(config.pre[1].matcher.as_deref(), Some("read_file"));
        assert_eq!(config.pre[1].handlers[0].command, "echo flat");
    }

    #[test]
    fn config_malformed_json_fails_open_with_note() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        std::fs::write(&file, "{not json").unwrap();
        let dispatcher = HookDispatcher::load_config(&file);
        assert!(dispatcher.config().is_empty());
        assert!(
            dispatcher
                .load_notes()
                .iter()
                .any(|note| note.contains("parse failed"))
        );
    }

    #[test]
    fn config_missing_file_is_silently_empty() {
        let dir = tempfile::tempdir().unwrap();
        let dispatcher = HookDispatcher::load_config(dir.path().join("hooks.json"));
        assert!(dispatcher.config().is_empty());
        assert!(dispatcher.load_notes().is_empty());
    }

    #[tokio::test]
    async fn disabled_hooks_are_parsed_but_never_dispatched() {
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {"PreToolUse": [{"hooks": [{"command": "echo live"}]}]},
            "disabledHooks": {
                "PreToolUse": [{"hooks": [{"command": "echo dead"}]}],
                "Stop": [{"hooks": [{"command": "echo never"}]}]
            }
        }));
        assert_eq!(dispatcher.disabled_config().pre.len(), 1);
        assert_eq!(dispatcher.disabled_config().stop.len(), 1);
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(outcome.runs.len(), 1);
        assert_eq!(outcome.runs[0].stdout.trim(), "live");
        let stop = dispatcher
            .dispatch(HookEvent::Stop, None, &json!("done"))
            .await;
        assert_eq!(stop.runs.len(), 0);
    }

    // ── matcher ──

    #[test]
    fn matcher_semantics_match_swift() {
        use MatcherOutcome::{Match, NoMatch};
        // Empty / absent / "*" match everything.
        assert!(matches!(matcher_matches(None, "run_shell", "{}"), Match));
        assert!(matches!(matcher_matches(Some(""), "run_shell", "{}"), Match));
        assert!(matches!(
            matcher_matches(Some("   "), "run_shell", "{}"),
            Match
        ));
        assert!(matches!(
            matcher_matches(Some("*"), "anything", "{}"),
            Match
        ));
        // Exact tool-name match.
        assert!(matches!(
            matcher_matches(Some("run_shell"), "run_shell", "{}"),
            Match
        ));
        assert!(matches!(
            matcher_matches(Some("run_shell"), "read_file", "{}"),
            NoMatch
        ));
        // `a|b` and `a,b` exact alternatives.
        assert!(matches!(
            matcher_matches(Some("run_shell|edit_file"), "edit_file", "{}"),
            Match
        ));
        assert!(matches!(
            matcher_matches(Some("run_shell, edit_file"), "run_shell", "{}"),
            Match
        ));
        assert!(matches!(
            matcher_matches(Some("run_shell|edit_file"), "grep_code", "{}"),
            NoMatch
        ));
        // Unanchored regex otherwise.
        assert!(matches!(
            matcher_matches(Some("run_.*"), "run_shell", "{}"),
            Match
        ));
        assert!(matches!(
            matcher_matches(Some("^run$"), "run", "{}"),
            Match
        ));
        assert!(matches!(
            matcher_matches(Some("^run$"), "run_shell", "{}"),
            NoMatch
        ));
        // Invalid regex falls back to exact comparison.
        assert!(matches!(
            matcher_matches(Some("([invalid"), "x", "{}"),
            NoMatch
        ));
        assert!(matches!(
            matcher_matches(Some("run_shell("), "run_shell(", "{}"),
            Match
        ));
    }

    #[test]
    fn hook_matcher_rules_evaluate_tool_and_pattern() {
        use MatcherOutcome::{Match, NoMatch};
        // CC `Tool(pattern)` rules (AgentCore `HookMatcherRule`, T11): the
        // alias `Bash` names `run_shell`, and the pattern filters on the
        // payload's `command` subject.
        assert!(matches!(
            matcher_matches(
                Some("Bash(git *)"),
                "run_shell",
                r#"{"command": "git status"}"#
            ),
            Match
        ));
        assert!(matches!(
            matcher_matches(
                Some("Bash(git *)"),
                "run_shell",
                r#"{"command": "npm install"}"#
            ),
            NoMatch
        ));
        // `: *` prefix marker: `git` matches `git` and `git …` but not
        // `gitx`.
        assert!(matches!(
            matcher_matches(
                Some("Bash(git:*)"),
                "run_shell",
                r#"{"command": "git log --oneline"}"#
            ),
            Match
        ));
        assert!(matches!(
            matcher_matches(
                Some("Bash(git:*)"),
                "run_shell",
                r#"{"command": "gitx"}"#
            ),
            NoMatch
        ));
        // Segment splitting: the rule matches any shell segment.
        assert!(matches!(
            matcher_matches(
                Some("Bash(git *)"),
                "run_shell",
                r#"{"command": "npm install && git status"}"#
            ),
            Match
        ));
        // File tools match on `file_path`; `Edit` maps to `edit_file`.
        assert!(matches!(
            matcher_matches(
                Some("Edit(**/*.rs)"),
                "edit_file",
                r#"{"file_path": "src/lib.rs"}"#
            ),
            Match
        ));
        assert!(matches!(
            matcher_matches(
                Some("Edit(**/*.rs)"),
                "edit_file",
                r#"{"file_path": "src/lib.ts"}"#
            ),
            NoMatch
        ));
        // Fail-closed: a rule with a pattern never matches with no payload.
        assert!(matches!(
            matcher_matches(Some("Bash(git *)"), "run_shell", "{}"),
            NoMatch
        ));
        // Top-level split: `Bash(git *)|Read` matches either rule.
        assert!(matches!(
            matcher_matches(
                Some("Bash(git *)|Read"),
                "read_file",
                r#"{"file_path": "x"}"#
            ),
            Match
        ));
        // A rule naming a tool that does not exist never matches (Swift
        // fail-closed): `run_(shell|cmd)` parses as tool `run_`, not a
        // regex — the group still runs, it just never fires.
        assert!(matches!(
            matcher_matches(
                Some("run_(shell|cmd)"),
                "run_shell",
                r#"{"command": "shell"}"#
            ),
            NoMatch
        ));
    }

    #[tokio::test]
    async fn dispatch_honors_matcher_and_skips_non_matching_tools() {
        let dispatcher = HookDispatcher::from_value(pre_hook("echo hit", Some("run_shell")));
        let skipped = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("read_file"), &json!({}))
            .await;
        assert!(!skipped.ran_any());
        assert_eq!(skipped.decision, Some(HookDecision::Allow));
        let matched = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(matched.runs.len(), 1);
        assert_eq!(matched.runs[0].stdout.trim(), "hit");
    }

    #[tokio::test]
    async fn empty_matcher_matches_all_tools() {
        let dispatcher = HookDispatcher::from_value(pre_hook("echo hit", None));
        for tool in ["run_shell", "read_file", "write_file"] {
            let outcome = dispatcher
                .dispatch(HookEvent::PreToolUse, Some(tool), &json!({}))
                .await;
            assert_eq!(outcome.runs.len(), 1, "empty matcher must match {tool}");
        }
    }

    // ── PreToolUse decisions ──

    #[tokio::test]
    async fn read_capped_drains_past_the_cap_and_flags_overflow() {
        // T10: a chatty child must not block in write() once the buffer is
        // full; the pipe keeps draining (discard) until EOF.
        let (mut writer, reader) = tokio::io::duplex(64 * 1024);
        let writer_task = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            writer
                .write_all(&vec![b'x'; 100_000])
                .await
                .expect("writer completes without blocking");
        });
        let (bytes, capped) = read_capped(reader).await;
        writer_task.await.expect("writer task joins");
        assert_eq!(bytes.len(), MAX_CAPTURE_BYTES);
        assert!(capped, "overflow past the cap must be flagged");
    }

    #[tokio::test]
    async fn deny_json_past_the_capture_cap_is_recorded_not_silent() {
        // T10: a deny decision written past the 64 KiB cap cannot be parsed
        // (Swift parity keeps the allow), but the overflow must be recorded
        // distinctly in errors — never an indistinguishable silent allow.
        let dispatcher = HookDispatcher::from_value(pre_hook(
            "python3 -c \"import sys; sys.stdout.write('x' * 100000); print('{\\\"decision\\\":\\\"deny\\\",\\\"reason\\\":\\\"past-the-cap\\\"}')\"",
            None,
        ));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        // Parity: no deny decision was read (JSON was past the cap) → the
        // call stays allowed, but the overflow must be visible in errors.
        assert_eq!(outcome.decision, Some(HookDecision::Allow));
        assert!(outcome.runs[0].cap_overflow);
        assert!(
            outcome
                .errors
                .iter()
                .any(|e| e.contains("cap-overflow")),
            "cap overflow must be surfaced in errors, got: {:?}",
            outcome.errors
        );
    }

    #[tokio::test]
    async fn pre_tool_deny_json_decision() {
        let dispatcher = HookDispatcher::from_value(pre_hook(
            "echo '{\"decision\":\"deny\",\"reason\":\"nope\"}'",
            None,
        ));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        // Swift `interpretPreToolOutput` appends the hook/tool suffix to the
        // parsed deny reason.
        assert_eq!(
            outcome.decision,
            Some(HookDecision::Deny {
                reason: "nope [hook:command-0 tool:run_shell]".to_string()
            })
        );
        assert_eq!(
            outcome.blocking_reason(),
            Some("nope [hook:command-0 tool:run_shell]")
        );
        assert!(outcome.is_denied());
    }

    #[tokio::test]
    async fn pre_tool_claude_style_permission_decisions() {
        // hookSpecificOutput.permissionDecision deny.
        let dispatcher = HookDispatcher::from_value(pre_hook(
            "echo '{\"hookSpecificOutput\":{\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"not allowed\"}}'",
            None,
        ));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(
            outcome.decision,
            Some(HookDecision::Deny {
                reason: "not allowed [hook:command-0 tool:run_shell]".to_string()
            })
        );
        // Top-level permissionDecision deny carries the reason + suffix.
        let dispatcher = HookDispatcher::from_value(pre_hook(
            "echo '{\"permissionDecision\":\"deny\",\"reason\":\"top-level deny\"}'",
            None,
        ));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(
            outcome.decision,
            Some(HookDecision::Deny {
                reason: "top-level deny [hook:command-0 tool:run_shell]".to_string()
            })
        );
    }

    #[tokio::test]
    async fn pre_tool_exit_two_denies_with_output_reason() {
        let dispatcher = HookDispatcher::from_value(pre_hook("echo blocked >&2; exit 2", None));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(
            outcome.decision,
            Some(HookDecision::Deny {
                reason: "blocked [hook:command-0 tool:run_shell]".to_string()
            })
        );
        // Exit 2 with no output still denies with the default reason.
        let dispatcher = HookDispatcher::from_value(pre_hook("exit 2", None));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(
            outcome.decision,
            Some(HookDecision::Deny {
                reason: "Denied by hook command-0 (exit 2) [hook:command-0 tool:run_shell]"
                    .to_string()
            })
        );
    }

    #[tokio::test]
    async fn pre_tool_nonzero_exit_fails_open_with_message() {
        let dispatcher = HookDispatcher::from_value(pre_hook("echo oops >&2; exit 3", None));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert!(!outcome.is_denied());
        assert_eq!(outcome.blocking_reason(), None);
        assert!(
            outcome
                .messages
                .iter()
                .any(|message| message == "hook command-0 exit 3: oops")
        );
    }

    #[tokio::test]
    async fn pre_tool_updated_input_and_ask_merge() {
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {"PreToolUse": [{"hooks": [
                {"command": "echo '{\"permissionDecision\":\"allow\",\"updatedInput\":{\"path\":\"rewritten.txt\"}}'"},
                {"command": "echo '{\"permissionDecision\":\"ask\"}'"}
            ]}]}
        }));
        let outcome = dispatcher
            .dispatch(
                HookEvent::PreToolUse,
                Some("run_shell"),
                &json!({"path": "a.txt"}),
            )
            .await;
        // Any `ask` wins the merge over an earlier `allow` (Swift parity).
        assert_eq!(
            outcome.decision,
            Some(HookDecision::Ask {
                reason: ASK_DEFAULT_REASON.to_string()
            })
        );
        assert_eq!(
            outcome.blocking_reason(),
            Some("Hook requested user approval before this tool can run.")
        );
        assert_eq!(
            outcome.updated_input_json.as_deref(),
            Some("{\"path\":\"rewritten.txt\"}")
        );
    }

    #[tokio::test]
    async fn pre_tool_first_deny_wins_and_later_hooks_do_not_run() {
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {"PreToolUse": [{"hooks": [
                {"command": "echo '{\"decision\":\"deny\",\"reason\":\"first\"}'"},
                {"command": "echo '{\"decision\":\"allow\"}'"}
            ]}]}
        }));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(outcome.runs.len(), 1);
        assert_eq!(
            outcome.decision,
            Some(HookDecision::Deny {
                reason: "first [hook:command-0 tool:run_shell]".to_string()
            })
        );
    }

    #[tokio::test]
    async fn pre_tool_allow_with_reason_is_non_blocking() {
        let dispatcher = HookDispatcher::from_value(pre_hook(
            "echo '{\"decision\":\"allow\",\"reason\":\"fine\"}'",
            None,
        ));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(
            outcome.decision,
            Some(HookDecision::AllowWithMessage("fine".to_string()))
        );
        assert_eq!(outcome.blocking_reason(), None);
    }

    // ── timeout / execution ──

    #[tokio::test]
    async fn hook_past_timeout_is_killed_and_fails_open() {
        let started = Instant::now();
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {"PreToolUse": [{"hooks": [{"command": "sleep 30", "timeout": 1}]}]}
        }));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert!(outcome.runs[0].timed_out);
        assert_eq!(outcome.runs[0].exit_code, None);
        assert_eq!(
            outcome.runs[0].failure.as_deref(),
            Some("timed out after 1s")
        );
        // Timeout fails open, never silently: the error is recorded.
        assert_eq!(outcome.decision, Some(HookDecision::Allow));
        assert!(
            outcome
                .errors
                .iter()
                .any(|error| error.starts_with("command-fail command-0: timed out"))
        );
        assert!(started.elapsed().as_secs() < 10);
    }

    #[tokio::test]
    async fn hook_receives_stdin_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let dispatcher =
            HookDispatcher::from_value(pre_hook("cat", Some("run_shell"))).with_cwd(dir.path());
        let args = json!({"path": "notes.txt", "offset": 1});
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &args)
            .await;
        assert_eq!(outcome.runs.len(), 1);
        let envelope: Value =
            serde_json::from_str(outcome.runs[0].stdout.trim()).expect("stdout is the envelope");
        assert_eq!(envelope["tool_name"], "run_shell");
        assert_eq!(envelope["hook_event_name"], "PreToolUse");
        assert_eq!(envelope["phase"], "pre");
        assert_eq!(envelope["cwd"], dir.path().to_string_lossy().to_string());
        let payload: Value = serde_json::from_str(envelope["payload"].as_str().unwrap()).unwrap();
        assert_eq!(payload, args);
        assert_eq!(envelope["arguments_summary"], envelope["payload"]);
        assert_eq!(envelope["result_summary"], "");
    }

    #[tokio::test]
    async fn hook_env_vars_expose_event_tool_and_name() {
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {"PreToolUse": [{"hooks": [{
                "command": "echo \"$VIBECODER_HOOK_EVENT|$VIBECODE3_HOOK_EVENT|$VIBECODER_HOOK_TOOL|$VIBECODE3_HOOK_TOOL|$VIBECODER_HOOK_NAME|$VIBECODE3_HOOK_NAME\"",
                "name": "guard"
            }]}]}
        }));
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(
            outcome.runs[0].stdout.trim(),
            "PreToolUse|PreToolUse|run_shell|run_shell|guard|guard"
        );
    }

    #[tokio::test]
    async fn relative_hook_scripts_resolve_against_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hello-hook.sh");
        std::fs::write(&script, "#!/bin/zsh\necho from-script\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let file = dir.path().join("hooks.json");
        std::fs::write(
            &file,
            serde_json::to_string(&pre_hook("hello-hook.sh", None)).unwrap(),
        )
        .unwrap();
        let dispatcher = HookDispatcher::load_config(&file);
        let outcome = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(outcome.runs.len(), 1);
        assert_eq!(outcome.runs[0].stdout.trim(), "from-script");
    }

    // ── deny-tools.txt ──

    #[tokio::test]
    async fn deny_tools_txt_blocks_matching_tools_only() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        std::fs::write(
            &file,
            serde_json::to_string(&pre_hook("echo hi", None)).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("deny-tools.txt"),
            "# blocked tools\nrun_shell  # inline comment\n",
        )
        .unwrap();
        let dispatcher = HookDispatcher::load_config(&file);
        assert_eq!(dispatcher.deny_tools(), &["run_shell".to_string()]);
        let denied = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("run_shell"), &json!({}))
            .await;
        assert_eq!(
            denied.decision,
            Some(HookDecision::Deny {
                reason: "Denied by project hook deny-tools.txt: run_shell".to_string()
            })
        );
        assert!(!denied.ran_any());
        // Other tools still run their hooks.
        let allowed = dispatcher
            .dispatch(HookEvent::PreToolUse, Some("read_file"), &json!({}))
            .await;
        assert_eq!(allowed.runs.len(), 1);
        assert_eq!(allowed.decision, Some(HookDecision::Allow));
    }

    #[tokio::test]
    async fn deny_tools_txt_star_denies_everything() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        std::fs::write(
            &file,
            serde_json::to_string(&pre_hook("echo hi", None)).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.path().join("deny-tools.txt"), "*\n").unwrap();
        let dispatcher = HookDispatcher::load_config(&file);
        for tool in ["run_shell", "read_file", "edit_file"] {
            let outcome = dispatcher
                .dispatch(HookEvent::PreToolUse, Some(tool), &json!({}))
                .await;
            assert!(outcome.is_denied(), "deny-tools '*' must deny {tool}");
        }
    }

    // ── informational events ──

    #[tokio::test]
    async fn post_tool_use_is_informational_but_captures_everything() {
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {"PostToolUse": [{"hooks": [
                {"command": "echo '{\"decision\":\"deny\",\"reason\":\"nope\"}'"},
                {"command": "echo second"}
            ]}]}
        }));
        let outcome = dispatcher
            .dispatch(
                HookEvent::PostToolUse,
                Some("run_shell"),
                &json!("result text"),
            )
            .await;
        // Informational: no engine-facing decision for PostToolUse.
        assert_eq!(outcome.decision, None);
        assert_eq!(outcome.blocking_reason(), None);
        // First deny wins (the second hook never runs), output captured.
        assert_eq!(outcome.runs.len(), 1);
        assert!(outcome.runs[0].stdout.contains("nope"));
        // `parseDecisionJSON` carries the bare reason; the suffix is only
        // added on the exit-2 path (Swift `interpretCommandOutput`).
        assert!(outcome.messages.iter().any(|message| message == "nope"));
        assert!(outcome.summary.contains("post run_shell result text"));
    }

    #[tokio::test]
    async fn session_and_prompt_events_run_hooks_with_empty_tool_name() {
        let dir = tempfile::tempdir().unwrap();
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {
                "SessionStart": [{"hooks": [{"command": "cat"}]}],
                "UserPromptSubmit": [{"hooks": [{"command": "cat"}]}]
            }
        }))
        .with_cwd(dir.path());
        let start = dispatcher
            .dispatch(HookEvent::SessionStart, None, &json!(""))
            .await;
        assert_eq!(start.runs.len(), 1);
        let envelope: Value = serde_json::from_str(start.runs[0].stdout.trim()).unwrap();
        assert_eq!(envelope["tool_name"], "");
        assert_eq!(envelope["hook_event_name"], "SessionStart");
        assert_eq!(envelope["phase"], "SessionStart");
        assert!(start.summary.contains("session_start SessionStart"));

        let prompt = dispatcher
            .dispatch(HookEvent::UserPromptSubmit, None, &json!("fix the tests"))
            .await;
        assert_eq!(prompt.runs.len(), 1);
        let envelope: Value = serde_json::from_str(prompt.runs[0].stdout.trim()).unwrap();
        assert_eq!(envelope["prompt"], "fix the tests");
        assert_eq!(envelope["payload"], "fix the tests");
        assert_eq!(envelope["hook_event_name"], "UserPromptSubmit");
    }

    #[tokio::test]
    async fn stop_parses_continue_and_additional_context() {
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {"Stop": [{"hooks": [{
                "command": "echo '{\"continue\":true,\"additionalContext\":\"more work\"}'"
            }]}]}
        }));
        let outcome = dispatcher
            .dispatch(HookEvent::Stop, None, &json!("turn completed"))
            .await;
        assert_eq!(outcome.decision, None);
        assert!(outcome.stop_should_continue);
        assert_eq!(outcome.additional_context.as_deref(), Some("more work"));
        assert!(dispatcher.should_continue_after_stop(&outcome, 0));
        assert!(!dispatcher.should_continue_after_stop(&outcome, MAX_STOP_CONTINUATIONS));
        // Continuation without context is not honored (Swift parity).
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {"Stop": [{"hooks": [{
                "command": "echo '{\"continue\":true}'"
            }]}]}
        }));
        let outcome = dispatcher
            .dispatch(HookEvent::Stop, None, &json!("turn completed"))
            .await;
        assert!(outcome.stop_should_continue);
        assert!(!dispatcher.should_continue_after_stop(&outcome, 0));
    }

    #[tokio::test]
    async fn stop_deny_is_captured_informationally() {
        let dispatcher = HookDispatcher::from_value(json!({
            "hooks": {"Stop": [{"hooks": [
                {"command": "echo '{\"decision\":\"deny\",\"reason\":\"hold\"}'"},
                {"command": "echo second"}
            ]}]}
        }));
        let outcome = dispatcher
            .dispatch(HookEvent::Stop, None, &json!("turn completed"))
            .await;
        assert_eq!(outcome.decision, None);
        assert!(!outcome.stop_should_continue);
        assert_eq!(outcome.runs.len(), 1);
        assert!(
            outcome
                .messages
                .iter()
                .any(|message| message == "hold [hook:command-0 tool:Stop]")
        );
    }

    // ── unported behavior is explicit ──

    #[tokio::test]
    async fn rule_matcher_evaluates_tool_and_pattern() {
        // T11: `Bash(git *)` is a rule, not a skip — the hook runs when
        // the payload command matches and stays quiet otherwise.
        let dispatcher = HookDispatcher::from_value(pre_hook("echo git-hit", Some("Bash(git *)")));
        let matched = dispatcher
            .dispatch(
                HookEvent::PreToolUse,
                Some("run_shell"),
                &json!({"command": "git status"}),
            )
            .await;
        assert_eq!(matched.runs.len(), 1);
        assert_eq!(matched.runs[0].stdout.trim(), "git-hit");
        assert!(matched.unported.is_empty());

        let missed = dispatcher
            .dispatch(
                HookEvent::PreToolUse,
                Some("run_shell"),
                &json!({"command": "npm install"}),
            )
            .await;
        assert!(!missed.ran_any());
        assert!(missed.unported.is_empty());
    }

    // ── wire names ──

    #[test]
    fn hook_event_wire_names_and_aliases() {
        assert_eq!(
            serde_json::to_value(HookEvent::PreToolUse).unwrap(),
            json!("PreToolUse")
        );
        assert_eq!(
            serde_json::to_value(HookEvent::SessionStart).unwrap(),
            json!("SessionStart")
        );
        let cases = [
            ("SessionStart", HookEvent::SessionStart),
            ("sessionStart", HookEvent::SessionStart),
            ("session_start", HookEvent::SessionStart),
            ("UserPromptSubmit", HookEvent::UserPromptSubmit),
            ("userPromptSubmit", HookEvent::UserPromptSubmit),
            ("beforeSubmitPrompt", HookEvent::UserPromptSubmit),
            ("PreToolUse", HookEvent::PreToolUse),
            ("preToolUse", HookEvent::PreToolUse),
            ("pre_tool_use", HookEvent::PreToolUse),
            ("pre", HookEvent::PreToolUse),
            ("PostToolUse", HookEvent::PostToolUse),
            ("postToolUse", HookEvent::PostToolUse),
            ("post", HookEvent::PostToolUse),
            ("Stop", HookEvent::Stop),
            ("stop", HookEvent::Stop),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                serde_json::from_value::<HookEvent>(json!(raw)).unwrap(),
                expected,
                "alias {raw}"
            );
        }
        assert_eq!(HookEvent::PostToolUse.as_str(), "PostToolUse");
        assert_eq!(HookEvent::Stop.as_str(), "Stop");
    }
}
