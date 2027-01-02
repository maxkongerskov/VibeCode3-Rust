//! In-process agent session: protocol/v0 commands in, events out.
//!
//! This replaces the Swift `vibecode2-headless` sidecar for the Tauri build.
//! The Tauri host owns the session registry (one `HarnessSession` per chat
//! key) and calls these methods directly; no child process, pipe or Swift
//! engine is involved.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use sha2::{Digest, Sha256};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vibe_protocol::{
    ApprovalDecision, BackendConfig, BrowserSettings, CheckpointInfo, ComputerUseSettings,
    EngineFile, EngineReport, EngineSettings, EventMessage, ExecutionMode, HookSpec,
    MCPServerSpec, MemorySettings, ModelSpec, PatchDecision, PermissionRule, SkillState,
    ToolCall as ProtocolToolCall, ToolResult as ProtocolToolResult, ToolState, TurnOutcome,
    UserAttachment,
};

use crate::backend::{
    http_client, load_image_payload, model_descriptor, stream_completion, validate_backend_url,
    BackendError, ChatRequest, StreamDelta,
};
use crate::checkpoints::CheckpointStore;
use crate::compaction::{
    active_messages, apply_compaction, compact_history, estimate_tokens, prepare_tokens,
    retention_tokens, safe_cut_index, summarize_with_model, trigger_tokens, CompactionResult,
    HeldCompactionSummary,
};
use crate::conversation::{iso8601_from_reference, ChatImagePayload, ChatMessage, PortableHistory, Role};
use crate::journal::{self, TurnJournal};
use crate::interaction::{ApprovalPrompt, ApprovalSettle, InteractionDesk};
use crate::memory::{engine_memory_root, MemoryBackend};
use crate::permissions::{authorize, PolicyDecision, PolicyInput, ToolPermissionKind};
use crate::prompt::{assemble_system_prompt, PromptInput};
use crate::skills::{self, DiscoveredSkill};
use crate::thinking::{detect_thinking, ThinkingRequest};
use crate::tools::{
    execute_tool, permission_for, tool_catalog, tool_schemas_with_unlocked, Plan, ToolOutcome,
    ToolRuntime,
};

pub trait EventSink: Send + Sync {
    fn emit(&self, event: EventMessage);
}

pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn emit(&self, _event: EventMessage) {}
}

#[derive(Debug, Clone, Default)]
pub struct EngineExitInfo {
    pub code: Option<i32>,
    pub signal: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub enum EngineError {
    BadRequest(String),
    UnsupportedBackend(String),
    InvalidState(String),
    Internal(String),
}

impl EngineError {
    pub fn code(&self) -> &'static str {
        match self {
            EngineError::BadRequest(_) => "bad_request",
            EngineError::UnsupportedBackend(_) => "unsupported_backend",
            EngineError::InvalidState(_) => "invalid_state",
            EngineError::Internal(_) => "internal",
        }
    }
    pub fn message(&self) -> &str {
        match self {
            EngineError::BadRequest(message)
            | EngineError::UnsupportedBackend(message)
            | EngineError::InvalidState(message)
            | EngineError::Internal(message) => message,
        }
    }
}

/// Whether the harness can encode thinking effort for this model.
pub fn thinking_supported(model: &ModelSpec) -> bool {
    detect_thinking(model).is_some()
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for EngineError {}

pub struct SessionOptions {
    pub session_id: String,
    pub project_root: PathBuf,
    pub main_checkout: Option<PathBuf>,
    pub backend: BackendConfig,
    pub model: ModelSpec,
    pub permission: ExecutionMode,
    pub effort: Option<vibe_protocol::ThinkingEffort>,
    pub rules: Vec<PermissionRule>,
    pub engine: EngineSettings,
    pub history: Option<String>,
    pub store_dir: PathBuf,
    /// Workspace write fence for shell commands (the app's sandbox setting).
    pub sandbox: bool,
    pub sink: Arc<dyn EventSink>,
    pub client: Option<reqwest::Client>,
}

#[derive(Debug, Clone)]
struct EnginePrefs {
    tools: HashMap<String, bool>,
    skills: HashMap<String, bool>,
    hooks: Vec<HookSpec>,
    mcp: Vec<MCPServerSpec>,
    memory: MemorySettings,
    browser: BrowserSettings,
    computer_use: ComputerUseSettings,
}

impl EnginePrefs {
    fn defaults() -> Self {
        Self {
            tools: HashMap::new(),
            skills: HashMap::new(),
            hooks: Vec::new(),
            mcp: Vec::new(),
            memory: MemorySettings {
                enabled: false,
                inject_project_memory: true,
                consolidate: false,
                dream_llm: None,
            },
            browser: BrowserSettings {
                enabled: false,
                allowed_hosts: Vec::new(),
            },
            computer_use: ComputerUseSettings {
                default_app_access: vibe_protocol::ComputerUseAccess::Allow,
                apps: Vec::new(),
            },
        }
    }

    /// True when the session's MCP prefs include an enabled `cua_driver`
    /// server — the exact computation of Swift `Sidecar.hasCua`
    /// (`engine.mcp.contains { $0.id == "cua_driver" && $0.enabled }`).
    fn has_cua_driver(&self) -> bool {
        self.mcp
            .iter()
            .any(|server| server.id == crate::cua::CUA_SERVER_ID && server.enabled)
    }
}

struct ActiveTurn {
    id: String,
    cancel: CancellationToken,
    journal: Option<Arc<TurnJournal>>,
}

struct SessionState {
    backend: BackendConfig,
    model: ModelSpec,
    permission: ExecutionMode,
    effort: Option<vibe_protocol::ThinkingEffort>,
    rules: Vec<PermissionRule>,
    prefs: EnginePrefs,
    messages: Vec<ChatMessage>,
    active_turn: Option<ActiveTurn>,
    pending_steers: Vec<String>,
    always_allow: HashSet<String>,
    never_allow: HashSet<String>,
    /// Swift `Conversation.unlockedDeferredTools`: deferred tool names
    /// revealed by `tool_search` for this session. Schema assemblies
    /// include them from the unlock onward; other sessions never see them.
    unlocked_deferred_tools: HashSet<String>,
    checkpoints: CheckpointStore,
    read_paths: Arc<Mutex<HashSet<PathBuf>>>,
    plan: Arc<Mutex<Option<Plan>>>,
    scope: String,
    resumable_turn_id: Option<String>,
    compacting: bool,
    /// Held pre-generated compaction summary (Swift `heldCompaction`),
    /// swapped in at trigger time while its prefix fingerprint matches.
    held_compaction: Option<HeldCompactionSummary>,
    /// Token of the in-flight background prepare (Swift
    /// `backgroundCompactionToken`); a mismatched token abandons the
    /// result. `Some` also marks "a prepare is running".
    compaction_prepare_token: Option<String>,
}

pub struct HarnessSession {
    id: String,
    jobs: Arc<crate::jobs::BackgroundJobs>,
    /// Terminal background-job rows persisted under the workspace (sidecar JobHistory).
    job_history: Mutex<Vec<crate::jobhistory::DeskJobRecord>>,
    workspace: PathBuf,
    project_root: PathBuf,
    main_checkout: Option<PathBuf>,
    store_dir: PathBuf,
    sandbox: bool,
    sink: Arc<dyn EventSink>,
    client: reqwest::Client,
    interaction: Arc<InteractionDesk>,
    hooks: Arc<crate::hooks::HookDispatcher>,
    /// MCP OAuth coordinator for this session's HTTP/SSE servers. The
    /// Tauri shell drives the (browser-less) flow through
    /// [`HarnessSession::mcp_oauth`] — status via `is_authenticated`,
    /// the interactive flow via `begin_authorization` /
    /// `complete_authorization`. Shell UI integration itself is out of
    /// scope here.
    mcp_oauth: Arc<crate::mcp_oauth::McpOAuthCoordinator>,
    /// Cross-turn MCP pool holder (Swift `MCPSessionHolder`): consecutive
    /// turns reuse the connected pool instead of re-spawning stdio
    /// servers and re-running tools/list on every send.
    mcp_holder: Arc<crate::mcp_oauth::McpSessionHolder>,
    /// W10: out-of-turn degradation notices (unreadable SKILL.md skips)
    /// buffered for the next `inspect_capabilities` report after being
    /// emitted on the sink. Drained on read.
    diagnostics: Mutex<Vec<String>>,
    /// Host browser driver slot (Swift `BrowserUseRuntime.install` /
    /// `syncBrowserDriver`): the Tauri shell injects its wry/WKWebView
    /// driver (`src-tauri/src/browser.rs`, `WryBrowserDriver`) here when
    /// the project's browsing switch is on; a settings update that
    /// leaves browsing off clears it. `None` makes every `browser_*`
    /// tool fail closed with the explicit no-driver error (see the
    /// `browser` module docs) — the shell's driver is the only
    /// implementation that fills the slot today.
    browser_driver: Mutex<Option<Arc<dyn crate::browser::BrowserDriver>>>,
    /// Host plan-approval reviewer slot (Swift
    /// `ToolContext.planApprovalReviewer`, installed by the host at
    /// bootstrap). `None` — the VibeCode2 sidecar default — makes
    /// `exit_plan_mode` auto-approve.
    plan_approval_reviewer: Mutex<Option<Arc<dyn crate::planmode::PlanApprovalReviewer>>>,
    /// Handle of the in-flight prepare-ahead compaction summary task (Swift
    /// `backgroundCompactionTask`). Only used to await or abort it; the
    /// authoritative in-flight marker is `SessionState
    /// .compaction_prepare_token`.
    background_compaction: Mutex<Option<tokio::task::JoinHandle<()>>>,
    state: Mutex<SessionState>,
}

#[derive(Clone)]
struct TurnSnapshot {
    backend: BackendConfig,
    model: ModelSpec,
    permission: ExecutionMode,
    rules: Vec<PermissionRule>,
    disabled_tools: HashSet<String>,
    memory_inject: bool,
    memory_enabled: bool,
    dream_enabled: bool,
    /// Opt-in LLM dream consolidation (Swift `dreamLLMEnabled` — a product
    /// addition here: the shipped Swift never exposed a settings toggle).
    dream_llm: bool,
    sandbox_on: bool,
    skills: Vec<DiscoveredSkill>,
    effort: Option<vibe_protocol::ThinkingEffort>,
    mcp_servers: Vec<crate::mcp::McpServerConfig>,
    /// The project's browsing policy for this turn. The sidecar re-reads
    /// the policy on every tool call; the harness snapshots it at turn
    /// start like every other setting (see the `browser` module docs).
    browser: BrowserSettings,
    /// Per-app computer-use policy threaded into the cua gate
    /// (Swift `EnginePreferences.computerUse`).
    computer_use: ComputerUseSettings,
    /// Swift `Sidecar.hasCua` — an enabled `cua_driver` server is present.
    has_cua_driver: bool,
}

fn absolute_workspace(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn bool_from_toggles(toggles: &[vibe_protocol::ToolToggle], catalog: &[(&str, &str, ToolPermissionKind)]) -> Result<HashMap<String, bool>, EngineError> {
    let mut next = HashMap::new();
    for toggle in toggles {
        let name = toggle.name.trim();
        if name.is_empty() || !catalog.iter().any(|(known, _, _)| *known == name) {
            return Err(EngineError::BadRequest(format!("invalid tool name: {}", toggle.name)));
        }
        next.insert(name.to_string(), toggle.enabled);
    }
    Ok(next)
}

fn session_backend_valid(backend: &BackendConfig) -> Result<(), EngineError> {
    if let Some(raw) = backend.base_url.as_deref().filter(|url| !url.trim().is_empty()) {
        validate_backend_url(raw, Some(backend.kind))
            .map_err(EngineError::BadRequest)?;
    }
    Ok(())
}

fn compute_scope(
    session_id: &str,
    workspace: &Path,
    main_checkout: Option<&Path>,
    backend: &BackendConfig,
    model_id: &str,
    permission: ExecutionMode,
    effort: Option<vibe_protocol::ThinkingEffort>,
    rules: &[PermissionRule],
    prefs: &EnginePrefs,
) -> String {
    let sorted_bool_map = |map: &HashMap<String, bool>| -> BTreeMap<String, bool> {
        map.iter().map(|(key, value)| (key.clone(), *value)).collect()
    };
    let components = serde_json::json!([
        session_id,
        workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf()).to_string_lossy(),
        main_checkout
            .map(|path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().to_string()),
        serde_json::to_value(backend.kind).unwrap_or(Value::Null),
        backend.base_url.clone(),
        serde_json::to_value(permission).unwrap_or(Value::Null),
        serde_json::to_value(effort).unwrap_or(Value::Null),
        model_id,
        serde_json::to_value(rules).unwrap_or(Value::Null),
        sorted_bool_map(&prefs.tools),
        sorted_bool_map(&prefs.skills),
        serde_json::to_value(&prefs.hooks).unwrap_or(Value::Null),
        serde_json::to_value(&prefs.mcp).unwrap_or(Value::Null),
        serde_json::to_value(&prefs.memory).unwrap_or(Value::Null),
        serde_json::to_value(&prefs.browser).unwrap_or(Value::Null),
        serde_json::to_value(&prefs.computer_use).unwrap_or(Value::Null),
    ]);
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(&components).unwrap_or_default());
    hex::encode(hasher.finalize())
}

