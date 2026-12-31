//! In-process agent session: protocol/v0 commands in, events out.
//!
//! This replaces the Swift `vibecode2-headless` sidecar for the Tauri build.
//! The Tauri host owns the session registry (one `HarnessSession` per chat
//! key) and calls these methods directly; no child process, pipe or Swift
//! engine is involved.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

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
use crate::conversation::{iso8601_from_reference, ChatImagePayload, ChatMessage, PortableHistory, Role};
use crate::interaction::{ApprovalPrompt, InteractionDesk};
use crate::permissions::{authorize, PolicyDecision, PolicyInput, ToolPermissionKind};
use crate::prompt::{assemble_system_prompt, PromptInput};
use crate::skills::{self, DiscoveredSkill};
use crate::tools::{
    execute_tool, permission_for, tool_catalog, tool_schemas, Plan, ToolOutcome, ToolRuntime,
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
}

struct ActiveTurn {
    id: String,
    cancel: CancellationToken,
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
    checkpoints: CheckpointStore,
    read_paths: Arc<Mutex<HashSet<PathBuf>>>,
    plan: Arc<Mutex<Option<Plan>>>,
}

pub struct HarnessSession {
    id: String,
    workspace: PathBuf,
    project_root: PathBuf,
    main_checkout: Option<PathBuf>,
    store_dir: PathBuf,
    sandbox: bool,
    sink: Arc<dyn EventSink>,
    client: reqwest::Client,
    interaction: Arc<InteractionDesk>,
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
    sandbox_on: bool,
    skills: Vec<DiscoveredSkill>,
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

fn discover_session_skills(workspace: &Path, project_root: &Path) -> Vec<DiscoveredSkill> {
    let main = if workspace != project_root {
        Some(workspace)
    } else {
        None
    };
    skills::discover(project_root, main)
}

fn session_backend_valid(backend: &BackendConfig) -> Result<(), EngineError> {
    if let Some(raw) = backend.base_url.as_deref().filter(|url| !url.trim().is_empty()) {
        validate_backend_url(raw, Some(backend.kind))
            .map_err(EngineError::BadRequest)?;
    }
    Ok(())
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

        let mut prefs = EnginePrefs::defaults();
        // Apply the initial engine settings with the same validation as a
        // settings.update (unknown tool names fail session.start closed).
        apply_settings_patch(&mut prefs, &options.engine, &workspace, &project_root)
            .map_err(EngineError::BadRequest)?;

        let mut model = options.model;
        model.id = model_id;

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
            checkpoints,
            read_paths: Arc::new(Mutex::new(HashSet::new())),
            plan: Arc::new(Mutex::new(None)),
        };