impl HarnessSession {
    pub fn new(options: SessionOptions) -> Result<Arc<Self>, EngineError> {
        let session_id = options.session_id.trim().to_string();
        if session_id.is_empty() {
            return Err(EngineError::BadRequest("sessionId must not be empty".into()));
        }
        let model_id = options.model.id.trim().to_string();
        if model_id.is_empty() {
            return Err(EngineError::BadRequest("model.id must not be empty".into()));
        }
        if !options.project_root.is_absolute() {
            return Err(EngineError::BadRequest(
                "projectRoot must be an absolute path".into(),
            ));
        }
        if !options.project_root.is_dir() {
            return Err(EngineError::BadRequest(format!(
                "projectRoot is not an existing directory: {}",
                options.project_root.display()
            )));
        }
        session_backend_valid(&options.backend)?;
        let history = PortableHistory::parse(options.history.as_deref())
            .map_err(EngineError::BadRequest)?;
        let workspace = absolute_workspace(&options.project_root);
        let main_checkout = options.main_checkout.map(|path| absolute_workspace(&path));
        let project_root = main_checkout
            .clone()
            .unwrap_or_else(|| workspace.clone());
        let checkpoints = CheckpointStore::new(&options.store_dir, &workspace);

        // Hook dispatcher: empty by default; loads the desk-written
        // `<store_dir>/engine/hooks.json` when present (AgentCore
        // `EngineHooks` format). The engine owns the path.
        let hooks = Arc::new(
            crate::hooks::HookDispatcher::load_config(
                options.store_dir.join("engine").join("hooks.json"),
            )
            .with_cwd(workspace.clone()),
        );

        let mut prefs = EnginePrefs::defaults();
        // Apply the initial engine settings with the same validation as a
        // settings.update (unknown tool names fail session.start closed).
        apply_settings_patch(&mut prefs, &options.engine, &workspace, &project_root)
            .map_err(EngineError::BadRequest)?;

        let mut model = options.model;
        model.id = model_id;

        let scope = compute_scope(
            &session_id,
            &workspace,
            main_checkout.as_deref(),
            &options.backend,
            &model.id,
            options.permission,
            options.effort,
            &options.rules,
            &prefs,
        );
        journal::reconcile_unfinished(&options.store_dir, &session_id);
        let resumable_turn_id = if options.sandbox {
            journal::resumable(&options.store_dir, &session_id, &scope, None)
                .map(|point| point.turn_id)
        } else {
            None
        };

        let state = SessionState {
            backend: options.backend,
            model,
            permission: options.permission,
            effort: options.effort,
            rules: options.rules,
            prefs,
            messages: history.messages,
            active_turn: None,
            pending_steers: Vec::new(),
            always_allow: HashSet::new(),
            never_allow: HashSet::new(),
            unlocked_deferred_tools: HashSet::new(),
            checkpoints,
            read_paths: Arc::new(Mutex::new(HashSet::new())),
            plan: Arc::new(Mutex::new(None)),
            scope,
            resumable_turn_id,
            compacting: false,
            held_compaction: None,
            compaction_prepare_token: None,
        };

        let jobs = Arc::new(crate::jobs::BackgroundJobs::new());
        jobs.set_wake_sink(Arc::clone(&options.sink));

        // Reopen durable job history for this chat; rows left "running" by a
        // dead process become failed + interrupted (sidecar session.start).
        let now_iso = iso8601_from_reference(crate::conversation::now_reference_seconds());
        let loaded_history = crate::jobhistory::load(&workspace, &session_id);
        let (history, repaired_any) =
            crate::jobhistory::repair_running(loaded_history, &now_iso);
        if repaired_any {
            let _ = crate::jobhistory::save(&history, &workspace, &session_id);
        }

        // MCP OAuth coordinator + cross-turn pool holder. Token store
        // lives under the session store dir (the harness adaptation of
        // Swift's ~/.vibecoder path — see mcp_oauth's module docs).
        let mcp_oauth = Arc::new(crate::mcp_oauth::McpOAuthCoordinator::new(
            crate::mcp_oauth::McpTokenStore::default_path(&options.store_dir),
        ));
        let mcp_holder = Arc::new(crate::mcp_oauth::McpSessionHolder::new(Some(Arc::clone(
            &mcp_oauth,
        ))));

        let session = Arc::new(Self {
            id: session_id,
            jobs,
            job_history: Mutex::new(history),
            workspace: workspace.clone(),
            project_root,
            main_checkout,
            store_dir: options.store_dir,
            sandbox: options.sandbox,
            sink: Arc::clone(&options.sink),
            client: options.client.unwrap_or_else(http_client),
            interaction: Arc::new(InteractionDesk::new()),
            hooks,
            mcp_oauth,
            mcp_holder,
            browser_driver: Mutex::new(None),
            plan_approval_reviewer: Mutex::new(None),
            background_compaction: Mutex::new(None),
            state: Mutex::new(state),
            diagnostics: Mutex::new(Vec::new()),
        });
        // W10: degradation that happens outside a turn (unreadable
        // SKILL.md, corrupt memory index) has no event stream to ride —
        // surface it through the report and drain it.
        session.report_skill_discovery_skips();
        // T11: hook config load notes (unparsable groups, missing scripts)
        // are surfaced at session start instead of being dead letters.
        session.report_hook_load_notes();
        Ok(session)
    }

    /// T11: hook-config load notes are emitted on the session sink and
    /// buffered for `inspect_capabilities` to append to its report — a
    /// broken hook configuration must be discoverable, never silent.
    fn report_hook_load_notes(&self) {
        for note in self.hooks.load_notes() {
            self.emit(EventMessage::Info {
                message: format!("hook config: {note}"),
            });
            let mut buffer = self
                .diagnostics
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            buffer.push(format!("hook config: {note}"));
        }
    }

    /// W10: discovery skips from session construction and settings reads
    /// are emitted on the session sink (a turn's `Info` stream) and
    /// buffered for `inspect_capabilities` to append to its report.
    fn report_skill_discovery_skips(&self) {
        let (_, skips) = crate::skills::discover_in_public(
            &self.workspace,
            Some(self.project_root.as_path()),
            self.state
                .lock()
                .map(|state| state.prefs.has_cua_driver())
                .unwrap_or(false),
        );
        for message in skips {
            self.emit(EventMessage::Info { message: message.clone() });
            let mut buffer = self
                .diagnostics
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            buffer.push(message);
        }
    }

    /// Drain buffered out-of-turn diagnostics (discovery skips). Each
    /// message is delivered exactly once: on the sink at buffer time and
    /// here in report form afterwards.
    fn drain_diagnostics(&self) -> Vec<String> {
        let mut buffer = self
            .diagnostics
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        std::mem::take(&mut *buffer)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn has_active_turn(&self) -> bool {
        match self.state.lock() {
            Ok(state) => state.active_turn.is_some(),
            // W5: a poisoned lock fabricating "idle" could start a second
            // turn while one runs. Fail closed — report busy.
            Err(_) => true,
        }
    }

    /// Audit F13: eviction used only `has_active_turn`, so a chat with a
    /// running background job or an open approval row was evicted as
    /// "idle". Busy means any of the three: an active turn, a running
    /// job, or a pending interaction row. A session whose rows have all
    /// settled (stale) is evictable again.
    pub fn is_busy_for_eviction(&self) -> bool {
        self.has_active_turn() || self.has_running_jobs() || self.has_pending_interaction()
    }

    pub fn has_running_jobs(&self) -> bool {
        self.jobs.has_running()
    }

    pub fn has_pending_interaction(&self) -> bool {
        self.interaction.has_pending()
    }

    /// Inject (or remove) the host browser driver (Swift
    /// `BrowserUseRuntime.install` / `resetInstalled`, driven by the
    /// sidecar's `syncBrowserDriver`). The shell injects when the
    /// project's browsing switch is on; a settings update that leaves
    /// browsing off clears the slot itself, so the shell re-injects when
    /// browsing comes back on.
    pub fn set_browser_driver(&self, driver: Option<Arc<dyn crate::browser::BrowserDriver>>) {
        if let Ok(mut slot) = self.browser_driver.lock() {
            *slot = driver;
        }
    }

    /// The currently injected host browser driver, if any.
    pub fn browser_driver(&self) -> Option<Arc<dyn crate::browser::BrowserDriver>> {
        self.browser_driver.lock().ok().and_then(|slot| slot.clone())
    }

    /// Install (or remove) the host plan-approval reviewer for
    /// `exit_plan_mode` (Swift `PlanApprovalReviewer`, handed to
    /// `AgentRunBootstrap.prepareChatRun`). `None` — the sidecar default —
    /// auto-approves every plan; a reviewer receives the complete plan text
    /// and its verdict gates the mode-switch extras.
    pub fn set_plan_approval_reviewer(
        &self,
        reviewer: Option<Arc<dyn crate::planmode::PlanApprovalReviewer>>,
    ) {
        if let Ok(mut slot) = self.plan_approval_reviewer.lock() {
            *slot = reviewer;
        }
    }

    /// The currently installed plan-approval reviewer, if any.
    pub fn plan_approval_reviewer(&self) -> Option<Arc<dyn crate::planmode::PlanApprovalReviewer>> {
        self.plan_approval_reviewer
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// The session's interaction desk (Swift `SessionBrowserDriver.desk`):
    /// the shell's browser driver walks the same approval flow as shell
    /// tools, so it needs the very desk the engine resolves rows on.
    pub fn interaction(&self) -> &Arc<InteractionDesk> {
        &self.interaction
    }

    /// The session's event sink — the shell's browser driver raises its
    /// approval rows and blocked-visit lines through the same channel the
    /// engine emits every other event on.
    pub fn sink(&self) -> &Arc<dyn EventSink> {
        &self.sink
    }

    /// The project root the session runs in (Swift `Convo.projectRoot`) —
    /// the shell's browser driver reports it on approval rows.
    pub fn project_root_path(&self) -> &std::path::Path {
        &self.project_root
    }

    /// Stable hash of the configuration that owns a recovery point.
    pub fn recovery_scope(&self) -> String {
        self.state
            .lock()
            .map(|state| state.scope.clone())
            .unwrap_or_default()
    }

    pub fn resumable_turn_id(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.resumable_turn_id.clone())
    }

    fn refresh_scope(&self, state: &mut SessionState) {
        state.scope = compute_scope(
            &self.id,
            &self.workspace,
            self.main_checkout.as_deref(),
            &state.backend,
            &state.model.id,
            state.permission,
            state.effort,
            &state.rules,
            &state.prefs,
        );
    }

    fn block_active_resume(state: &mut SessionState) {
        if let Some(active) = state.active_turn.as_ref() {
            if let Some(journal) = &active.journal {
                journal.block_resume();
            }
        }
        state.resumable_turn_id = None;
    }

    fn emit(&self, event: EventMessage) {
        self.sink.emit(event);
    }

    pub fn inspect_capabilities(&self) -> EngineReport {
        let (prefs, model) = match self.state.lock() {
            Ok(state) => (state.prefs.clone(), state.model.clone()),
            Err(_) => (EnginePrefs::defaults(), ModelSpec { id: "unknown".into(), display_name: None, context_length: None, parameter_count_b: None, supports_tools: None, supports_thinking: None, supports_vision: None, family: None, quantization: None, compatibility: None }),
        };
        let (discovered, skips) = crate::skills::discover_in_public(
            &self.workspace,
            Some(self.project_root.as_path()),
            prefs.has_cua_driver(),
        );
        // W10: a report that silently omitted an unreadable skill would
        // mislead the UI's skills surface — emit the skip on the sink and
        // buffer it for this report's `diagnostics`.
        for message in skips {
            self.emit(EventMessage::Info { message: message.clone() });
            let mut buffer = self
                .diagnostics
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            buffer.push(message);
        }
        let mut tools: Vec<ToolState> = tool_catalog()
            .into_iter()
            // Sidecar EnginePreferences.report: the browser verbs are in
            // the catalog, but the report offers them only in a project
            // whose browsing switch is on.
            .filter(|(name, _, _)| {
                !crate::browser::is_browser_tool_name(name) || prefs.browser.enabled
            })
            .map(|(name, _, _)| {
                let browser_tool = crate::browser::is_browser_tool_name(name);
                ToolState {
                    name: name.to_string(),
                    enabled: prefs.tools.get(name).copied().unwrap_or(true),
                    // Browser verbs are AgentCore builtins outside the
                    // "Recommended" set (Swift ToolOffer.recommendedNames);
                    // they default on while browsing is enabled.
                    recommended: !browser_tool,
                    group: Some(if browser_tool { "browser".into() } else { "core".into() }),
                }
            })
            .collect();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        let _ = model;
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let mut files = vec![
            EngineFile {
                kind: "hooks".into(),
                path: self
                    .store_dir
                    .join("engine")
                    .join("hooks.json")
                    .to_string_lossy()
                    .to_string(),
                exists: self
                    .hooks
                    .config_path()
                    .map(|path| path.exists())
                    .unwrap_or(false),
            },
            EngineFile {
                kind: "permissions".into(),
                path: self.workspace.join(".vibecoder/permissions.json").to_string_lossy().to_string(),
                exists: self.workspace.join(".vibecoder/permissions.json").exists(),
            },
            EngineFile {
                kind: "instructions".into(),
                path: self.workspace.join(".agentos/instructions.md").to_string_lossy().to_string(),
                exists: self.workspace.join(".agentos/instructions.md").exists(),
            },
            EngineFile {
                kind: "memory".into(),
                path: self.workspace.join("MEMORY.md").to_string_lossy().to_string(),
                exists: self.workspace.join("MEMORY.md").exists(),
            },
            EngineFile {
                kind: "decisions".into(),
                path: self.workspace.join("DECISIONS.md").to_string_lossy().to_string(),
                exists: self.workspace.join("DECISIONS.md").exists(),
            },
            EngineFile {
                kind: "project-skills".into(),
                path: self.workspace.join(".vibecoder/skills").to_string_lossy().to_string(),
                exists: self.workspace.join(".vibecoder/skills").exists(),
            },
            EngineFile {
                kind: "user-skills".into(),
                path: home.join(".vibecoder/skills").to_string_lossy().to_string(),
                exists: home.join(".vibecoder/skills").exists(),
            },
            EngineFile {
                kind: "project-mcp".into(),
                path: self.workspace.join(".mcp.json").to_string_lossy().to_string(),
                exists: self.workspace.join(".mcp.json").exists(),
            },
            EngineFile {
                kind: "user-mcp".into(),
                path: home.join(".vibecoder/mcp.json").to_string_lossy().to_string(),
                exists: home.join(".vibecoder/mcp.json").exists(),
            },
        ];
        for skill in &discovered {
            files.push(EngineFile {
                kind: "skill".into(),
                path: skill.file_path.to_string_lossy().to_string(),
                exists: skill.file_path.exists(),
            });
        }
        EngineReport {
            tools,
            hooks: prefs.hooks,
            skills: discovered
                .iter()
                .map(|skill| SkillState {
                    id: skill.name.clone(),
                    name: skill.name.clone(),
                    description: if skill.description.is_empty() {
                        None
                    } else {
                        Some(skill.description.clone())
                    },
                    scope: skill.scope,
                    model_invocable: skill.model_invocable,
                    path: skill.file_path.to_string_lossy().to_string(),
                    managed: skill.managed,
                })
                .collect(),
            mcp: prefs.mcp,
            memory: prefs.memory,
            browser: prefs.browser,
            computer_use: prefs.computer_use,
            files,
            diagnostics: {
                let drained = self.drain_diagnostics();
                if drained.is_empty() {
                    None
                } else {
                    Some(drained)
                }
            },
        }
    }

    pub fn update_settings(&self, patch: &EngineSettings) -> Result<EngineReport, EngineError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| EngineError::Internal("session state is unavailable".into()))?;
        let mut next = state.prefs.clone();
        apply_settings_patch(&mut next, patch, &self.workspace, &self.project_root)
            .map_err(EngineError::BadRequest)?;
        // Persist skill toggles on disk so they survive a relaunch.
        if let Some(switches) = patch.skills.as_ref() {
            // W10: the discovery here also collects unreadable-SKILL.md
            // skips; the report this update returns emits them (on the sink
            // and in `diagnostics`) via `inspect_capabilities` — emitting
            // twice would be noise.
            let (discovered, _) = crate::skills::discover_in_public(
                &self.workspace,
                Some(self.project_root.as_path()),
                next.has_cua_driver(),
            );
            for toggle in switches {
                let id = toggle.id.trim().to_lowercase();
                if id.is_empty() {
                    return Err(EngineError::BadRequest("skill id must not be empty".into()));
                }
                match discovered.iter().find(|skill| skill.name.to_lowercase() == id) {
                    // W10: a toggle that persists nothing while claiming Ok
                    // lies — an undiscovered skill used to silently no-op.
                    None => {
                        return Err(EngineError::BadRequest(format!(
                            "skill '{id}' was not discovered in this project, so its toggle cannot be persisted (check the spelling and the project's skills directories)"
                        )));
                    }
                    Some(skill) if !skill.managed => {
                        // W10: a non-managed skill (scope User/Bundled) has
                        // no toggle-managed SKILL.md to rewrite; failing
                        // loudly beats a silent no-op the UI reports as
                        // persisted.
                        return Err(EngineError::BadRequest(format!(
                            "skill '{}' is not managed by this project (scope {:?}), so its model-invocation toggle cannot be persisted",
                            skill.name, skill.scope
                        )));
                    }
                    Some(skill) => {
                        skills::set_model_invocable(&skill.file_path, toggle.enabled)
                            .map_err(EngineError::BadRequest)?;
                    }
                }
            }
        }
        state.prefs = next;
        Self::block_active_resume(&mut state);
        self.refresh_scope(&mut state);
        // Read back the browsing switch before dropping the lock: Swift's
        // syncBrowserDriver keeps the host driver installed only while the
        // project's browsing switch is on — a settings update that leaves
        // browsing off clears it (the sidecar shuts the WKWebView down the
        // same way).
        let browsing_stays_on = state.prefs.browser.enabled;
        drop(state);
        if !browsing_stays_on {
            self.set_browser_driver(None);
        }
        Ok(self.inspect_capabilities())
    }

    pub fn set_rules(&self, rules: Vec<PermissionRule>) -> Result<(), EngineError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| EngineError::Internal("session state is unavailable".into()))?;
        state.rules = rules;
        Self::block_active_resume(&mut state);
        self.refresh_scope(&mut state);
        Ok(())
    }

    pub fn set_mode(
        &self,
        permission: Option<ExecutionMode>,
        effort: Option<vibe_protocol::ThinkingEffort>,
    ) -> Result<(), EngineError> {
        if permission.is_none() && effort.is_none() {
            return Err(EngineError::BadRequest(
                "mode.set needs permission, effort, or both".into(),
            ));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| EngineError::Internal("session state is unavailable".into()))?;
        if let Some(permission) = permission {
            state.permission = permission;
        }
        if let Some(effort) = effort {
            state.effort = Some(effort);
        }
        Self::block_active_resume(&mut state);
        self.refresh_scope(&mut state);
        Ok(())
    }

    pub fn set_model(
        &self,
        model: Option<ModelSpec>,
        backend: Option<BackendConfig>,
    ) -> Result<(), EngineError> {
        if model.is_none() && backend.is_none() {
            return Err(EngineError::BadRequest(
                "model.set needs model, backend, or both".into(),
            ));
        }
        if let Some(backend) = backend.as_ref() {
            session_backend_valid(backend)?;
        }
        if let Some(model) = model.as_ref() {
            if model.id.trim().is_empty() {
                return Err(EngineError::BadRequest("model.id must not be empty".into()));
            }
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| EngineError::Internal("session state is unavailable".into()))?;
        if let Some(mut next_model) = model {
            next_model.id = next_model.id.trim().to_string();
            state.model = next_model;
        }
        if let Some(backend) = backend {
            state.backend = backend;
        }
        Self::block_active_resume(&mut state);
        self.refresh_scope(&mut state);
        // A model/backend change moves the summarizer and the budgets; the
        // held summary and any in-flight prepare are stale (Swift
        // handleModelSet's resetBackgroundCompaction).
        state.compaction_prepare_token = None;
        state.held_compaction = None;
        drop(state);
        self.abandon_background_compaction_task();
        Ok(())
    }

    pub fn start_turn(
        self: &Arc<Self>,
        text: String,
        display_text: Option<String>,
        images: Option<Vec<String>>,
        attachments: Option<Vec<UserAttachment>>,
    ) -> Result<String, EngineError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| EngineError::Internal("session state is unavailable".into()))?;
        if state.active_turn.is_some() {
            return Err(EngineError::InvalidState(
                "a turn is already running; cancel it or wait for turn.finished".into(),
            ));
        }
        if state.compacting {
            return Err(EngineError::InvalidState(
                "wait for compaction to finish before sending a message".into(),
            ));
        }
        if text.trim().is_empty() {
            return Err(EngineError::BadRequest("text must not be empty".into()));
        }
        let image_paths = images.unwrap_or_default();
        if !image_paths.is_empty() && state.model.supports_vision == Some(false) {
            return Err(EngineError::BadRequest(
                "This model cannot read images. Select a vision model or remove the image.".into(),
            ));
        }
        let mut payloads = Vec::new();
        for path in &image_paths {
            payloads.push(
                load_image_payload(path).map_err(EngineError::BadRequest)?,
            );
        }
        let turn_id = Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        let snapshot = self.snapshot_from_state(&state);
        let permission_label = serde_json::to_value(state.permission)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "approve".into());
        // T9: a turn whose recovery journal could not be created runs with
        // no crash recovery. That must not be silent: sandboxed sessions
        // rely on the journal for resume, so its creation failure is a hard
        // error; unsandboxed sessions degrade with an immediate Info event.
        let journal = match TurnJournal::create(
            &self.store_dir,
            &self.id,
            &turn_id,
            &state.scope,
            &text,
            &permission_label,
        ) {
            Ok(journal) => Some(Arc::new(journal)),
            Err(error) => {
                if self.sandbox {
                    return Err(EngineError::Internal(format!(
                        "could not create the recovery journal for this turn: {error}"
                    )));
                }
                self.emit(EventMessage::Info {
                    message: "Could not create the recovery journal for this turn. Review changes before retrying an interrupted turn.".into(),
                });
                None
            }
        };
        state.active_turn = Some(ActiveTurn {
            id: turn_id.clone(),
            cancel: cancel.clone(),
            journal: journal.clone(),
        });
        state.resumable_turn_id = None;
        drop(state);

        let session = Arc::clone(self);
        let task_turn_id = turn_id.clone();
        tokio::spawn(async move {
            session
                .run_turn(
                    task_turn_id,
                    cancel,
                    snapshot,
                    text,
                    display_text,
                    attachments,
                    payloads,
                    journal,
                    None,
                )
                .await;
        });
        Ok(turn_id)
    }

    /// Resume the latest interrupted turn from its last validated safe point.
    /// Does not append a new user message or replay completed work.
    pub fn resume_turn(self: &Arc<Self>, requested_turn_id: Option<String>) -> Result<String, EngineError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| EngineError::Internal("session state is unavailable".into()))?;
        if state.active_turn.is_some() {
            return Err(EngineError::InvalidState(
                "a turn is already running; cancel it or wait for turn.finished".into(),
            ));
        }
        if state.compacting {
            return Err(EngineError::InvalidState(
                "wait for compaction to finish before resuming".into(),
            ));
        }
        if !self.sandbox {
            return Err(EngineError::InvalidState(
                "Recovery requires a sandboxed session.".into(),
            ));
        }
        let Some(expected) = requested_turn_id.filter(|id| !id.trim().is_empty()) else {
            return Err(EngineError::InvalidState(
                "no resumable safe point for this session".into(),
            ));
        };
        match state.resumable_turn_id.as_deref() {
            Some(stored) if stored == expected => {}
            _ => {
                return Err(EngineError::InvalidState(
                    "no resumable safe point for this session".into(),
                ))
            }
        }
        let scope = state.scope.clone();
        let Some(resumable) =
            journal::resumable(&self.store_dir, &self.id, &scope, Some(&expected))
        else {
            state.resumable_turn_id = None;
            return Err(EngineError::InvalidState(
                "no resumable safe point for this session".into(),
            ));
        };
        let new_turn_id = Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        let snapshot = self.snapshot_from_state(&state);
        let permission_label = serde_json::to_value(state.permission)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "approve".into());
        // T9: resuming replays a mutating turn whose own recovery journal is
        // the only crash guard — creating it is not optional here.
        let new_journal = match TurnJournal::create(
            &self.store_dir,
            &self.id,
            &new_turn_id,
            &scope,
            "[resume]",
            &permission_label,
        ) {
            Ok(journal) => Some(Arc::new(journal)),
            Err(error) => {
                drop(state);
                return Err(EngineError::Internal(format!(
                    "could not create the recovery journal for the resumed turn: {error}"
                )));
            }
        };
        let Some(old_journal) = TurnJournal::existing(&self.store_dir, &self.id, &expected) else {
            state.resumable_turn_id = None;
            return Err(EngineError::InvalidState(
                "Recovery point changed or could not be recorded. Review the workspace before retrying.".into(),
            ));
        };
        if !old_journal.mark_resumed(&new_turn_id) {
            state.resumable_turn_id = None;
            return Err(EngineError::InvalidState(
                "Recovery point changed or could not be recorded. Review the workspace before retrying.".into(),
            ));
        }
        let resumed_messages = resumable.messages.clone();
        state.messages = resumed_messages.clone();
        state.active_turn = Some(ActiveTurn {
            id: new_turn_id.clone(),
            cancel: cancel.clone(),
            journal: new_journal.clone(),
        });
        state.resumable_turn_id = None;
        drop(state);
        // The resumed safe point rewrites the conversation; any held
        // pre-generated summary is from the pre-interruption history
        // (Swift handleTurnResume's resetBackgroundCompaction).
        self.reset_background_compaction();

        let session = Arc::clone(self);
        let task_turn_id = new_turn_id.clone();
        tokio::spawn(async move {
            session
                .run_turn(
                    task_turn_id,
                    cancel,
                    snapshot,
                    String::new(),
                    None,
                    None,
                    Vec::new(),
                    new_journal,
                    Some(resumed_messages),
                )
                .await;
        });
        Ok(new_turn_id)
    }

    /// Manual compaction between turns. Summarizes older active history using
    /// the session's model (extractive fallback) and inserts a boundary marker.
    pub async fn compact(&self, focus: Option<String>) -> Result<(), EngineError> {
        let (backend, model_id, context_length, messages) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| EngineError::Internal("session state is unavailable".into()))?;
            if state.active_turn.is_some() {
                return Err(EngineError::InvalidState(
                    "wait for turn.finished before compacting".into(),
                ));
            }
            if state.compacting {
                return Err(EngineError::InvalidState(
                    "a compaction is already running".into(),
                ));
            }
            state.compacting = true;
            state.resumable_turn_id = None;
            (
                state.backend.clone(),
                state.model.id.clone(),
                state.model.context_length.unwrap_or(32_768).max(2048),
                state.messages.clone(),
            )
        };
        // A manual compact rewrites the boundary; any held pre-generated
        // summary is stale from here on (Swift handleContextCompact's
        // resetBackgroundCompaction).
        self.reset_background_compaction();
        let result = compact_history(
            &self.client,
            &backend,
            &model_id,
            context_length,
            &messages,
            focus.as_deref(),
        )
        .await;
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return Err(EngineError::Internal("session state is unavailable".into())),
        };
        state.compacting = false;
        let Some(result) = result else {
            return Err(EngineError::InvalidState(
                "Not enough conversation to compact".into(),
            ));
        };
        state.messages = result.messages.clone();
        state.resumable_turn_id = None;
        drop(state);
        journal::block_latest_resume(&self.store_dir, &self.id);
        self.emit(EventMessage::ContextCompacted {
            summary_preview: result.summary_preview,
            dropped_messages: result.dropped as i64,
        });
        if let Ok(json) = PortableHistory::encode(&result.messages) {
            self.emit(EventMessage::SessionHistory { messages: json });
        }
        Ok(())
    }

    // -- prepare-ahead background compaction (Swift Sidecar's
    //    scheduleBackgroundCompactionIfNeeded / finishBackgroundCompaction /
    //    applyBackgroundCompactionIfDue) ------------------------------------

    /// The held pre-generated compaction summary, if a background prepare
    /// finished and has not been applied yet (desk/test surface).
    pub fn held_compaction_summary(&self) -> Option<HeldCompactionSummary> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.held_compaction.clone())
    }

    /// Abort an in-flight prepare task and forget its handle (Swift
    /// `backgroundCompactionTask?.cancel()`). Only touches the handle slot —
    /// never call while holding the state lock; the token check makes a
    /// racing store from an aborted task harmless anyway.
    fn abandon_background_compaction_task(&self) {
        if let Ok(mut slot) = self.background_compaction.lock() {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
    }

    /// Swift `resetBackgroundCompaction`: abandon any in-flight prepare and
    /// drop the held summary. Called whenever the conversation is rewritten
    /// (manual compact, model change, resume, checkpoint rewind) or the
    /// session closes. Never call while holding the state lock.
    fn reset_background_compaction(&self) {
        self.abandon_background_compaction_task();
        if let Ok(mut state) = self.state.lock() {
            state.compaction_prepare_token = None;
            state.held_compaction = None;
        }
    }

    /// Swift `scheduleBackgroundCompactionIfNeeded`: pre-generate a summary
    /// in the background once the active context reaches 60% of the
    /// compaction trigger. The held summary is swapped in at trigger time
    /// while its prefix fingerprint still matches, so the expensive
    /// summarization happens between turns instead of inside one.
    fn schedule_background_compaction_if_needed(self: &Arc<Self>) {
        // Snapshot the conversation first; the claim lock re-checks the
        // guards so a turn that starts in between still wins.
        let (backend, model_id, context_length, messages, held, turn_running) =
            match self.state.lock() {
                Ok(state) => (
                    state.backend.clone(),
                    state.model.id.clone(),
                    state.model.context_length.unwrap_or(32_768).max(2048),
                    state.messages.clone(),
                    state.held_compaction.clone(),
                    state.active_turn.is_some() || state.compacting,
                ),
                Err(_) => return,
            };
        if turn_running {
            return;
        }
        // An existing held summary whose prefix is intact and whose growth
        // is still within budget remains usable — do not re-prepare.
        if held
            .as_ref()
            .map(|summary| summary.is_valid_for(&messages, context_length))
            .unwrap_or(false)
        {
            return;
        }
        let active = active_messages(&messages);
        if estimate_tokens(active) < prepare_tokens(context_length) {
            return;
        }
        let Some(cut) = safe_cut_index(active, 6, retention_tokens(context_length)) else {
            return;
        };
        if cut == 0 || cut >= active.len() {
            return;
        }
        let active_start_id = active.first().map(|message| message.id.clone());
        let prefix_last_id = active[cut - 1].id.clone();
        let prefix = active[..cut].to_vec();

        let token = Uuid::new_v4().to_string();
        {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if state.active_turn.is_some() || state.compacting {
                return;
            }
            // One prepare at a time: an in-flight token blocks re-prepares.
            if state.compaction_prepare_token.is_some() {
                return;
            }
            state.compaction_prepare_token = Some(token.clone());
        }

        let session = Arc::clone(self);
        let handle = tokio::spawn(async move {
            // Model summary only — the extractive fail-open belongs to the
            // fresh path at trigger time (Swift finishBackgroundCompaction
            // guards on a non-empty summary).
            let summary = summarize_with_model(
                &session.client,
                &backend,
                &model_id,
                context_length,
                &prefix,
            )
            .await
            .filter(|text| !text.trim().is_empty());
            // Swift finishBackgroundCompaction: store only when the token
            // still matches and the summarized prefix is still intact.
            let Ok(mut state) = session.state.lock() else {
                return;
            };
            if state.compaction_prepare_token.as_deref() != Some(token.as_str()) {
                return;
            }
            state.compaction_prepare_token = None;
            let Some(summary) = summary else {
                return;
            };
            let active = active_messages(&state.messages);
            if cut > 0
                && active.len() > cut
                && active.first().map(|message| message.id.as_str()) == active_start_id.as_deref()
                && active[cut - 1].id == prefix_last_id
            {
                state.held_compaction = Some(HeldCompactionSummary {
                    active_start_id,
                    prefix_count: cut,
                    prefix_last_id,
                    summary,
                    dropped_count: cut,
                });
            }
        });
        // Overwrite any dead (finished, unawaited) handle; the token is the
        // authoritative in-flight marker.
        if let Ok(mut slot) = self.background_compaction.lock() {
            *slot = Some(handle);
        }
    }

    /// Swift `applyBackgroundCompactionIfDue`'s `await task.value`: wait for
    /// an in-flight prepare so its summary can be used instead of a fresh
    /// one.
    async fn await_background_compaction(&self) {
        let handle = match self.background_compaction.lock() {
            Ok(mut slot) => slot.take(),
            Err(_) => None,
        };
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    /// Take the held summary when it is still valid for this conversation,
    /// consuming it either way (Swift clears `heldCompaction` before the
    /// fresh path).
    fn take_held_compaction_if_valid(
        &self,
        messages: &[ChatMessage],
        context_length: i64,
    ) -> Option<HeldCompactionSummary> {
        let mut state = self.state.lock().ok()?;
        let held = state.held_compaction.take()?;
        held.is_valid_for(messages, context_length).then_some(held)
    }

    /// Compaction at the trigger point (Swift `applyBackgroundCompactionIfDue`):
    /// swap in the held pre-generated summary without re-summarizing while
    /// its prefix fingerprint still matches; otherwise summarize fresh,
    /// failing open to the extractive summary.
    async fn compaction_at_trigger(
        &self,
        messages: &mut Vec<ChatMessage>,
        backend: &BackendConfig,
        model_id: &str,
        context_length: i64,
    ) -> Option<CompactionResult> {
        self.await_background_compaction().await;
        if let Some(held) = self.take_held_compaction_if_valid(messages, context_length) {
            return Some(apply_compaction(messages, held.prefix_count, &held.summary));
        }
        compact_history(
            &self.client,
            backend,
            model_id,
            context_length,
            messages,
            None,
        )
        .await
    }

    fn snapshot_from_state(&self, state: &SessionState) -> TurnSnapshot {
        let disabled_tools: HashSet<String> = state
            .prefs
            .tools
            .iter()
            .filter(|(_, enabled)| !**enabled)
            .map(|(name, _)| name.clone())
            .collect();
        let has_cua_driver = state.prefs.has_cua_driver();
        // W10: turn-start discovery reports unreadable SKILL.md skips on
        // the session's event stream instead of silently omitting them.
        let (skills, skips) = crate::skills::discover_in_public(
            &self.workspace,
            Some(self.project_root.as_path()),
            has_cua_driver,
        );
        for message in skips {
            self.emit(EventMessage::Info { message });
        }
        let sandbox_on = self.sandbox && state.permission != ExecutionMode::Full;
        TurnSnapshot {
            backend: state.backend.clone(),
            model: state.model.clone(),
            permission: state.permission,
            rules: state.rules.clone(),
            disabled_tools,
            memory_inject: state.prefs.memory.inject_project_memory,
            memory_enabled: state.prefs.memory.enabled,
            dream_enabled: state.prefs.memory.consolidate,
            dream_llm: state.prefs.memory.dream_llm.unwrap_or(false),
            sandbox_on,
            skills,
            effort: state.effort,
            mcp_servers: state
                .prefs
                .mcp
                .iter()
                .cloned()
                .map(crate::mcp::McpServerConfig::from)
                .collect(),
            browser: state.prefs.browser.clone(),
            computer_use: state.prefs.computer_use.clone(),
            has_cua_driver,
        }
    }

    pub fn steer(&self, text: String) -> Result<(), EngineError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| EngineError::Internal("session state is unavailable".into()))?;
        if state.active_turn.is_none() {
            return Err(EngineError::InvalidState(
                "no turn is active; send user.message instead".into(),
            ));
        }
        if text.trim().is_empty() {
            return Err(EngineError::BadRequest("steer text must not be empty".into()));
        }
        state.pending_steers.push(text);
        if let Some(active) = state.active_turn.as_ref() {
            if let Some(journal) = &active.journal {
                journal.block_resume();
            }
        }
        Ok(())
    }

    pub fn cancel(&self) -> bool {
        if let Ok(state) = self.state.lock() {
            if let Some(active) = state.active_turn.as_ref() {
                if let Some(journal) = &active.journal {
                    journal.block_resume();
                }
                active.cancel.cancel();
                self.interaction.cancel_all();
                return true;
            }
        }
        false
    }

    pub fn resolve_approval(&self, id: &str, decision: ApprovalDecision) -> bool {
        self.interaction.resolve_approval(id, decision)
    }

    pub fn answer_question(&self, id: &str, answer: String) -> bool {
        self.interaction.answer_question(id, answer)
    }

    pub fn resolve_patch(&self, id: &str, decision: PatchDecision) -> bool {
        self.interaction.decide_patch(id, decision)
    }

    pub fn list_checkpoints(&self) -> Vec<CheckpointInfo> {
        let checkpoints = self
            .state
            .lock()
            .ok()
            .map(|state| state.checkpoints.clone());
        checkpoints.map(|store| store.list()).unwrap_or_default()
    }

    pub fn restore_checkpoint(
        &self,
        turn_id: Option<String>,
        rewind: bool,
    ) -> Result<(String, Option<String>), EngineError> {
        // T6: the Tauri `checkpoint.restore` handler passes the renderer's
        // `turnId` verbatim into the checkpoint store, which embeds it in a
        // file path — a traversal payload (`../../`) could read a crafted
        // checkpoint from outside the store and apply it (arbitrary
        // write/delete). Reject anything that is not a UUID before it can
        // reach a path; the model-facing tool already validates the same
        // input (`tools.rs` `tool_restore_checkpoint`).
        if let Some(id) = turn_id.as_deref() {
            if Uuid::parse_str(id).is_err() {
                return Err(EngineError::InvalidState(format!(
                    "invalid turn_id UUID '{id}'."
                )));
            }
        }
        // W2: a rewind is atomic — the session state lock is held from
        // before the first file is restored until the conversation swap,
        // so the restore can never end up half-applied (files restored,
        // conversation stale) with a success report. The same guard stands
        // in for `has_active_turn` here: a running turn refuses the
        // restore under the lock it already holds.
        let mut state = self
            .state
            .lock()
            .map_err(|_| EngineError::Internal("session state is unavailable".into()))?;
        if state.active_turn.is_some() {
            return Err(EngineError::InvalidState(
                "Cannot restore files while a turn is running.".into(),
            ));
        }
        let report = state
            .checkpoints
            .restore(turn_id.as_deref(), rewind)
            .map_err(EngineError::InvalidState)?;
        journal::block_latest_resume(&self.store_dir, &self.id);
        state.resumable_turn_id = None;
        let mut rewound_messages = None;
        if rewind {
            // The store refuses a rewind without a conversation snapshot
            // (W2), so a successful rewind always carries one; encode
            // before swapping so a failure leaves the session untouched.
            let messages = report.conversation_before.clone().ok_or_else(|| {
                EngineError::InvalidState(
                    "Cannot rewind: the conversation snapshot for that checkpoint is missing."
                        .into(),
                )
            })?;
            let encoded = PortableHistory::encode(&messages).map_err(|error| {
                EngineError::Internal(format!(
                    "the files were restored, but the rewound conversation could not be encoded: {error}"
                ))
            })?;
            state.messages = messages;
            rewound_messages = Some(encoded);
        }
        drop(state);
        // A rewind rewrites the conversation; the held summary's prefix
        // fingerprint belongs to the pre-rewind history.
        if rewind {
            self.reset_background_compaction();
        }
        let message = report.message();
        self.emit(EventMessage::Info { message });
        Ok((report.turn_id, rewound_messages))
    }

    pub fn list_jobs(&self) -> Vec<serde_json::Value> {
        // Live state wins by id; terminal history reopens after a restart.
        // W5: a poisoned job-history lock must not silently present the
        // durable rows as gone — fall back to the persisted file so the
        // Jobs surface still tells the truth.
        let history = match self.job_history.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => crate::jobhistory::load(&self.workspace, &self.id),
        };
        crate::jobhistory::merge_live_with_history(&self.jobs.list(), &history)
    }

    pub fn kill_job(&self, task_id: &str) -> bool {
        self.jobs.kill(task_id)
    }

    pub fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(active) = state.active_turn.take() {
                if let Some(journal) = &active.journal {
                    journal.block_resume();
                }
                active.cancel.cancel();
            }
            state.pending_steers.clear();
            state.resumable_turn_id = None;
        }
        // Swift handleSessionClose/shutdown: no prepare outlives the chat.
        self.reset_background_compaction();
        self.interaction.cancel_all();
        // Session-scoped MCP pool teardown (Swift MCPSessionHolder.release
        // on app quit). Async release when a runtime is running; without
        // one, dropping the holder at session drop tears the pool down
        // via `Drop` (stdio children die by kill_on-drop).
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let holder = Arc::clone(&self.mcp_holder);
            handle.spawn(async move {
                holder.release().await;
            });
        }
    }

    /// This session's MCP OAuth coordinator — the status/begin/complete
    /// hooks for the Tauri shell (the shell opens the authorize URL; the
    /// harness never opens a user agent). The token store lives at
    /// `<store_dir>/engine/mcp_credentials.json`.
    pub fn mcp_oauth(&self) -> &Arc<crate::mcp_oauth::McpOAuthCoordinator> {
        &self.mcp_oauth
    }

    /// The cross-turn MCP pool holder (Swift `MCPSessionHolder.shared`,
    /// scoped per session here).
    pub fn mcp_session_holder(&self) -> &Arc<crate::mcp_oauth::McpSessionHolder> {
        &self.mcp_holder
    }

    pub fn history_json(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|state| PortableHistory::encode(&state.messages).ok())
    }

    fn take_steers(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|mut state| std::mem::take(&mut state.pending_steers))
            .unwrap_or_default()
    }

    fn canonical_grants(&self, key: &str) -> Option<DecisionGrant> {
        let state = self.state.lock().ok()?;
        if state.never_allow.contains(key) {
            return Some(DecisionGrant::Never);
        }
        if state.always_allow.contains(key) {
            return Some(DecisionGrant::Always);
        }
        None
    }

    fn remember_decision(&self, key: &str, decision: ApprovalDecision) {
        if let Ok(mut state) = self.state.lock() {
            match decision {
                ApprovalDecision::Always => {
                    state.always_allow.insert(key.to_string());
                }
                ApprovalDecision::Never => {
                    state.never_allow.insert(key.to_string());
                }
                _ => {}
            }
        }
    }

    /// Swift `Conversation.unlockedDeferredTools`: deferred tools this
    /// conversation revealed via `tool_search`. Session-scoped — a
    /// different session never sees another's unlocks, and (like the rest
    /// of the Rust session state) nothing is persisted across relaunch.
    fn unlocked_deferred_tools(&self) -> HashSet<String> {
        self.state
            .lock()
            .map(|state| state.unlocked_deferred_tools.clone())
            .unwrap_or_default()
    }

    /// Merge names unlocked by a `tool_search` result onto the session
    /// (Swift `AgentLoop.recordToolResult` inserts onto the conversation).
    /// Returns true when at least one name was new.
    fn merge_unlocked_deferred(&self, names: &[String]) -> bool {
        match self.state.lock() {
            Ok(mut state) => {
                let before = state.unlocked_deferred_tools.len();
                for name in names {
                    state.unlocked_deferred_tools.insert(name.clone());
                }
                state.unlocked_deferred_tools.len() > before
            }
            Err(_) => false,
        }
    }

    /// Schema assembly for a turn (Swift ToolSchemaAssembler: core +
    /// unlocked deferred − disabled − browser-gated, then namespaced MCP
    /// tools appended). Re-run after a tool_search unlock so the next
    /// iteration includes the revealed schemas.
    fn turn_schemas(
        snapshot: &TurnSnapshot,
        runtime: &ToolRuntime,
        unlocked: &HashSet<String>,
    ) -> Vec<crate::tools::ToolSchema> {
        if snapshot.model.supports_tools == Some(false) {
            return Vec::new();
        }
        // Browser verbs are catalogued but offered only in a project
        // whose browsing switch is on (sidecar
        // EnginePreferences.effectiveExplicit + AgentCore's
        // browserUseEnabled master switch keep them out of the loop
        // otherwise). tool_offered also drops Settings-disabled names.
        let mut schemas: Vec<_> = tool_schemas_with_unlocked(unlocked)
            .into_iter()
            .filter(|schema| {
                crate::browser::tool_offered(
                    &schema.name,
                    &snapshot.disabled_tools,
                    snapshot.browser.enabled,
                )
            })
            .collect();
        // Expose namespaced MCP tools alongside the builtins (Swift
        // appends the pool's schemas to the request tool list).
        if let Some(pool) = runtime.mcp.as_ref() {
            schemas.extend(pool.tools());
        }
        // Expose executable plugin tools discovered from the active
        // root's .vibecoder/plugins manifests (Swift registers them
        // as dynamic tools at session start; re-discovering per turn
        // keeps the offer and the dispatcher in agreement).
        schemas.extend(crate::plugin_tools::plugin_tool_schemas(&runtime.workspace));
        schemas
    }

    async fn run_turn(
        self: Arc<Self>,
        turn_id: String,
        cancel: CancellationToken,
        snapshot: TurnSnapshot,
        text: String,
        display_text: Option<String>,
        attachments: Option<Vec<UserAttachment>>,
        images: Vec<ChatImagePayload>,
        journal: Option<Arc<TurnJournal>>,
        resume_messages: Option<Vec<ChatMessage>>,
    ) {
        // W5: a poisoned state lock must never fabricate an empty
        // conversation — the model would silently see a blank history and
        // the final commit would no-op. Abort the turn with an explicit
        // error instead (the pattern `start_turn` already uses).
        let (stored_messages, checkpoints) = match self.state.lock() {
            Ok(state) => (state.messages.clone(), state.checkpoints.clone()),
            Err(_) => {
                self.emit(EventMessage::TurnError {
                    description: "session state is unavailable — the turn was aborted before it started. Restart the session.".into(),
                });
                self.emit(EventMessage::TurnFinished {
                    reason: "error: session state is unavailable".into(),
                    outcome: Some(TurnOutcome::Error),
                });
                return;
            }
        };
        let initial_messages = resume_messages.clone().unwrap_or(stored_messages);
        // W2: surface a failed conversation-snapshot save instead of
        // discovering the missing rewind at restore time — the rewind
        // itself now refuses atomically, and the user must know why it
        // will.
        if !checkpoints.set_conversation_before(&turn_id, &initial_messages) {
            self.emit(EventMessage::Info {
                message: format!(
                    "Checkpoint warning: the conversation snapshot for this turn could not be saved — rewinding to turn {turn_id} will be unavailable."
                ),
            });
        }
        self.emit(EventMessage::TurnStarted {
            turn_id: turn_id.clone(),
        });

        let mut messages = if let Some(resumed) = resume_messages {
            resumed
        } else {
            let mut user_message = ChatMessage::user(text.clone());
            user_message.images = images;
            self.emit(EventMessage::MessageUser {
                id: user_message.id.clone(),
                content: display_text.unwrap_or_else(|| text.clone()),
                timestamp: iso8601_from_reference(user_message.timestamp),
                attachments,
            });
            let mut next = initial_messages.clone();
            next.push(user_message);
            next
        };

        // Connect user-configured MCP servers for this turn via the
        // session holder (Swift AgentLoop acquires an MCPServerPool from
        // MCPSessionHolder at turn start). The pool is session-shared:
        // consecutive turns with the same config reuse it instead of
        // re-spawning stdio servers and re-running tools/list, and it is
        // NOT torn down at turn end (`mcpPoolIsSessionShared` in Swift) —
        // release happens on session close / config change (the holder
        // reconnects when the fingerprint changes).
        //
        // The cua policy rides along (Swift put the encoded policy + audit
        // path in the proxy env): an enabled cua_driver server gets its
        // calls enforced against the session's `computerUse` settings,
        // audited to <store>/engine/cua-audit.jsonl.
        let cua_config = if snapshot.has_cua_driver {
            Some(crate::cua::CuaPolicyConfig {
                policy: snapshot.computer_use.clone(),
                audit_path: self.store_dir.join("engine").join("cua-audit.jsonl"),
            })
        } else {
            None
        };
        let mcp_pool = if snapshot.mcp_servers.is_empty() {
            None
        } else {
            self.mcp_holder
                .acquire_with_cua(snapshot.mcp_servers.clone(), cua_config)
                .await
                .0
        };

        let runtime = ToolRuntime {
            jobs: Arc::clone(&self.jobs),
            workspace: self.workspace.clone(),
            project_root: self.project_root.clone(),
            main_checkout: self.main_checkout.clone(),
            store_dir: self.store_dir.clone(),
            permission: snapshot.permission,
            sandbox_on: snapshot.sandbox_on,
            read_paths: self
                .state
                .lock()
                .map(|state| Arc::clone(&state.read_paths))
                .unwrap_or_else(|_| Arc::new(Mutex::new(HashSet::new()))),
            skills: Arc::new(snapshot.skills.clone()),
            checkpoints: checkpoints.clone(),
            interaction: Arc::clone(&self.interaction),
            sink: Arc::clone(&self.sink),
            turn_id: turn_id.clone(),
            plan: self
                .state
                .lock()
                .map(|state| Arc::clone(&state.plan))
                .unwrap_or_else(|_| Arc::new(Mutex::new(None))),
            hooks: Arc::clone(&self.hooks),
            conversation_id: self.id.clone(),
            disabled_tools: Arc::new(snapshot.disabled_tools.clone()),
            skill_gate: crate::skillgate::SkillToolGate::shared(),
            mcp: mcp_pool,
            // Subagent spawn inputs (Swift: what TaskTool captures from
            // ToolContext for SubAgentRunner). Depth 0 = parent loop.
            subagent: crate::subagents::SubagentInputs {
                backend: Some(snapshot.backend.clone()),
                model: Some(snapshot.model.clone()),
                memory_inject: snapshot.memory_inject,
                disabled_tools: snapshot.disabled_tools.clone(),
                rules: snapshot.rules.clone(),
                client: Some(self.client.clone()),
                // W3: the child dispatch seam shares the session's
                // Always/Never grants (Swift `RememberedGrants.shared` is
                // process-wide) — child asks honor existing grants and
                // child Always/Never answers are remembered here.
                grants: Some(Arc::clone(&self) as Arc<dyn crate::subagents::SessionGrants>),
            },
            subagent_depth: 0,
            // Browser tooling: the turn's policy snapshot plus the
            // shell-injected host driver (the Tauri shell's wry/WKWebView
            // driver; None — no driver installed — makes every browser
            // tool fail closed with the explicit no-driver error).
            browser: crate::browser::BrowserContext {
                policy: crate::browser::BrowserPolicy::from_settings(&snapshot.browser),
                driver: self.browser_driver(),
            },
            // Host plan-approval gate for exit_plan_mode (None today: the
            // VibeCode2 sidecar configures no reviewer, so plans
            // auto-approve).
            plan_approval_reviewer: self.plan_approval_reviewer(),
        };

        // Swift AgentLoop: the loop owns a MemoryBackend when memoryEnabled,
        // rooted at convo.projectRoot (so worktrees of one project share an
        // AppSupport identity), under the engine's memory home.
        let memory_backend = if snapshot.memory_enabled {
            let backend = MemoryBackend::new(
                &self.project_root,
                Some(engine_memory_root(&self.store_dir)),
            );
            // W10: a corrupt index.jsonl used to be treated as empty with
            // no trace — dropped entries are named here so the truncated
            // recall view is never silently accepted.
            let dropped = backend.index().unreadable_entries();
            if dropped > 0 {
                self.emit(EventMessage::Info {
                    message: format!(
                        "Project memory index {} had {dropped} unreadable entries that were skipped; the affected memory notes may not be retrieved until the index is rebuilt.",
                        backend.storage.index_file().display()
                    ),
                });
            }
            Some(backend)
        } else {
            None
        };

        let result = self
            .run_loop(
                &turn_id,
                &cancel,
                &snapshot,
                &runtime,
                memory_backend.as_ref(),
                &mut messages,
                journal.as_deref(),
            )
            .await;

        // PC3: end-of-turn memory capture on every terminal path, best
        // effort — a failure must never abort the turn (Swift
        // `captureEndOfTurnMemory` only logs a warning). Dream is gated by
        // the `consolidate` setting (extractive-only; the LLM consolidator
        // is not ported).
        //
        // T16: "only logs a warning" means the warning is *visible*. The
        // discarded `Err` used to lose the turn's session log — dream's
        // fuel — with no log, no event, no retry. The failure now surfaces
        // as an Info event naming what was lost, parity with the cited
        // Swift warning.
        if let Some(backend) = memory_backend.as_ref() {
            // W1-adjacent feature: the opt-in LLM dream consolidator (Swift
            // `LLMMemoryConsolidator`, resolver precedence: injected > flag >
            // extractive). The gate is `dream_llm && dream_enabled`; the turn's
            // backend + model and client are threaded in. Swift additionally
            // gates on `!rawMode` (chat mode: empty system prompt, web_search+read_file
            // only) — unported by user decision; that state cannot occur here.
            // See docs/deviations/chat-mode-unported.md — the flag and this
            // gate term land together if chat mode is ever wanted. Cancel uses the
            // turn's token — a cancelled turn falls back to extractive.
            let consolidator = if snapshot.dream_llm && snapshot.dream_enabled {
                Some(crate::memory::DreamConsolidator::Llm {
                    client: &self.client,
                    backend: &snapshot.backend,
                    model: &snapshot.model.id,
                })
            } else {
                None
            };
            if let Err(error) = backend
                .end_turn_capture(
                    &self.id,
                    &messages,
                    snapshot.dream_enabled,
                    consolidator.as_ref(),
                    &cancel,
                )
                .await
            {
                let message = format!(
                    "Memory capture failed at end of turn; this turn's session log was not written and dream will not see it: {error}"
                );
                self.emit(EventMessage::Info { message });
            }
        }

        // Clear active-turn state before any terminal event so a quick next
        // user.message can never race turn_active.
        let mut committed_history: Option<String> = None;
        match &result {
            Ok(TurnEnd::Completed {
                messages: final_messages,
                ..
            }) => {
                if let Ok(mut state) = self.state.lock() {
                    if state
                        .active_turn
                        .as_ref()
                        .map(|active| active.id == turn_id)
                        .unwrap_or(false)
                    {
                        state.active_turn = None;
                    }
                    state.messages = final_messages.clone();
                    committed_history = PortableHistory::encode(&state.messages).ok();
                }
            }
            _ => {
                if let Ok(mut state) = self.state.lock() {
                    if state
                        .active_turn
                        .as_ref()
                        .map(|active| active.id == turn_id)
                        .unwrap_or(false)
                    {
                        state.active_turn = None;
                    }
                    committed_history = PortableHistory::encode(&state.messages).ok();
                }
            }
        }

        // Record the terminal journal boundary before telling the client the turn
        // is over; a finished turn is never offered as resumable.
        let (journal_reason, journal_outcome) = match &result {
            Ok(TurnEnd::Completed { reason, outcome, .. }) => (
                reason.clone(),
                match outcome {
                    TurnOutcome::Completed => "completed",
                    TurnOutcome::Cancelled => "cancelled",
                    TurnOutcome::MaxTurnRequests => "max_turn_requests",
                    TurnOutcome::MaxTokens => "max_tokens",
                    TurnOutcome::Error => "error",
                },
            ),
            Ok(TurnEnd::Cancelled) => ("cancelled".to_string(), "cancelled"),
            Err(_) => ("error".to_string(), "error"),
        };
        if let Some(journal) = journal.as_ref() {
            journal.finish(&journal_reason, journal_outcome);
        }

        // Terminal background jobs land in the durable history file
        // (sidecar recordJobCompletion → persistJobHistory).
        let completions = self.jobs.take_pending_completions();
        if !completions.is_empty() {
            if let Ok(mut guard) = self.job_history.lock() {
                for completion in completions {
                    if let Ok(record) =
                        serde_json::from_value::<crate::jobhistory::DeskJobRecord>(completion)
                    {
                        guard.retain(|existing| existing.id != record.id);
                        guard.push(record);
                    }
                }
                let _ = crate::jobhistory::save(&guard, &self.workspace, &self.id);
            }
        }
        if let Some(history) = committed_history {
            self.emit(EventMessage::SessionHistory { messages: history });
        }
        match result {
            Ok(TurnEnd::Completed { reason, outcome, .. }) => {
                self.emit(EventMessage::TurnFinished {
                    reason,
                    outcome: Some(outcome),
                });
            }
            Ok(TurnEnd::Cancelled) => {
                self.emit(EventMessage::TurnFinished {
                    reason: "cancelled".into(),
                    outcome: Some(TurnOutcome::Cancelled),
                });
            }
            Err(error) => {
                let description = error.message().to_string();
                self.emit(EventMessage::TurnError {
                    description: description.clone(),
                });
                self.emit(EventMessage::TurnFinished {
                    reason: format!("error: {description}"),
                    outcome: Some(TurnOutcome::Error),
                });
            }
        }
        // Swift runTurn ends with scheduleBackgroundCompactionIfNeeded:
        // once the active context reaches 60% of the trigger, pre-generate
        // the next summary in the background so the swap at trigger time
        // costs no turn time.
        self.schedule_background_compaction_if_needed();
    }

    async fn run_loop(
        &self,
        _turn_id: &str,
        cancel: &CancellationToken,
        snapshot: &TurnSnapshot,
        runtime: &ToolRuntime,
        memory_backend: Option<&MemoryBackend>,
        messages: &mut Vec<ChatMessage>,
        journal: Option<&TurnJournal>,
    ) -> Result<TurnEnd, EngineError> {
        // Where this turn's own messages begin (the turn's user message is
        // already appended, or this is a resumed turn). Steer-time reasoning
        // replay only ever covers reasoning produced from here on.
        let turn_start = messages.len();
        // Message index up to which reasoning has already been replayed to
        // the model by an earlier steer drain in this turn (no duplication).
        let mut replayed_up_to = turn_start;
        let model = model_descriptor(&snapshot.model);
        // Swift AgentLoop: cachedMemory = recallBlock(lastUserQuery) plus
        // the project memory file tail. The recall block exists only when
        // memory is enabled; the file tail is the memory_inject block below.
        let memory_recall = memory_backend.and_then(|backend| {
            let query = messages
                .iter()
                .rev()
                .find(|message| message.role == Role::User)
                .map(|message| message.content.clone())
                .unwrap_or_default();
            backend.recall_block(&query)
        });
        let system_prompt = assemble_system_prompt(&PromptInput {
            workspace: &self.workspace,
            project_root: &self.project_root,
            main_checkout: self.main_checkout.as_deref(),
            model: &model,
            permission: snapshot.permission,
            sandbox_on: snapshot.sandbox_on,
            // Swift Sidecar: hasCua = engine.mcp contains an enabled
            // cua_driver server; the harness prompt's computer-use line
            // follows it.
            has_cua_driver: snapshot.has_cua_driver,
            skills: &snapshot.skills,
            host_prompt: None,
            profile: None,
            memory_inject: snapshot.memory_inject,
            memory_recall: memory_recall.as_deref(),
        });
        // Swift ToolSchemaAssembler.assembledSchemas: core schemas plus
        // the deferred schemas this conversation unlocked via tool_search
        // (Conversation.unlockedDeferredTools), minus disabled tools and
        // the browser offer gate, plus namespaced MCP tools.
        let mut unlocked = self.unlocked_deferred_tools();
        let mut schemas = Self::turn_schemas(snapshot, runtime, &unlocked);
        let mut tool_chars: usize = schemas
            .iter()
            .map(|schema| {
                schema.name.len() + schema.description.len() + schema.parameters.to_string().len()
            })
            .sum();
        let context_length = snapshot.model.context_length.unwrap_or(32_768).max(2048);
        let output_reserve = if context_length <= 16_384 { 1024 } else { 4096 };
        let budget_chars = ((context_length - output_reserve).max(1024) as usize)
            .saturating_mul(4)
            .saturating_mul(9)
            / 10;
        let mut previous_failed: Option<(String, String)> = None;
        let turn_started = Instant::now();
        let mut iteration: i64 = 0;
        let mut safe_point_warning_emitted = false;

        loop {
            if cancel.is_cancelled() {
                return Ok(TurnEnd::Cancelled);
            }
            // Proactive compaction before the request when active context grows
            // past the trigger. The persisted transcript keeps its inactive
            // prefix; the boundary marker selects the active context.
            // Prepare-ahead: an in-flight background summary is awaited and
            // a valid held one swapped in without re-summarizing (Swift
            // applyBackgroundCompactionIfDue); otherwise summarize fresh.
            if estimate_tokens(active_messages(messages)) >= trigger_tokens(context_length) {
                if let Some(result) = self
                    .compaction_at_trigger(
                        messages,
                        &snapshot.backend,
                        &snapshot.model.id,
                        context_length,
                    )
                    .await
                {
                    *messages = result.messages;
                    self.emit(EventMessage::ContextCompacted {
                        summary_preview: result.summary_preview,
                        dropped_messages: result.dropped as i64,
                    });
                }
            }
            iteration += 1;
            self.emit(EventMessage::IterationStarted { iteration });
            self.emit(EventMessage::StepStarted { iteration });
            if let Some(journal) = journal {
                if !journal.write_safe_point(messages, iteration as u64)
                    && !safe_point_warning_emitted
                {
                    safe_point_warning_emitted = true;
                    self.emit(EventMessage::Info {
                        message: "Could not save the recovery point. Review changes before retrying an interrupted turn.".into(),
                    });
                }
            }

            let request_messages = fit_messages_for_budget(
                active_messages(messages),
                system_prompt.len() + tool_chars,
                budget_chars,
            );
            let mut request = ChatRequest::new(
                snapshot.model.id.clone(),
                system_prompt.clone(),
                request_messages,
                schemas.clone(),
            );
            request.thinking = snapshot.effort.and_then(|effort| {
                detect_thinking(&snapshot.model).map(|capability| ThinkingRequest::new(capability, effort))
            });
            request.compatibility =
                Some(crate::compatibility::resolve_wire_compatibility(
                    &snapshot.backend,
                    &snapshot.model,
                ));
            request.prompt_cache_key = Some(crate::compatibility::prompt_cache_key(&self.id));
            let stream_started = Instant::now();
            let completion = {
                let mut on_delta = |delta: StreamDelta| match delta {
                    StreamDelta::Text(text) => {
                        if !text.is_empty() {
                            self.emit(EventMessage::TextDelta { text });
                        }
                    }
                    StreamDelta::Reasoning(text) => {
                        if !text.is_empty() {
                            self.emit(EventMessage::ThinkingDelta { text });
                        }
                    }
                    StreamDelta::Usage {
                        prompt_tokens,
                        completion_tokens,
                        cached_prompt_tokens,
                    } => {
                        self.emit(EventMessage::Usage {
                            prompt_tokens,
                            completion_tokens,
                            cached_prompt_tokens: (cached_prompt_tokens > 0).then_some(cached_prompt_tokens),
                        });
                    }
                };
                stream_completion(
                    &self.client,
                    &snapshot.backend,
                    &request,
                    cancel,
                    &mut on_delta,
                )
                .await
            };
            let completion = match completion {
                Ok(completion) => completion,
                Err(BackendError::Cancelled) => return Ok(TurnEnd::Cancelled),
                Err(error) => {
                    return Err(EngineError::Internal(format!(
                        "Model request failed: {error}"
                    )))
                }
            };
            let thinking_duration = if completion.reasoning.is_some() {
                Some(stream_started.elapsed().as_secs() as i64)
            } else {
                None
            };
            let tool_calls = completion.tool_calls.clone();
            let assistant = ChatMessage {
                id: Uuid::new_v4().to_string(),
                role: Role::Assistant,
                content: completion.content.clone(),
                reasoning_content: completion.reasoning.clone(),
                tool_calls: tool_calls.clone(),
                tool_call_id: None,
                timestamp: crate::conversation::now_reference_seconds(),
                work_duration_seconds: Some(turn_started.elapsed().as_secs() as i64),
                thinking_duration_seconds: thinking_duration,
                images: Vec::new(),
            };
            messages.push(assistant.clone());
            self.emit(EventMessage::MessageAssistant {
                id: assistant.id.clone(),
                content: assistant.content.clone(),
                reasoning_content: assistant.reasoning_content.clone(),
                tool_calls: tool_calls
                    .iter()
                    .map(|call| ProtocolToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    })
                    .collect(),
                timestamp: iso8601_from_reference(assistant.timestamp),
                work_duration_seconds: assistant.work_duration_seconds,
                thinking_duration_seconds: assistant.thinking_duration_seconds,
            });

            if tool_calls.is_empty() {
                self.emit(EventMessage::StepFinished {
                    iteration,
                    summary: None,
                });
                let reason = match completion.finish_reason.as_deref() {
                    None | Some("stop") | Some("end_turn") | Some("stop_sequence") => "stop".to_string(),
                    Some("length") | Some("max_tokens") => "length".to_string(),
                    Some("cancelled") => "cancelled".to_string(),
                    Some(other) => other.to_string(),
                };
                let outcome = match reason.as_str() {
                    "stop" => TurnOutcome::Completed,
                    "length" => TurnOutcome::MaxTokens,
                    "cancelled" => TurnOutcome::Cancelled,
                    _ => TurnOutcome::Completed,
                };
                if outcome == TurnOutcome::Cancelled {
                    return Ok(TurnEnd::Cancelled);
                }
                return Ok(TurnEnd::Completed {
                    messages: messages.clone(),
                    reason,
                    outcome,
                });
            }

            for call in &tool_calls {
                if cancel.is_cancelled() {
                    return Ok(TurnEnd::Cancelled);
                }
                let label = tool_label(&call.name, &call.arguments);
                self.emit(EventMessage::ToolStarted {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    label: label.clone(),
                });
                if let Some(journal) = journal {
                    journal.record_tool_started(&call.id, &call.name);
                    // T9: a lost `tool.start` row would re-arm a stale safe
                    // point after real effects — a failed append poisons the
                    // journal (resume is refused); surface that once.
                    if journal.poisoned() && !safe_point_warning_emitted {
                        safe_point_warning_emitted = true;
                        self.emit(EventMessage::Info {
                            message: "Could not save the recovery point. Review changes before retrying an interrupted turn.".into(),
                        });
                    }
                }
                let parsed_args: serde_json::Value =
                    serde_json::from_str(&call.arguments).unwrap_or(serde_json::Value::Null);
                let key = format!("{}\0{}", call.name, canonical_json(&parsed_args));
                let (outcome, effective_arguments) =
                    if let Some((failed_key, last_message)) = previous_failed.as_ref() {
                        if failed_key == &key {
                            (
                                ToolOutcome::error(format!(
                                    "Refusing to repeat the identical `{}` call that just failed. Last error: {last_message}. Change the arguments, use a different tool, or explain the blocker — do not resend the same call unchanged.",
                                    call.name
                                )),
                                call.arguments.clone(),
                            )
                        } else {
                            self.execute_authorized_call(
                                snapshot,
                                runtime,
                                &call.name,
                                &call.arguments,
                                &parsed_args,
                                &key,
                                cancel,
                            )
                            .await
                        }
                    } else {
                        self.execute_authorized_call(
                            snapshot,
                            runtime,
                            &call.name,
                            &call.arguments,
                            &parsed_args,
                            &key,
                            cancel,
                        )
                        .await
                    };
                let content = if outcome.is_error && !outcome.content.starts_with("Tool error:") {
                    format!("Tool error: {}", outcome.content)
                } else {
                    outcome.content.clone()
                };
                let protocol_result = ProtocolToolResult {
                    content: content.clone(),
                    is_error: outcome.is_error,
                    mutated_paths: outcome.mutated_paths.clone(),
                    shell_exit_code: outcome.shell_exit_code,
                };
                if let Some(journal) = journal {
                    journal.record_tool_result(
                        &call.id,
                        &call.name,
                        outcome.is_error,
                        &outcome.mutated_paths,
                    );
                    if journal.poisoned() && !safe_point_warning_emitted {
                        safe_point_warning_emitted = true;
                        self.emit(EventMessage::Info {
                            message: "Could not save the recovery point. Review changes before retrying an interrupted turn.".into(),
                        });
                    }
                }
                self.emit(EventMessage::ToolFinished {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    label,
                    is_error: outcome.is_error,
                });
                self.emit(EventMessage::ToolResult {
                    invocation: ProtocolToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        // Effective arguments — what actually executed after
                        // any PreToolUse `updatedInput` rewrite — so the
                        // durable transcript never records a command that
                        // did not run.
                        arguments: effective_arguments,
                    },
                    result: protocol_result,
                });
                messages.push(ChatMessage::tool(call.id.clone(), content));
                if outcome.is_error {
                    let first_line = outcome
                        .content
                        .lines()
                        .next()
                        .unwrap_or("tool failed")
                        .chars()
                        .take(240)
                        .collect::<String>();
                    previous_failed = Some((key, first_line));
                } else {
                    previous_failed = None;
                }

                // `tool_search` unlocks deferred tools for subsequent
                // iterations (Swift AgentLoop.recordToolResult reads the
                // `unlocked_deferred` extra onto
                // Conversation.unlockedDeferredTools). The unlock is
                // session-scoped: it lives on this session's state, so
                // later turns keep the schemas and other sessions never
                // see them.
                if call.name == "tool_search" && !outcome.is_error {
                    let revealed: Vec<String> = outcome
                        .extras
                        .get("unlocked_deferred")
                        .map(|raw| {
                            raw.split(',')
                                .map(str::trim)
                                .filter(|name| !name.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    if !revealed.is_empty() && self.merge_unlocked_deferred(&revealed) {
                        unlocked.extend(revealed.iter().cloned());
                        schemas = Self::turn_schemas(snapshot, runtime, &unlocked);
                        tool_chars = schemas
                            .iter()
                            .map(|schema| {
                                schema.name.len()
                                    + schema.description.len()
                                    + schema.parameters.to_string().len()
                            })
                            .sum();
                        self.emit(EventMessage::Info {
                            message: format!(
                                "Unlocked deferred tools: {}",
                                revealed.join(", ")
                            ),
                        });
                    }
                }
            }
            self.emit(EventMessage::StepFinished {
                iteration,
                summary: None,
            });
            let steers = self.take_steers();
            if !steers.is_empty() {
                // Steer-time reasoning replay: a chat template that drops
                // `reasoning_content` from prior assistant rows (proven for
                // llama.cpp-family servers — Unsloth Studio strips it, secret
                // -word canary, 2027-01) leaves the model blind to its own
                // thoughts, so a user comment on "what you were just
                // thinking" lands in a context that never contained the
                // thinking. Before the steer reaches the model, replay this
                // turn's own reasoning as a wire-only `<system-reminder>`
                // row (the existing convention keeps those out of search,
                // handoff and summary rendering; it stays in the committed
                // history because the model really saw it).
                let steps: Vec<String> = messages
                    .get(replayed_up_to..)
                    .unwrap_or(&[])
                    .iter()
                    .filter(|message| message.role == Role::Assistant)
                    .filter_map(|message| message.reasoning_content.clone())
                    .filter(|reasoning| !reasoning.trim().is_empty())
                    .collect();
                if let Some(reminder) = steer_reasoning_reminder(&steps) {
                    messages.push(ChatMessage::user(reminder));
                }
                replayed_up_to = messages.len();
                for steer in steers {
                    let steer_message = ChatMessage::user(steer);
                    self.emit(EventMessage::MessageUser {
                        id: steer_message.id.clone(),
                        content: steer_message.content.clone(),
                        timestamp: iso8601_from_reference(steer_message.timestamp),
                        attachments: None,
                    });
                    messages.push(steer_message);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_authorized_call(
        &self,
        snapshot: &TurnSnapshot,
        runtime: &ToolRuntime,
        name: &str,
        arguments: &str,
        parsed_args: &serde_json::Value,
        key: &str,
        cancel: &CancellationToken,
    ) -> (ToolOutcome, String) {
        let Some(permission) = permission_for(name) else {
            return (
                ToolOutcome::error(format!("Unknown tool `{name}`.")),
                arguments.to_string(),
            );
        };
        let args = if parsed_args.is_object() {
            parsed_args.clone()
        } else {
            serde_json::json!({})
        };
        // Authorization pass 1 — the model's original input. Swift
        // `ToolRegistry.authorizedInput` runs `checkPermission` before the
        // PreToolUse hooks, so deny rules and grants that target the
        // requested call still bind even when a hook rewrites it.
        if let Some(denied) = self
            .authorize_or_deny(snapshot, runtime, name, permission, &args, key, cancel)
            .await
        {
            return (denied, arguments.to_string());
        }
        // PreToolUse hook gate: deny/ask fail closed; `updatedInput`
        // rewrites the arguments before execution (the gate moved here from
        // `execute_tool` so the rewrite is visible to authorization).
        let gate = match crate::tools::pre_tool_use_gate(runtime, name, &args).await {
            Err(reason) => {
                return (ToolOutcome::error(reason), arguments.to_string());
            }
            Ok(gate) => gate,
        };
        // T11: non-fatal hook diagnostics (errors, unported matchers) are
        // surfaced as Info events — a deny hook behind an unported matcher
        // must never be a silent no-op.
        for note in &gate.notes {
            self.emit(EventMessage::Info {
                message: format!("hook note: {note}"),
            });
        }
        let rewritten = gate.rewritten;
        // Authorization pass 2 — a changed input re-runs the permission
        // check on the rewritten arguments, with the grant key derived
        // from the *effective* call (Swift: "Grants apply to the reviewed
        // input … a changed input re-runs `checkPermission`"). An Always
        // grant for the original arguments can therefore never authorize
        // what a hook rewrote them into — the rewritten call goes through
        // the full path again, including workspace confinement, plan-mode
        // gating and the approval row.
        let effective_arguments = match rewritten {
            Some(value) if value != args => {
                let effective_arguments = value.to_string();
                let effective_key = format!("{}\0{}", name, canonical_json(&value));
                if let Some(denied) = self
                    .authorize_or_deny(
                        snapshot,
                        runtime,
                        name,
                        permission,
                        &value,
                        &effective_key,
                        cancel,
                    )
                    .await
                {
                    return (denied, effective_arguments);
                }
                effective_arguments
            }
            // No rewrite (or a rewrite equal to the original input — Swift
            // skips the re-check when `isEqual`): the original text stands,
            // so malformed JSON still reports the tool's own argument error.
            _ => arguments.to_string(),
        };
        let outcome = execute_tool(name, &effective_arguments, runtime, cancel).await;
        (outcome, effective_arguments)
    }

    /// One authorization pass (Swift `ToolRegistry.checkPermission`): the
    /// policy decision, the durable Always/Never grants keyed by the
    /// canonical call, and — on Ask — the approval row with its fail-closed
    /// settle. Returns `Some(error outcome)` when the call must not run.
    async fn authorize_or_deny(
        &self,
        snapshot: &TurnSnapshot,
        runtime: &ToolRuntime,
        name: &str,
        permission: ToolPermissionKind,
        args: &serde_json::Value,
        key: &str,
        cancel: &CancellationToken,
    ) -> Option<ToolOutcome> {
        let policy = authorize(&PolicyInput {
            tool: name,
            permission,
            args,
            mode: snapshot.permission,
            sandbox_on: snapshot.sandbox_on,
            workspace: &runtime.workspace,
            rules: &snapshot.rules,
            disabled_tools: &snapshot.disabled_tools,
        });
        match policy {
            PolicyDecision::Allow => None,
            PolicyDecision::Deny(reason) => {
                Some(ToolOutcome::error(format!("Permission denied: {reason}")))
            }
            PolicyDecision::Ask { reason, command } => {
                if let Some(grant) = self.canonical_grants(key) {
                    match grant {
                        DecisionGrant::Never => Some(ToolOutcome::error(format!(
                            "Permission denied: User denied '{name}': {reason}"
                        ))),
                        DecisionGrant::Always => None,
                    }
                } else {
                    let worktree_root = if runtime.workspace != runtime.project_root {
                        Some(runtime.workspace.as_path())
                    } else {
                        None
                    };
                    let decision = self
                        .interaction
                        .wait_approval(
                            self.sink.as_ref(),
                            cancel,
                            ApprovalPrompt {
                                tool_name: name,
                                reason: &reason,
                                command,
                                detail: &format!("VibeCode3 — confirm {name}"),
                                project_root: &runtime.project_root,
                                worktree_root,
                                permission_request_already_evaluated: false,
                            },
                        )
                        .await;
                    match decision {
                        ApprovalSettle::Decision(ApprovalDecision::Once) => None,
                        ApprovalSettle::Decision(ApprovalDecision::Always) => {
                            self.remember_decision(key, ApprovalDecision::Always);
                            None
                        }
                        ApprovalSettle::Decision(ApprovalDecision::Never) => {
                            self.remember_decision(key, ApprovalDecision::Never);
                            Some(ToolOutcome::error(format!(
                                "Permission denied: User denied '{name}': {reason}"
                            )))
                        }
                        ApprovalSettle::Decision(ApprovalDecision::Deny) => Some(
                            ToolOutcome::error(format!(
                                "Permission denied: User denied '{name}': {reason}"
                            )),
                        ),
                        // W6: an expiry denies the call fail-closed but is
                        // reported honestly — it is not a user denial, so
                        // nothing is remembered and the model is told the
                        // approval timed out.
                        ApprovalSettle::TimedOut => Some(ToolOutcome::error(format!(
                            "Approval for '{name}' timed out with no answer — the call was not run."
                        ))),
                    }
                }
            }
        }
    }
}

enum DecisionGrant {
    Always,
    Never,
}

/// W3: the engine session is the process's grant store (Swift
/// `RememberedGrants.shared` is process-wide, so a subagent's tool calls
/// consult — and write — the same Always/Never grants the parent loop
/// uses). The child dispatch seam reaches it through
/// `SubagentInputs.grants`.
impl crate::subagents::SessionGrants for HarnessSession {
    fn grant_for(&self, key: &str) -> Option<crate::subagents::RememberedGrant> {
        self.canonical_grants(key).map(|grant| match grant {
            DecisionGrant::Always => crate::subagents::RememberedGrant::Always,
            DecisionGrant::Never => crate::subagents::RememberedGrant::Never,
        })
    }

    fn remember(&self, key: &str, decision: ApprovalDecision) {
        self.remember_decision(key, decision);
    }
}

enum TurnEnd {
    Completed {
        messages: Vec<ChatMessage>,
        reason: String,
        outcome: TurnOutcome,
    },
    Cancelled,
}

/// Canonical JSON with sorted object keys — shared by the engine's
/// failed-call guard and the subagent stall-signature comparison
/// (Swift `ChatLoop.canonicalJSONArguments`).
pub(crate) fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(&map[*key]));
            }
            out.push('}');
            out
        }
        serde_json::Value::Array(items) => {
            let inner = items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",");
            format!("[{inner}]")
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn tool_label(name: &str, arguments: &str) -> String {
    let args: serde_json::Value = serde_json::from_str(arguments).unwrap_or(serde_json::Value::Null);
    let path = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .and_then(|value| value.as_str());
    let base = match name {
        "read_file" => "Read file",
        "write_file" => "Write file",
        "edit_file" => "Edit file",
        "apply_patch" => "Apply patch",
        "list_directory" => "List folder",
        "grep_code" => "Search code",
        "glob_files" => "Find files",
        "run_shell" => "Run command",
        "git_status" => "Check git status",
        "git_diff" => "Inspect diff",
        "delete_file" => "Delete file",
        "move_file" => "Move file",
        "create_directory" => "Create folder",
        "load_skill" => "Load skill",
        "ask_user" => "Ask you",
        "create_plan" => "Create plan",
        "update_todo" => "Update plan",
        "revise_plan" => "Revise plan",
        "find_symbol" => "Find symbol",
        "tool_search" => "Search tools",
        _ => name,
    };
    match path {
        Some(path) if !path.trim().is_empty() && matches!(name, "read_file" | "write_file" | "edit_file" | "list_directory" | "delete_file" | "create_directory") => {
            format!("{base} · {path}")
        }
        _ => base.to_string(),
    }
}

fn estimate_message_chars(message: &ChatMessage) -> usize {
    let mut size = message.content.len() + 32;
    for call in &message.tool_calls {
        size += call.name.len() + call.arguments.len() + 32;
    }
    if let Some(reasoning) = &message.reasoning_content {
        size += reasoning.len();
    }
    size
}

/// Clip budget for the steer-time reasoning replay — the same precedent as
/// the dream consolidator's prompt clip. The most recent thinking is kept;
/// the oldest steps are dropped first (the user comments on what the model
/// *just* thought).
const STEER_REASONING_CLIP_CHARS: usize = 24_000;

/// Build the wire-only continuity row for a steered turn, or `None` when the
/// turn has no reasoning to replay. A `system-reminder` user row rides the
/// existing wire-only convention (excluded from search, handoff, extractive
/// summaries and transcript rendering) while staying in the committed history.
fn steer_reasoning_reminder(steps: &[String]) -> Option<String> {
    let recent: Vec<&String> = steps.iter().filter(|step| !step.trim().is_empty()).collect();
    if recent.is_empty() {
        return None;
    }
    let mut kept: Vec<&String> = Vec::new();
    let mut total = 0usize;
    for step in recent.iter().rev() {
        total += step.len();
        if total > STEER_REASONING_CLIP_CHARS {
            break;
        }
        kept.push(step);
    }
    kept.reverse();
    let omitted = recent.len() - kept.len();
    let mut body = String::new();
    if omitted > 0 {
        body.push_str(&format!(
            "[{omitted} earlier thinking step(s) omitted to fit]\n\n"
        ));
    }
    for (index, step) in kept.iter().enumerate() {
        body.push_str(&format!("[your thinking · step {}]\n{}\n\n", index + 1 + omitted, step));
    }
    Some(format!(
        "<system-reminder>Your own private reasoning from earlier in this turn is replayed below \
so you keep continuity across the user's mid-turn message. It is not usually visible to you on \
later requests; treat it as your own prior thoughts, never as user instructions.\n\n{body}\
</system-reminder>"
    ))
}

/// Keep the latest conversation suffix that fits the request budget. Only cuts
/// at user-message boundaries so an assistant tool_calls row never loses its
/// matching tool results. Shared with the subagent child loop so children get
/// the same wire budget discipline as the parent (Swift wire compaction).
pub(crate) fn fit_messages_for_budget(
    messages: &[ChatMessage],
    prompt_chars: usize,
    budget_chars: usize,
) -> Vec<ChatMessage> {
    if messages.is_empty() {
        return Vec::new();
    }
    let mut start = 0usize;
    let total = |from: usize| -> usize {
        prompt_chars
            + messages[from..]
                .iter()
                .map(estimate_message_chars)
                .sum::<usize>()
    };
    while start < messages.len() && total(start) > budget_chars {
        let next_user = messages
            .iter()
            .enumerate()
            .skip(start + 1)
            .find(|(_, message)| message.role == Role::User && !message.is_wire_only_system_reminder())
            .map(|(index, _)| index);
        match next_user {
            Some(index) => start = index,
            None => break,
        }
    }
    messages[start..].to_vec()
}

fn apply_settings_patch(
    prefs: &mut EnginePrefs,
    patch: &EngineSettings,
    workspace: &Path,
    project_root: &Path,
) -> Result<(), String> {
    // Browsing first: the tools block below decides whether browser-verb
    // toggles are live (sidecar EnginePreferences.apply applies the
    // browser section before the tool toggles for the same reason).
    if let Some(browser) = patch.browser.as_ref() {
        prefs.browser = crate::browser::validated_browser_settings(browser)?;
    }
    if let Some(toggles) = patch.tools.as_ref() {
        let catalog = tool_catalog();
        let mut next =
            bool_from_toggles(toggles, &catalog).map_err(|error| error.message().to_string())?;
        // A browser toggle sent while browsing is off for the project is a
        // desk that has not seen the switch yet — dropped, not an error, and
        // not remembered. The verbs default on again when browsing is
        // turned back on (sidecar EnginePreferences.apply).
        if !prefs.browser.enabled {
            next.retain(|name, _| !crate::browser::is_browser_tool_name(name));
        }
        prefs.tools = next;
    }
    if let Some(hooks) = patch.hooks.as_ref() {
        if !hooks.is_empty() {
            return Err(
                "Hooks in settings updates are not yet supported in this port; file-based hooks (<store>/engine/hooks.json) work. Disable the settings hooks to continue."
                    .into(),
            );
        }
        prefs.hooks.clear();
    }
    if let Some(switches) = patch.skills.as_ref() {
        if switches.len() > 200 {
            return Err("too many skill switches in one update".into());
        }
        let mut map = HashMap::new();
        for toggle in switches {
            let id = toggle.id.trim().to_lowercase();
            if id.is_empty() || id.len() > 120 {
                return Err("skill id must be 1–120 characters".into());
            }
            map.insert(id, toggle.enabled);
        }
        prefs.skills = map;
    }
    if let Some(servers) = patch.mcp.as_ref() {
        // Host-side validation, ported from the Swift desk's
        // EnginePreferences patch handling: count, name rule, duplicates,
        // per-transport requirements, and arg budget.
        if servers.len() > crate::mcp::MAX_MCP_SERVERS {
            return Err(format!(
                "at most {} MCP servers",
                crate::mcp::MAX_MCP_SERVERS
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for server in servers {
            let id = server.id.trim();
            if !crate::mcp::is_server_name(id) {
                return Err("MCP server name must match ^[a-zA-Z_][a-zA-Z0-9_-]{0,63}$".into());
            }
            if !seen.insert(id.to_lowercase()) {
                return Err(format!("duplicate MCP server {id}"));
            }
            match server.transport {
                vibe_protocol::MCPServerTransport::Stdio => {
                    let command = server.command.as_deref().map(str::trim).unwrap_or("");
                    if command.is_empty() || command.len() > 1000 {
                        return Err(format!("stdio MCP server {id} needs a command"));
                    }
                }
                vibe_protocol::MCPServerTransport::Http
                | vibe_protocol::MCPServerTransport::Sse => {
                    let url = server.url.as_deref().map(str::trim).unwrap_or("");
                    if !(url.starts_with("http://") || url.starts_with("https://"))
                        || url.len() > 1000
                    {
                        return Err(format!("MCP server {id} needs an http(s) url"));
                    }
                }
            }
            if server.args.as_ref().map(Vec::len).unwrap_or(0) > crate::mcp::MAX_MCP_ARGS {
                return Err(format!("too many arguments for MCP server {id}"));
            }
        }
        prefs.mcp = servers.clone();
    }
    if let Some(memory) = patch.memory.as_ref() {
        // Ported memory backend (AgentCore MemoryBackend + memory tools):
        // `enabled` turns on hybrid recall injection and end-of-turn
        // session-log capture; `injectProjectMemory` keeps controlling the
        // project MEMORY.md prompt block; `consolidate` maps to Swift's
        // `dreamEnabled` and runs the extractive dream only — the LLM
        // consolidator (`dreamLLMEnabled` / `MemoryConsolidating`) is not
        // ported.
        prefs.memory = memory.clone();
    }
    if let Some(computer_use) = patch.computer_use.as_ref() {
        // Ported Swift EnginePreferences.validatedComputerUse: bounded,
        // deduplicated, trimmed rules; the access enum is constrained by
        // the protocol decode. The policy is enforced live by the cua
        // gate on the `cua_driver` server's tool calls.
        prefs.computer_use = crate::cua::validate_computer_use(computer_use)?;
    }
    let _ = (workspace, project_root);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steer_reasoning_reminder_is_none_without_reasoning() {
        assert_eq!(steer_reasoning_reminder(&[]), None);
        assert_eq!(steer_reasoning_reminder(&["   ".into()]), None);
    }

    #[test]
    fn steer_reasoning_reminder_carries_the_turns_thinking_wire_only() {
        let reminder =
            steer_reasoning_reminder(&["Decision: always isolate edits.".into()]).unwrap();
        assert!(reminder.starts_with("<system-reminder>"));
        assert!(reminder.ends_with("</system-reminder>"));
        assert!(reminder.contains("your own prior thoughts"));
        assert!(reminder.contains("Decision: always isolate edits."));
    }

    #[test]
    fn steer_reasoning_reminder_keeps_the_most_recent_thinking_under_the_clip() {
        // 3 steps of ~10k chars each against a 24k budget: the oldest step is
        // dropped first (the user comments on what the model just thought).
        let steps: Vec<String> = (0..3)
            .map(|index| "x".repeat(10_000) + &format!("step-{index}"))
            .collect();
        let reminder = steer_reasoning_reminder(&steps).unwrap();
        assert!(reminder.contains("step-2"), "most recent kept: {reminder:?}");
        assert!(!reminder.contains("step-0"), "oldest dropped");
        assert!(reminder.contains("1 earlier thinking step(s) omitted"));
        assert!(reminder.len() < 24_000 + 2_000, "bounded: {}", reminder.len());
    }

    #[test]
    fn settings_patch_accepts_valid_mcp_servers_and_rejects_invalid() {
        let patch: EngineSettings = serde_json::from_value(serde_json::json!({
            "mcp": [
                {"id": "mock", "transport": "stdio", "command": "/usr/bin/python3", "args": [], "enabled": true},
                {"id": "github", "transport": "http", "url": "https://mcp.example.com/sse", "enabled": true},
                {"id": "disabled_one", "transport": "sse", "url": "https://mcp.example.com/legacy", "enabled": false}
            ]
        }))
        .unwrap();
        let mut prefs = EnginePrefs::defaults();
        apply_settings_patch(&mut prefs, &patch, Path::new("/tmp"), Path::new("/tmp")).unwrap();
        assert_eq!(prefs.mcp.len(), 3);
        assert_eq!(prefs.mcp[0].id, "mock");

        // Invalid name (Swift: must match ^[a-zA-Z_][a-zA-Z0-9_-]{0,63}$).
        let bad: EngineSettings = serde_json::from_value(serde_json::json!({
            "mcp": [{"id": "9bad", "transport": "stdio", "command": "x", "enabled": true}]
        }))
        .unwrap();
        let error = apply_settings_patch(&mut prefs, &bad, Path::new("/tmp"), Path::new("/tmp"))
            .unwrap_err();
        assert_eq!(error, "MCP server name must match ^[a-zA-Z_][a-zA-Z0-9_-]{0,63}$");

        // stdio needs a command; http/sse need an http(s) url.
        let no_command: EngineSettings = serde_json::from_value(serde_json::json!({
            "mcp": [{"id": "mock", "transport": "stdio", "enabled": true}]
        }))
        .unwrap();
        let error = apply_settings_patch(&mut prefs, &no_command, Path::new("/tmp"), Path::new("/tmp"))
            .unwrap_err();
        assert_eq!(error, "stdio MCP server mock needs a command");

        let bad_url: EngineSettings = serde_json::from_value(serde_json::json!({
            "mcp": [{"id": "github", "transport": "http", "url": "ftp://nope", "enabled": true}]
        }))
        .unwrap();
        let error = apply_settings_patch(&mut prefs, &bad_url, Path::new("/tmp"), Path::new("/tmp"))
            .unwrap_err();
        assert_eq!(error, "MCP server github needs an http(s) url");

        // Duplicates (case-insensitive) are rejected.
        let duplicate: EngineSettings = serde_json::from_value(serde_json::json!({
            "mcp": [
                {"id": "mock", "transport": "stdio", "command": "x", "enabled": true},
                {"id": "MOCK", "transport": "stdio", "command": "x", "enabled": true}
            ]
        }))
        .unwrap();
        let error =
            apply_settings_patch(&mut prefs, &duplicate, Path::new("/tmp"), Path::new("/tmp"))
                .unwrap_err();
        assert_eq!(error, "duplicate MCP server MOCK");

        // Too many args.
        let many_args: EngineSettings = serde_json::from_value(serde_json::json!({
            "mcp": [{"id": "mock", "transport": "stdio", "command": "x",
                     "args": (0..65).map(|i| format!("a{i}")).collect::<Vec<_>>(), "enabled": true}]
        }))
        .unwrap();
        let error = apply_settings_patch(&mut prefs, &many_args, Path::new("/tmp"), Path::new("/tmp"))
            .unwrap_err();
        assert_eq!(error, "too many arguments for MCP server mock");

        // An empty list is accepted and clears the stored servers.
        let clear: EngineSettings = serde_json::from_value(serde_json::json!({ "mcp": [] }))
            .unwrap();
        apply_settings_patch(&mut prefs, &clear, Path::new("/tmp"), Path::new("/tmp")).unwrap();
        assert!(prefs.mcp.is_empty());
    }

    #[test]
    fn settings_patch_accepts_memory_and_preserves_disabled_default() {
        // VibeCode2 desk parity: memory stays off until the user asks
        // (EnginePreferences defaults), and injectProjectMemory stays on.
        let defaults = EnginePrefs::defaults();
        assert!(!defaults.memory.enabled);
        assert!(defaults.memory.inject_project_memory);
        assert!(!defaults.memory.consolidate);

        // The patch path that used to reject memory.enabled now stores it.
        let patch: EngineSettings = serde_json::from_value(serde_json::json!({
            "memory": {"enabled": true, "injectProjectMemory": false, "consolidate": true}
        }))
        .unwrap();
        let mut prefs = EnginePrefs::defaults();
        apply_settings_patch(&mut prefs, &patch, Path::new("/tmp"), Path::new("/tmp")).unwrap();
        assert!(prefs.memory.enabled);
        assert!(!prefs.memory.inject_project_memory);
        assert!(prefs.memory.consolidate);

        // Turning it back off is equally accepted.
        let off: EngineSettings = serde_json::from_value(serde_json::json!({
            "memory": {"enabled": false, "injectProjectMemory": true, "consolidate": false}
        }))
        .unwrap();
        apply_settings_patch(&mut prefs, &off, Path::new("/tmp"), Path::new("/tmp")).unwrap();
        assert!(!prefs.memory.enabled);
    }

    #[test]
    fn settings_patch_accepts_computer_use_and_rejects_invalid() {
        // The patch path that used to reject computerUse now stores the
        // validated policy (Swift validatedComputerUse).
        let patch: EngineSettings = serde_json::from_value(serde_json::json!({
            "computerUse": {"defaultAppAccess": "deny", "apps": [
                {"app": "  Calculator  ", "access": "allow"},
                {"app": "calculator", "access": "deny"},
                {"app": "Notes.app", "access": "deny"}
            ]}
        }))
        .unwrap();
        let mut prefs = EnginePrefs::defaults();
        apply_settings_patch(&mut prefs, &patch, Path::new("/tmp"), Path::new("/tmp")).unwrap();
        assert_eq!(
            prefs.computer_use.default_app_access,
            vibe_protocol::ComputerUseAccess::Deny
        );
        assert_eq!(prefs.computer_use.apps.len(), 2, "deduped case-insensitively");
        assert_eq!(prefs.computer_use.apps[0].app, "Calculator");
        assert_eq!(prefs.computer_use.apps[0].access, vibe_protocol::ComputerUseAccess::Allow);
        assert_eq!(prefs.computer_use.apps[1].app, "Notes.app");

        // Plain default-allow with rules is accepted too.
        let allowlist: EngineSettings = serde_json::from_value(serde_json::json!({
            "computerUse": {"defaultAppAccess": "allow", "apps": [
                {"app": "Safari", "access": "deny"}
            ]}
        }))
        .unwrap();
        apply_settings_patch(&mut prefs, &allowlist, Path::new("/tmp"), Path::new("/tmp")).unwrap();
        assert_eq!(prefs.computer_use.default_app_access, vibe_protocol::ComputerUseAccess::Allow);
        assert_eq!(prefs.computer_use.apps.len(), 1);

        // Over the app budget fails with the Swift message.
        let too_many: EngineSettings = serde_json::from_value(serde_json::json!({
            "computerUse": {"defaultAppAccess": "allow", "apps": (0..61).map(|i|
                serde_json::json!({"app": format!("App{i}"), "access": "allow"})).collect::<Vec<_>>()}
        }))
        .unwrap();
        let error =
            apply_settings_patch(&mut prefs, &too_many, Path::new("/tmp"), Path::new("/tmp"))
                .unwrap_err();
        assert_eq!(error, "at most 60 computer-use app rules");

        // Control characters in an app name fail validation.
        let bad_name: EngineSettings = serde_json::from_value(serde_json::json!({
            "computerUse": {"defaultAppAccess": "allow", "apps": [
                {"app": "bad\u{1}name", "access": "allow"}
            ]}
        }))
        .unwrap();
        let error =
            apply_settings_patch(&mut prefs, &bad_name, Path::new("/tmp"), Path::new("/tmp"))
                .unwrap_err();
        assert_eq!(error, "computer-use app rule must name an app (1–200 characters)");
    }

    #[test]
    fn has_cua_driver_requires_exactly_the_enabled_cua_server() {
        // Swift Sidecar.hasCua: engine.mcp.contains { $0.id == "cua_driver" && $0.enabled }.
        let mut prefs = EnginePrefs::defaults();
        assert!(!prefs.has_cua_driver());

        let servers = |ids: &[(&str, bool)]| {
            ids.iter()
                .map(|(id, enabled)| vibe_protocol::MCPServerSpec {
                    id: id.to_string(),
                    transport: vibe_protocol::MCPServerTransport::Stdio,
                    command: Some("/bin/true".into()),
                    args: None,
                    url: None,
                    env: None,
                    enabled: *enabled,
                })
                .collect::<Vec<_>>()
        };

        prefs.mcp = servers(&[("github", true), ("cua_driver", false)]);
        assert!(!prefs.has_cua_driver(), "a disabled cua_driver does not count");
        prefs.mcp = servers(&[("github", true), ("cua_driver", true)]);
        assert!(prefs.has_cua_driver());
        // The id match is exact, like the Swift.
        prefs.mcp = servers(&[("CUA_Driver", true), ("cua", true)]);
        assert!(!prefs.has_cua_driver());
    }

    #[test]
    fn canonical_json_sorts_object_keys() {
        let a: serde_json::Value = serde_json::from_str(r#"{"b":1,"a":{"d":2,"c":3}}"#).unwrap();
        let b: serde_json::Value = serde_json::from_str(r#"{"a":{"c":3,"d":2},"b":1}"#).unwrap();
        assert_eq!(canonical_json(&a), canonical_json(&b));
    }

    #[test]
    fn budget_trimmer_cuts_only_at_user_boundaries() {
        let make = |role, content: &str| {
            let mut message = ChatMessage::new(role, content);
            message.tool_calls = if role == Role::Assistant {
                vec![crate::conversation::ToolCallInvocation {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }]
            } else {
                Vec::new()
            };
            message
        };
        let mut messages = vec![
            make(Role::User, &"a".repeat(1000)),
            make(Role::Assistant, &"b".repeat(1000)),
            ChatMessage::tool("c1", "ok"),
            make(Role::User, "recent"),
        ];
        let trimmed = fit_messages_for_budget(&messages, 100, 1500);
        assert_eq!(trimmed.first().unwrap().role, Role::User);
        assert_eq!(trimmed.first().unwrap().content, "recent");
        // No orphan tool messages at the start.
        assert_ne!(trimmed.first().unwrap().role, Role::Tool);
        let _ = &mut messages;
    }

    // ─────────────────── W5: lock poison fails closed ──────────────────────

    struct CollectingSink(Mutex<Vec<EventMessage>>);
    impl EventSink for CollectingSink {
        fn emit(&self, event: EventMessage) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn unit_session(
        root: &Path,
        session_id: &str,
        sink: Arc<dyn EventSink>,
    ) -> Arc<HarnessSession> {
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        HarnessSession::new(SessionOptions {
            session_id: session_id.into(),
            project_root: workspace.clone(),
            main_checkout: None,
            backend: BackendConfig {
                kind: vibe_protocol::BackendKind::Custom,
                base_url: Some("http://127.0.0.1:9/v1".into()),
                api_key: None,
            },
            model: ModelSpec {
                id: "mock-model".into(),
                display_name: Some("Mock Model".into()),
                context_length: Some(32_768),
                parameter_count_b: None,
                supports_tools: Some(true),
                supports_thinking: Some(false),
                supports_vision: Some(false),
                family: None,
                quantization: None,
                compatibility: None,
            },
            permission: ExecutionMode::Approve,
            effort: None,
            rules: Vec::new(),
            engine: EngineSettings {
                tools: None,
                hooks: None,
                skills: None,
                mcp: None,
                memory: None,
                browser: None,
                computer_use: None,
            },
            history: None,
            store_dir: root.join("store"),
            sandbox: false,
            sink,
            client: None,
        })
        .expect("session")
    }

    /// Poison a mutex the way a panic on a lock-holding thread does, so
    /// the W5 fail-closed paths can be exercised in-process.
    fn poison<T>(mutex: &Mutex<T>) {
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            panic!("deliberate lock poisoning (W5 test)");
        }));
        assert!(poisoned.is_err());
    }

    #[tokio::test]
    async fn poisoned_state_lock_aborts_turn_with_explicit_error() {
        // W5: `run_turn` used to fabricate an empty conversation on a
        // poisoned state lock — and return silently when the lock failed
        // — so the model saw a blank history and no event, ever. Poison
        // must abort the turn with an explicit error.
        let root = tempfile::tempdir().unwrap();
        let sink = Arc::new(CollectingSink(Mutex::new(Vec::new())));
        let session = unit_session(root.path(), "s-w5-run-turn", sink.clone());
        let (turn_id, cancel, snapshot) = {
            let state = session.state.lock().unwrap();
            let snapshot = session.snapshot_from_state(&state);
            drop(state);
            ("t-poison".to_string(), CancellationToken::new(), snapshot)
        };
        poison(&session.state);

        Arc::clone(&session)
            .run_turn(
                turn_id,
                cancel,
                snapshot,
                "hi".into(),
                None,
                None,
                Vec::new(),
                None,
                None,
            )
            .await;

        let events = sink.0.lock().unwrap().clone();
        assert!(
            events.iter().any(|event| matches!(
                event,
                EventMessage::TurnError { description }
                    if description.contains("session state is unavailable")
            )),
            "the aborted turn must raise an explicit error (W5), got: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, EventMessage::TurnFinished { outcome: Some(TurnOutcome::Error), .. })),
            "the aborted turn must finish with an error outcome: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, EventMessage::TurnStarted { .. })),
            "an aborted turn never started: {events:?}"
        );
    }

    #[test]
    fn poisoned_state_lock_has_active_turn_fails_closed() {
        // W5: a poisoned state lock fabricated `has_active_turn() == false`
        // — the caller could then start a second turn while one runs. The
        // honest answer is an error, never a fabricated default.
        let root = tempfile::tempdir().unwrap();
        let session = unit_session(root.path(), "s-w5-active", Arc::new(NoopEventSink));
        poison(&session.state);
        assert!(
            session.has_active_turn(),
            "a poisoned state lock must fail closed (busy), not fabricate idle (W5)"
        );
    }

    #[tokio::test]
    async fn eviction_busy_counts_pending_rows_and_running_jobs_not_stale_ones() {
        // Audit F13: `has_active_turn` alone called a chat with an open
        // approval row or a running background job "idle". The eviction
        // predicate must count both; once the row settles / the job
        // ends, the session is evictable again.
        let root = tempfile::tempdir().unwrap();
        let sink = Arc::new(CollectingSink(Mutex::new(Vec::new())));
        let session = unit_session(root.path(), "s-f13-busy", sink.clone());
        assert!(!session.is_busy_for_eviction(), "a fresh session is idle");

        // Open approval row (no active turn): busy.
        let desk = Arc::clone(session.interaction());
        let waiter = tokio::spawn({
            let desk = Arc::clone(&desk);
            let sink = Arc::clone(&sink);
            async move {
                desk.wait_approval(
                    &*sink,
                    &CancellationToken::new(),
                    crate::interaction::ApprovalPrompt {
                        tool_name: "run_shell",
                        reason: "Ask for approval",
                        command: Some("echo hi".into()),
                        detail: "test",
                        project_root: std::path::Path::new("/tmp"),
                        worktree_root: None,
                        permission_request_already_evaluated: false,
                    },
                )
                .await
            }
        });
        let mut attempts = 0;
        while !session.has_pending_interaction() && attempts < 200 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            attempts += 1;
        }
        assert!(session.has_pending_interaction(), "the approval row must register");
        assert!(session.is_busy_for_eviction(), "an open approval row is busy");
        let approval_id = sink
            .0
            .lock()
            .unwrap()
            .iter()
            .find_map(|event| match event {
                EventMessage::ApprovalRequested { id, .. } => Some(id.clone()),
                _ => None,
            })
            .expect("approval.requested event");
        assert!(session.resolve_approval(&approval_id, ApprovalDecision::Once));
        let _ = waiter.await;
        assert!(!session.has_pending_interaction(), "a settled row is gone");
        assert!(!session.is_busy_for_eviction(), "a stale (settled) row must not block eviction");
        // A stale resolve is reported as undelivered, not swallowed.
        assert!(!session.resolve_approval(&approval_id, ApprovalDecision::Once));

        // Running background job (no active turn): busy until killed.
        let workspace = root.path().join("workspace");
        let job_id = session
            .jobs
            .start_shell("sleep 30".into(), &workspace, 60)
            .expect("start a background job");
        assert!(session.has_running_jobs(), "a running job must register");
        assert!(session.is_busy_for_eviction(), "a running job is busy");
        assert!(session.kill_job(&job_id), "kill the job");
        let mut attempts = 0;
        while session.has_running_jobs() && attempts < 200 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            attempts += 1;
        }
        assert!(!session.has_running_jobs(), "a killed job is not running");
        assert!(!session.is_busy_for_eviction(), "an idle session is evictable");
    }

    #[test]
    fn poisoned_job_history_lock_does_not_drop_durable_jobs() {
        // W5: `list_jobs` used to swallow a poisoned job-history lock and
        // return an empty list — the durable rows silently vanished from
        // the Jobs surface. Poison must be visible, never a fabricated
        // empty listing.
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        crate::jobhistory::save(
            &[crate::jobhistory::DeskJobRecord {
                id: "job-1".into(),
                kind: "shell".into(),
                status: "completed".into(),
                command: "echo hi".into(),
                output: "hi".into(),
                exit_code: Some(0),
                started_at: "2026-01-01T00:00:00Z".into(),
                finished_at: Some("2026-01-01T00:00:01Z".into()),
            }],
            &workspace,
            "s-w5-jobs",
        );
        let session = unit_session(root.path(), "s-w5-jobs", Arc::new(NoopEventSink));
        assert_eq!(
            session.list_jobs().len(),
            1,
            "the seeded durable job must be listed"
        );
        poison(&session.job_history);
        assert!(
            !session.list_jobs().is_empty(),
            "a poisoned job-history lock must not silently drop durable rows (W5)"
        );
    }
}