        Ok(Arc::new(Self {
            id: session_id,
            workspace,
            project_root,
            main_checkout,
            store_dir: options.store_dir,
            sandbox: options.sandbox,
            sink: options.sink,
            client: options.client.unwrap_or_else(http_client),
            interaction: Arc::new(InteractionDesk::new()),
            state: Mutex::new(state),
        }))
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn has_active_turn(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.active_turn.is_some())
            .unwrap_or(false)
    }

    fn emit(&self, event: EventMessage) {
        self.sink.emit(event);
    }

    pub fn inspect_capabilities(&self) -> EngineReport {
        let (prefs, model) = match self.state.lock() {
            Ok(state) => (state.prefs.clone(), state.model.clone()),
            Err(_) => (EnginePrefs::defaults(), ModelSpec { id: "unknown".into(), display_name: None, context_length: None, parameter_count_b: None, supports_tools: None, supports_thinking: None, supports_vision: None, family: None, quantization: None, compatibility: None }),
        };
        let discovered = discover_session_skills(&self.workspace, &self.project_root);
        let mut tools: Vec<ToolState> = tool_catalog()
            .into_iter()
            .map(|(name, _, _)| ToolState {
                name: name.to_string(),
                enabled: prefs.tools.get(name).copied().unwrap_or(true),
                recommended: true,
                group: Some("core".into()),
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
                exists: false,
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
            let discovered = discover_session_skills(&self.workspace, &self.project_root);
            for toggle in switches {
                let id = toggle.id.trim().to_lowercase();
                if id.is_empty() {
                    return Err(EngineError::BadRequest("skill id must not be empty".into()));
                }
                if let Some(skill) = discovered.iter().find(|skill| skill.name.to_lowercase() == id) {
                    if skill.managed {
                        skills::set_model_invocable(&skill.file_path, toggle.enabled)
                            .map_err(EngineError::BadRequest)?;
                    }
                }
            }
        }
        state.prefs = next;
        drop(state);
        Ok(self.inspect_capabilities())
    }

    pub fn set_rules(&self, rules: Vec<PermissionRule>) -> Result<(), EngineError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| EngineError::Internal("session state is unavailable".into()))?;
        state.rules = rules;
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
        state.active_turn = Some(ActiveTurn {
            id: turn_id.clone(),
            cancel: cancel.clone(),
        });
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
                )
                .await;
        });
        Ok(turn_id)
    }

    fn snapshot_from_state(&self, state: &SessionState) -> TurnSnapshot {
        let disabled_tools: HashSet<String> = state
            .prefs
            .tools
            .iter()
            .filter(|(_, enabled)| !**enabled)
            .map(|(name, _)| name.clone())
            .collect();
        let skills = discover_session_skills(&self.workspace, &self.project_root);
        let sandbox_on = self.sandbox && state.permission != ExecutionMode::Full;
        TurnSnapshot {
            backend: state.backend.clone(),
            model: state.model.clone(),
            permission: state.permission,
            rules: state.rules.clone(),
            disabled_tools,
            memory_inject: state.prefs.memory.inject_project_memory,
            sandbox_on,
            skills,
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
        Ok(())
    }

    pub fn cancel(&self) -> bool {
        if let Ok(state) = self.state.lock() {
            if let Some(active) = state.active_turn.as_ref() {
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
        if self.has_active_turn() {
            return Err(EngineError::InvalidState(
                "Cannot restore files while a turn is running.".into(),
            ));
        }
        let checkpoints = self
            .state
            .lock()
            .map_err(|_| EngineError::Internal("session state is unavailable".into()))?
            .checkpoints
            .clone();
        let report = checkpoints
            .restore(turn_id.as_deref(), rewind)
            .map_err(EngineError::InvalidState)?;
        let mut rewound_messages = None;
        if rewind {
            if let Some(messages) = report.conversation_before.clone() {
                if let Ok(mut state) = self.state.lock() {
                    state.messages = messages.clone();
                }
                rewound_messages = PortableHistory::encode(&messages).ok();
            }
        }
        let message = report.message();
        self.emit(EventMessage::Info { message });
        Ok((report.turn_id, rewound_messages))
    }

    pub fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(active) = state.active_turn.take() {
                active.cancel.cancel();
            }
            state.pending_steers.clear();
        }
        self.interaction.cancel_all();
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

    async fn run_turn(
        self: Arc<Self>,
        turn_id: String,
        cancel: CancellationToken,
        snapshot: TurnSnapshot,
        text: String,
        display_text: Option<String>,
        attachments: Option<Vec<UserAttachment>>,
        images: Vec<ChatImagePayload>,
    ) {
        let initial_messages = match self.state.lock() {
            Ok(state) => state.messages.clone(),
            Err(_) => Vec::new(),
        };
        let checkpoints = match self.state.lock() {
            Ok(state) => state.checkpoints.clone(),
            Err(_) => return,
        };
        checkpoints.set_conversation_before(&turn_id, &initial_messages);
        self.emit(EventMessage::TurnStarted {
            turn_id: turn_id.clone(),
        });

        let mut user_message = ChatMessage::user(text.clone());
        user_message.images = images;
        self.emit(EventMessage::MessageUser {
            id: user_message.id.clone(),
            content: display_text.unwrap_or_else(|| text.clone()),
            timestamp: iso8601_from_reference(user_message.timestamp),
            attachments,
        });
        let mut messages = initial_messages.clone();
        messages.push(user_message);

        let runtime = ToolRuntime {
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
        };

        let result = self
            .run_loop(&turn_id, &cancel, &snapshot, &runtime, &mut messages)
            .await;

        // Clear active-turn state before any terminal event so a quick next
        // user.message can never race turn_active.
        let mut committed_history: Option<String> = None;
        match &result {
            Ok(TurnEnd::Completed { messages: final_messages, .. }) => {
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
    }

    async fn run_loop(
        &self,
        _turn_id: &str,
        cancel: &CancellationToken,
        snapshot: &TurnSnapshot,
        runtime: &ToolRuntime,
        messages: &mut Vec<ChatMessage>,
    ) -> Result<TurnEnd, EngineError> {
        let model = model_descriptor(&snapshot.model);
        let system_prompt = assemble_system_prompt(&PromptInput {
            workspace: &self.workspace,
            project_root: &self.project_root,
            main_checkout: self.main_checkout.as_deref(),
            model: &model,
            permission: snapshot.permission,
            sandbox_on: snapshot.sandbox_on,
            has_cua_driver: false,
            skills: &snapshot.skills,
            host_prompt: None,
            profile: None,
            memory_inject: snapshot.memory_inject,
        });
        let all_schemas = tool_schemas();
        let schemas: Vec<_> = if snapshot.model.supports_tools == Some(false) {
            Vec::new()
        } else {
            all_schemas
                .into_iter()
                .filter(|schema| !snapshot.disabled_tools.contains(&schema.name))
                .collect()
        };
        let tool_chars: usize = schemas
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

        loop {
            if cancel.is_cancelled() {
                return Ok(TurnEnd::Cancelled);
            }
            iteration += 1;
            self.emit(EventMessage::IterationStarted { iteration });
            self.emit(EventMessage::StepStarted { iteration });

            let request_messages = fit_messages_for_budget(
                messages,
                system_prompt.len() + tool_chars,
                budget_chars,
            );
            let request = ChatRequest::new(
                snapshot.model.id.clone(),
                system_prompt.clone(),
                request_messages,
                schemas.clone(),
            );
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
                    } => {
                        self.emit(EventMessage::Usage {
                            prompt_tokens,
                            completion_tokens,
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
                let parsed_args: serde_json::Value =
                    serde_json::from_str(&call.arguments).unwrap_or(serde_json::Value::Null);
                let key = format!("{}\0{}", call.name, canonical_json(&parsed_args));
                let outcome = if let Some((failed_key, last_message)) = previous_failed.as_ref() {
                    if failed_key == &key {
                        ToolOutcome::error(format!(
                            "Refusing to repeat the identical `{}` call that just failed. Last error: {last_message}. Change the arguments, use a different tool, or explain the blocker — do not resend the same call unchanged.",
                            call.name
                        ))
                    } else {
                        self.execute_authorized_call(snapshot, runtime, &call.name, &call.arguments, &parsed_args, &key, cancel)
                            .await
                    }
                } else {
                    self.execute_authorized_call(snapshot, runtime, &call.name, &call.arguments, &parsed_args, &key, cancel)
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
                        arguments: call.arguments.clone(),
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
            }
            self.emit(EventMessage::StepFinished {
                iteration,
                summary: None,
            });
            for steer in self.take_steers() {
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

    async fn execute_authorized_call(
        &self,
        snapshot: &TurnSnapshot,
        runtime: &ToolRuntime,
        name: &str,
        arguments: &str,
        parsed_args: &serde_json::Value,
        key: &str,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        let Some(permission) = permission_for(name) else {
            return ToolOutcome::error(format!("Unknown tool `{name}`."));
        };
        let args = if parsed_args.is_object() {
            parsed_args.clone()
        } else {
            serde_json::json!({})
        };
        let policy = authorize(&PolicyInput {
            tool: name,
            permission,
            args: &args,
            mode: snapshot.permission,
            sandbox_on: snapshot.sandbox_on,
            workspace: &runtime.workspace,
            rules: &snapshot.rules,
            disabled_tools: &snapshot.disabled_tools,
        });
        match policy {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny(reason) => {
                return ToolOutcome::error(format!("Permission denied: {reason}"));
            }
            PolicyDecision::Ask { reason, command } => {
                if let Some(grant) = self.canonical_grants(key) {
                    match grant {
                        DecisionGrant::Never => {
                            return ToolOutcome::error(format!(
                                "Permission denied: User denied '{name}': {reason}"
                            ));
                        }
                        DecisionGrant::Always => {}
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
                            },
                        )
                        .await;
                    match decision {
                        ApprovalDecision::Once => {}
                        ApprovalDecision::Always => {
                            self.remember_decision(key, decision);
                        }
                        ApprovalDecision::Never => {
                            self.remember_decision(key, decision);
                            return ToolOutcome::error(format!(
                                "Permission denied: User denied '{name}': {reason}"
                            ));
                        }
                        ApprovalDecision::Deny => {
                            return ToolOutcome::error(format!(
                                "Permission denied: User denied '{name}': {reason}"
                            ));
                        }
                    }
                }
            }
        }
        // After the approval row, execute with the original arguments text so
        // malformed JSON still reports the tool's own argument error.
        execute_tool(name, arguments, runtime, cancel).await
    }
}

enum DecisionGrant {
    Always,
    Never,
}

enum TurnEnd {
    Completed {
        messages: Vec<ChatMessage>,
        reason: String,
        outcome: TurnOutcome,
    },
    Cancelled,
}

fn canonical_json(value: &serde_json::Value) -> String {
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

/// Keep the latest conversation suffix that fits the request budget. Only cuts
/// at user-message boundaries so an assistant tool_calls row never loses its
/// matching tool results.
fn fit_messages_for_budget(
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
    if let Some(toggles) = patch.tools.as_ref() {
        let catalog = tool_catalog();
        prefs.tools = bool_from_toggles(toggles, &catalog).map_err(|error| error.message().to_string())?;
    }
    if let Some(hooks) = patch.hooks.as_ref() {
        if !hooks.is_empty() {
            return Err(
                "Hooks are not yet available in the Rust harness port. Disable them to continue."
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
        if !servers.is_empty() {
            return Err(
                "MCP servers are not yet available in the Rust harness port. Remove them to continue."
                    .into(),
            );
        }
        prefs.mcp.clear();
    }
    if let Some(memory) = patch.memory.as_ref() {
        if memory.enabled || memory.consolidate {
            return Err(
                "Memory indexing and consolidation are not yet available in the Rust harness port."
                    .into(),
            );
        }
        prefs.memory = memory.clone();
    }
    if let Some(browser) = patch.browser.as_ref() {
        if browser.enabled {
            return Err(
                "Browser automation is not yet available in the Rust harness port. Keep it disabled to continue."
                    .into(),
            );
        }
        if browser.allowed_hosts.len() > 60 {
            return Err("at most 60 browser hosts".into());
        }
        prefs.browser = browser.clone();
    }
    if let Some(computer_use) = patch.computer_use.as_ref() {
        if computer_use.apps.len() > 60 {
            return Err("at most 60 computer-use app rules".into());
        }
        if computer_use.default_app_access != vibe_protocol::ComputerUseAccess::Allow
            || !computer_use.apps.is_empty()
        {
            return Err(
                "Computer Use policy is not yet available in the Rust harness port.".into(),
            );
        }
        prefs.computer_use = computer_use.clone();
    }
    let _ = (workspace, project_root);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
