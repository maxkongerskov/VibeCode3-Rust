//! VibeCode3's workspace store, ported from `src/modules/projects/store.ts`.
//!
//! Files keep the same names and JSON shapes as the Electron main process so
//! the Tauri build can open an existing store without migration. Writes are
//! atomic (temp + rename), reads degrade to safe defaults on corruption, and
//! secrets never enter the renderer snapshot.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use vibe_protocol::{
    BackendConfig, BackendKind, PermissionRule, UserAttachment,
};

const STORE_VERSION: u32 = 1;
const API_KEY_MAX: usize = 4096;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn sha1_hex(text: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn project_id_for(root: &str) -> String {
    format!("p-{}", &sha1_hex(root)[..12])
}

pub fn browse_key(root: &str) -> String {
    format!("p-{}", &sha1_hex(root)[..12])
}

fn is_valid_id(raw: &str) -> bool {
    let mut chars = raw.chars();
    let Some(first) = chars.next() else { return false };
    if !(first.is_ascii_alphanumeric()) || raw.len() > 120 {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

pub fn is_absolute_path(raw: &str) -> bool {
    raw.starts_with('/') && !raw.contains('\0') && raw.len() <= 1100
}

fn normalize_absolute(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !is_absolute_path(trimmed) {
        return None;
    }
    let mut normalized = trimmed.to_string();
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    Some(normalized)
}

fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        path.extension().and_then(|ext| ext.to_str()).unwrap_or("json"),
        std::process::id()
    ));
    fs::write(&tmp, format!("{text}\n")).map_err(|error| error.to_string())?;
    fs::rename(&tmp, path).map_err(|error| error.to_string())
}

/// Atomic write for secret-bearing store files (`api-keys.json`): the temp
/// file is BORN 0600 and the mode change is checked, so the file holding
/// live API keys is never world-readable at any instant — not during the
/// write, and not in the window between the rename and a post-hoc chmod
/// (audit F7 found exactly that window, plus a `let _ =` that silently kept
/// the keys world-readable forever when the chmod failed).
fn write_json_private(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        path.extension().and_then(|ext| ext.to_str()).unwrap_or("json"),
        std::process::id()
    ));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::fs::PermissionsExt;
        let result = (|| -> Result<(), String> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|error| error.to_string())?;
            file.write_all(format!("{text}\n").as_bytes())
                .map_err(|error| error.to_string())?;
            // Re-assert on a pre-existing tmp (pid reuse) and propagate the
            // error: a failed chmod must fail the write, not be swallowed.
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
                .map_err(|error| error.to_string())?;
            fs::rename(&tmp, path).map_err(|error| error.to_string())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, format!("{text}\n")).map_err(|error| error.to_string())?;
        fs::rename(&tmp, path).map_err(|error| error.to_string())
    }
}

/// Where a corrupted/unreadable `settings.json` is preserved before any
/// write can replace it (audit F6): `<name>.corrupt-<millis>` beside it.
fn corrupt_backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".corrupt-{}", now_ms()));
    PathBuf::from(name)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRecord {
    pub id: String,
    pub name: String,
    pub root: String,
    pub git_root: Option<String>,
    pub branch: Option<String>,
    pub isolate_by_default: bool,
    pub created_at: u64,
    pub last_opened_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeRef {
    pub path: String,
    pub branch: String,
    pub base: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<UserAttachment>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceModes {
    pub think: String,
    pub verbose: String,
    pub permission: String,
    pub focus: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub id: String,
    pub title: String,
    pub project_id: String,
    pub project_root: String,
    pub workdir: String,
    pub worktree: Option<WorktreeRef>,
    pub backend: BackendConfig,
    pub model_id: Option<String>,
    pub modes: WorkspaceModes,
    pub created_at: u64,
    pub updated_at: u64,
    pub preview: String,
    pub turns: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<Vec<QueuedMessage>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConversationFile {
    pub version: u32,
    pub id: String,
    pub saved_at: u64,
    pub blocks: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_messages: Option<String>,
}

/// Outcome of [`WorkspaceStore::fork_conversation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationFork {
    /// Engine messages the fork shares with its parent: everything before
    /// the boundary message (`messages[0..K]` for a boundary at index K).
    pub shared_messages: usize,
}

/// Engine messages of a stored conversation as raw JSON rows (kept verbatim
/// so a fork re-serializes exactly what was stored).
fn engine_message_rows(source: &ConversationFile) -> Result<Vec<Value>, String> {
    match &source.engine_messages {
        None => Ok(Vec::new()),
        Some(text) => serde_json::from_str::<Vec<Value>>(text)
            .map_err(|_| "Stored engine history is not a message array.".to_string()),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    pub backend: BackendConfig,
    pub theme: String,
    pub font_scale: String,
    pub model_context: HashMap<String, i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_compatibility: Option<Value>,
    pub sandbox: bool,
    pub allow_cloud_providers: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experience: Option<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            backend: BackendConfig {
                kind: BackendKind::Ollama,
                base_url: None,
                api_key: None,
            },
            theme: "system".into(),
            font_scale: "default".into(),
            model_context: HashMap::new(),
            model_compatibility: None,
            sandbox: true,
            allow_cloud_providers: false,
            experience: None,
        }
    }
}

fn sanitize_backend(value: &Value) -> Option<BackendConfig> {
    let object = value.as_object()?;
    if object.contains_key("apiKey") {
        return None;
    }
    let kind: BackendKind = serde_json::from_value(object.get("kind")?.clone()).ok()?;
    let base_url = match object.get("baseURL") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > 400 {
                return None;
            }
            let normalized = vibe_harness::backend::validate_backend_url(trimmed, Some(kind)).ok()?;
            Some(normalized)
        }
        _ => return None,
    };
    Some(BackendConfig {
        kind,
        base_url,
        api_key: None,
    })
}

fn sanitize_modes(value: &Value) -> Option<WorkspaceModes> {
    let object = value.as_object()?;
    let think = object.get("think")?.as_str()?;
    let verbose = object.get("verbose")?.as_str()?;
    let permission = object.get("permission")?.as_str()?;
    let focus = object.get("focus")?.as_bool()?;
    if !["off", "low", "medium", "high", "max"].contains(&think)
        || !["quiet", "standard", "verbose"].contains(&verbose)
        || !["plan", "build", "edit", "yolo", "ask", "approve", "auto", "full"].contains(&permission)
    {
        return None;
    }
    Some(WorkspaceModes {
        think: think.to_string(),
        verbose: verbose.to_string(),
        permission: permission.to_string(),
        focus,
    })
}

fn sanitize_worktree(value: &Value) -> Option<WorktreeRef> {
    let object = value.as_object()?;
    let path = normalize_absolute(object.get("path")?.as_str()?)?;
    let branch = object.get("branch")?.as_str()?.to_string();
    // Both the vibecode3/ prefix (this harness) and the legacy vibecode2/
    // prefix (VibeCode2-created worktrees) name valid session worktrees.
    let rest = branch
        .strip_prefix("vibecode3/")
        .or_else(|| branch.strip_prefix("vibecode2/"))?;
    if rest.is_empty()
        || rest.len() > 80
        || !rest
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return None;
    }
    let base = object.get("base")?.as_str()?.trim().to_string();
    if base.is_empty() || base.len() > 200 {
        return None;
    }
    let created_at = object.get("createdAt")?.as_u64()?;
    Some(WorktreeRef {
        path,
        branch,
        base,
        created_at,
    })
}

fn sanitize_project(value: &Value) -> Option<ProjectRecord> {
    let object = value.as_object()?;
    let id = object.get("id")?.as_str()?;
    if !is_valid_id(id) {
        return None;
    }
    let name = object.get("name")?.as_str()?.trim();
    if name.is_empty() || name.len() > 200 {
        return None;
    }
    let root = normalize_absolute(object.get("root")?.as_str()?)?;
    let git_root = match object.get("gitRoot") {
        Some(Value::Null) | None => None,
        Some(Value::String(raw)) => Some(normalize_absolute(raw)?),
        _ => return None,
    };
    let branch = match object.get("branch") {
        Some(Value::Null) | None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > 200 {
                return None;
            }
            Some(trimmed.to_string())
        }
        _ => return None,
    };
    let isolate_by_default = object.get("isolateByDefault")?.as_bool()?;
    let created_at = object.get("createdAt")?.as_u64()?;
    let last_opened_at = object.get("lastOpenedAt")?.as_u64()?;
    Some(ProjectRecord {
        id: id.to_string(),
        name: name.to_string(),
        root,
        git_root,
        branch,
        isolate_by_default,
        created_at,
        last_opened_at,
    })
}

fn sanitize_session(value: &Value) -> Option<SessionRecord> {
    let object = value.as_object()?;
    let id = object.get("id")?.as_str()?;
    if !is_valid_id(id) {
        return None;
    }
    let title = object.get("title")?.as_str()?.trim();
    if title.is_empty() || title.len() > 200 {
        return None;
    }
    let project_id = object.get("projectId")?.as_str()?;
    if project_id != "unbound" && !is_valid_id(project_id) {
        return None;
    }
    let project_root = normalize_absolute(object.get("projectRoot")?.as_str()?)?;
    let workdir = normalize_absolute(object.get("workdir")?.as_str()?)?;
    let worktree = match object.get("worktree") {
        Some(Value::Null) | None => None,
        Some(value) => Some(sanitize_worktree(value)?),
    };
    let backend = sanitize_backend(object.get("backend")?)?;
    let model_id = match object.get("modelId") {
        Some(Value::Null) | None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > 300 {
                return None;
            }
            Some(trimmed.to_string())
        }
        _ => return None,
    };
    let modes = sanitize_modes(object.get("modes")?)?;
    let created_at = object.get("createdAt")?.as_u64()?;
    let updated_at = object.get("updatedAt")?.as_u64()?;
    let preview = object.get("preview")?.as_str()?;
    if preview.len() > 400 {
        return None;
    }
    let turns = object.get("turns")?.as_i64()?;
    if !(0..=1_000_000).contains(&turns) {
        return None;
    }
    let pinned = match object.get("pinned") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(value)) => Some(*value),
        _ => return None,
    };
    let queued = match object.get("queued") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            if items.len() > 50 {
                return None;
            }
            let mut out = Vec::new();
            for item in items {
                let queued_item: QueuedMessage = serde_json::from_value(item.clone()).ok()?;
                if queued_item.id.trim().is_empty()
                    || queued_item.text.trim().is_empty()
                    || queued_item.text.len() > 64_000
                {
                    return None;
                }
                out.push(queued_item);
            }
            Some(out)
        }
        _ => return None,
    };
    Some(SessionRecord {
        id: id.to_string(),
        title: title.to_string(),
        project_id: project_id.to_string(),
        project_root,
        workdir,
        worktree,
        backend,
        model_id,
        modes,
        created_at,
        updated_at,
        preview: preview.to_string(),
        turns,
        pinned,
        queued,
    })
}

fn sanitize_settings(value: &Value) -> Option<AppSettings> {
    let object = value.as_object()?;
    let backend = sanitize_backend(object.get("backend")?)?;
    let theme = object.get("theme")?.as_str()?;
    if !["system", "light", "dark"].contains(&theme) {
        return None;
    }
    let font_scale = match object.get("fontScale") {
        None | Some(Value::Null) => "default".to_string(),
        Some(Value::String(raw)) if ["small", "default", "large"].contains(&raw.as_str()) => raw.clone(),
        _ => return None,
    };
    let mut model_context = HashMap::new();
    match object.get("modelContext") {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            if map.len() > 200 {
                return None;
            }
            for (key, value) in map {
                let Some(number) = value.as_i64() else { return None };
                if key.is_empty() || key.len() > 300 || !(1024..=100_000_000).contains(&number) {
                    return None;
                }
                model_context.insert(key.clone(), number);
            }
        }
        _ => return None,
    }
    let model_compatibility = match object.get("modelCompatibility") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) if map.len() <= 200 => Some(Value::Object(map.clone())),
        _ => return None,
    };
    let sandbox = match object.get("sandbox") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(value)) => *value,
        _ => return None,
    };
    let allow_cloud_providers = match object.get("allowCloudProviders") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        _ => return None,
    };
    let experience = match object.get("experience") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) if raw == "developer" => Some("developer".to_string()),
        Some(Value::String(raw)) if raw == "assistant" => None,
        _ => return None,
    };
    Some(AppSettings {
        backend,
        theme: theme.to_string(),
        font_scale,
        model_context,
        model_compatibility,
        sandbox,
        allow_cloud_providers,
        experience,
    })
}

fn sanitize_conversation(value: &Value, id: &str) -> Option<ConversationFile> {
    let object = value.as_object()?;
    if object.get("id")?.as_str()? != id {
        return None;
    }
    let version = object.get("version")?.as_u64()?;
    if version != 1 {
        return None;
    }
    let saved_at = object.get("savedAt")?.as_u64()?;
    let blocks = object.get("blocks")?.as_array()?;
    if blocks.len() > 20_000
        || blocks
            .iter()
            .any(|block| !block.is_object() || block.get("kind").and_then(Value::as_str).is_none())
    {
        return None;
    }
    let engine_messages = match object.get("engineMessages") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.len() <= 25_000_000 => Some(text.clone()),
        _ => return None,
    };
    Some(ConversationFile {
        version: 1,
        id: id.to_string(),
        saved_at,
        blocks: blocks.clone(),
        engine_messages,
    })
}

#[derive(Debug)]
pub struct WorkspaceStore {
    dir: PathBuf,
    /// Serializes read-modify-write cycles (sessions, projects, automations).
    /// The audit found concurrent IPC (two chats flushing, scheduler vs
    /// renderer) silently lost updates with last-writer-wins.
    /// Arc Mutex: cheap to share across Tauri state, not Clone-able.
    lock: std::sync::Arc<std::sync::Mutex<()>>,
}

impl Clone for WorkspaceStore {
    fn clone(&self) -> Self {
        Self {
            dir: self.dir.clone(),
            lock: std::sync::Arc::clone(&self.lock),
        }
    }
}

impl WorkspaceStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let store = Self {
            dir: dir.into(),
            lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        };
        let _ = fs::create_dir_all(&store.dir);
        let _ = fs::create_dir_all(store.dir.join("conversations"));
        let _ = fs::create_dir_all(store.dir.join("scratch"));
        store
    }

    pub fn store_path(&self) -> &Path {
        &self.dir
    }

    /// Acquire the store's serialization lock for a read-modify-write cycle.
    /// Hold the guard for the whole read→modify→write sequence; concurrent
    /// IPC (session flushes, scheduler, automation completions) then queue
    /// instead of silently losing updates.
    pub fn mutation_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        match self.lock.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        }
    }

    pub fn worktrees_root(&self) -> PathBuf {
        self.dir.join("worktrees")
    }

    pub fn projects_file(&self) -> PathBuf {
        self.dir.join("projects.json")
    }
    pub fn sessions_file(&self) -> PathBuf {
        self.dir.join("sessions.json")
    }
    pub fn modes_file(&self) -> PathBuf {
        self.dir.join("modes.json")
    }
    pub fn settings_file(&self) -> PathBuf {
        self.dir.join("settings.json")
    }
    pub fn permissions_file(&self) -> PathBuf {
        self.dir.join("permissions.json")
    }
    pub fn blocked_file(&self) -> PathBuf {
        self.dir.join("blocked.json")
    }
    pub fn engine_file(&self) -> PathBuf {
        self.dir.join("engine.json")
    }
    pub fn automations_file(&self) -> PathBuf {
        self.dir.join("automations.json")
    }
    pub fn api_keys_file(&self) -> PathBuf {
        self.dir.join("api-keys.json")
    }

    pub fn read_projects(&self) -> Vec<ProjectRecord> {
        let Some(file) = read_json(&self.projects_file()) else {
            return Vec::new();
        };
        let Some(items) = file.get("projects").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for item in items {
            if let Some(record) = sanitize_project(item) {
                if seen.insert(record.id.clone()) {
                    out.push(record);
                }
            }
        }
        out
    }

    pub fn write_projects(&self, projects: &[ProjectRecord]) -> Result<(), String> {
        write_json(
            &self.projects_file(),
            &json!({"version": STORE_VERSION, "projects": projects}),
        )
    }

    pub fn read_sessions(&self) -> Vec<SessionRecord> {
        let Some(file) = read_json(&self.sessions_file()) else {
            return Vec::new();
        };
        let Some(items) = file.get("sessions").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for item in items {
            if let Some(record) = sanitize_session(item) {
                if seen.insert(record.id.clone()) {
                    out.push(record);
                }
            }
        }
        out
    }

    pub fn write_sessions(&self, sessions: &[SessionRecord]) -> Result<(), String> {
        write_json(
            &self.sessions_file(),
            &json!({"version": STORE_VERSION, "sessions": sessions}),
        )
    }

    pub fn read_modes(&self) -> BTreeMap<String, String> {
        let Some(file) = read_json(&self.modes_file()) else {
            return BTreeMap::new();
        };
        let Some(map) = file.get("modes").and_then(Value::as_object) else {
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        for (root, value) in map {
            let Some(root) = normalize_absolute(root) else { continue };
            let Some(raw) = value.as_str().filter(|raw| raw.len() <= 2000) else { continue };
            out.insert(root, raw.to_string());
        }
        out
    }

    pub fn write_modes(&self, modes: &BTreeMap<String, String>) -> Result<(), String> {
        write_json(&self.modes_file(), &json!({"version": STORE_VERSION, "modes": modes}))
    }

    /// Settings read with an honest corruption channel (audit F6): a
    /// `settings.json` that exists but fails to parse, sanitize, or even
    /// be read is moved aside to `settings.json.corrupt-<ts>` — so no later
    /// write can destroy the original — and reported as an explicit error
    /// instead of silently degrading to defaults. Defaults are still served
    /// (the app stays usable); the error says what happened to the file.
    pub fn read_settings_state(&self) -> (AppSettings, Option<String>) {
        let path = self.settings_file();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (AppSettings::default(), None);
            }
            Err(error) => {
                // An unreadable settings file is one write away from being
                // silently replaced (the atomic write renames over the
                // target without ever reading it) — preserve it first, the
                // same as a parse/sanitize failure (audit F6).
                let backup = corrupt_backup_path(&path);
                let preserved = fs::rename(&path, &backup).is_ok();
                let detail = if preserved {
                    format!(
                        " — the original was preserved as {}",
                        backup
                            .file_name()
                            .map(|name| name.to_string_lossy().to_string())
                            .unwrap_or_default()
                    )
                } else {
                    " — the original is still in place but could not be moved aside".to_string()
                };
                return (
                    AppSettings::default(),
                    Some(format!("Could not read settings.json: {error}.{detail}.")),
                );
            }
        };
        let parsed = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|file| file.get("settings").cloned())
            .and_then(|settings| sanitize_settings(&settings));
        match parsed {
            Some(settings) => (settings, None),
            None => {
                // Preserve the original before any write replaces it.
                let backup = corrupt_backup_path(&path);
                let preserved = fs::rename(&path, &backup).is_ok();
                let error = if preserved {
                    format!(
                        "settings.json is corrupted — the original was preserved as {} and defaults are in use.",
                        backup
                            .file_name()
                            .map(|name| name.to_string_lossy().to_string())
                            .unwrap_or_default()
                    )
                } else {
                    "settings.json is corrupted and could not be moved aside — defaults are in use; the original is still in place.".to_string()
                };
                (AppSettings::default(), Some(error))
            }
        }
    }

    pub fn read_settings(&self) -> AppSettings {
        self.read_settings_state().0
    }

    pub fn write_settings(&self, settings: &AppSettings) -> Result<(), String> {
        let value = serde_json::to_value(settings).map_err(|error| error.to_string())?;
        write_json(&self.settings_file(), &json!({"version": STORE_VERSION, "settings": value}))
    }

    pub fn read_conversation(&self, id: &str) -> Option<ConversationFile> {
        let safe = is_valid_id(id).then_some(id)?;
        let value = read_json(&self.dir.join("conversations").join(format!("{safe}.json")))?;
        sanitize_conversation(&value, safe)
    }

    pub fn write_conversation(&self, conversation: &ConversationFile) -> Result<(), String> {
        if !is_valid_id(&conversation.id) {
            return Err("invalid conversation id".into());
        }
        let path = self
            .dir
            .join("conversations")
            .join(format!("{}.json", conversation.id));
        let value = serde_json::to_value(conversation).map_err(|error| error.to_string())?;
        write_json(&path, &value)
    }

    pub fn delete_conversation(&self, id: &str) -> bool {
        if !is_valid_id(id) {
            return false;
        }
        let _ = fs::remove_file(self.dir.join("conversations").join(format!("{id}.json")));
        // Recovery journals live beside the store under recovery-<sha256(sessionId)>.
        use sha2::{Digest as _, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(id.as_bytes());
        let key = hex::encode(hasher.finalize());
        let _ = fs::remove_dir_all(self.dir.join(format!("recovery-{key}")));
        true
    }

    pub fn copy_conversation(&self, from_id: &str, to_id: &str) -> bool {
        if from_id == to_id {
            return false;
        }
        let Some(source) = self.read_conversation(from_id) else {
            return false;
        };
        let copy = ConversationFile {
            id: to_id.to_string(),
            saved_at: now_ms(),
            ..source
        };
        self.write_conversation(&copy).is_ok()
    }

    /// Resolve a fork boundary: the number of engine messages a fork of
    /// `from_id` at `boundary_message_id` would share — every message
    /// before the boundary, which is excluded itself. Errors when the
    /// conversation or the boundary message does not exist, so callers can
    /// validate before creating anything (the ACP bridge checks this
    /// before asking the renderer to create the child chat).
    pub fn resolve_fork_boundary(
        &self,
        from_id: &str,
        boundary_message_id: &str,
    ) -> Result<usize, String> {
        if !is_valid_id(from_id) {
            return Err(format!("No such conversation: {from_id}"));
        }
        let Some(source) = self.read_conversation(from_id) else {
            return Err(format!("No such conversation: {from_id}"));
        };
        let messages = engine_message_rows(&source)?;
        messages
            .iter()
            .position(|message| {
                message
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| id == boundary_message_id)
                    .unwrap_or(false)
            })
            .ok_or_else(|| "That message is not in the conversation.".to_string())
    }

    /// Fork a conversation at a message boundary (AgentCore ConversationStore
    /// fork semantics): the new conversation `to_id` shares every engine
    /// message BEFORE `boundary_message_id` — the boundary message itself is
    /// excluded — and then continues independently. The source conversation
    /// is never mutated. Transcript blocks are carried over up to the user
    /// turn that corresponds to the shared prefix.
    pub fn fork_conversation(
        &self,
        from_id: &str,
        to_id: &str,
        boundary_message_id: &str,
    ) -> Result<ConversationFork, String> {
        if from_id == to_id {
            return Err("Cannot fork a conversation onto itself.".into());
        }
        if !is_valid_id(to_id) {
            return Err("Invalid conversation id.".into());
        }
        if !is_valid_id(from_id) {
            return Err(format!("No such conversation: {from_id}"));
        }
        // One read under the store's mutation lock (audit F8): the boundary
        // and the slice below come from the same snapshot, so a concurrent
        // session flush can neither shrink the history under the boundary
        // (the old two-read TOCTOU panicked on `messages[..K]`) nor grow it
        // between the reads (silently forking the wrong prefix).
        let _guard = self.mutation_lock();
        let source = self
            .read_conversation(from_id)
            .ok_or_else(|| format!("No such conversation: {from_id}"))?;
        let messages = engine_message_rows(&source)?;
        let shared_count = messages
            .iter()
            .position(|message| {
                message
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| id == boundary_message_id)
                    .unwrap_or(false)
            })
            .ok_or_else(|| "That message is not in the conversation.".to_string())?;
        // `position` found the boundary inside this same `messages`, so the
        // prefix slice below is in bounds by construction — no clamping, no
        // panic path.
        let shared: Vec<Value> = messages[..shared_count].to_vec();
        // Blocks are the UI projection of the engine transcript: keep every
        // block up to (not including) the user block that follows the last
        // shared user message, mirroring the renderer's fork-at-turn slice.
        let shared_users = shared
            .iter()
            .filter(|message| message.get("role") == Some(&json!("user")))
            .count();
        let mut blocks = Vec::new();
        let mut users_seen = 0usize;
        for block in &source.blocks {
            if block.get("kind") == Some(&json!("user")) {
                if users_seen >= shared_users {
                    break;
                }
                users_seen += 1;
            }
            blocks.push(block.clone());
        }
        let engine_messages = serde_json::to_string(&shared).map_err(|error| error.to_string())?;
        self.write_conversation(&ConversationFile {
            version: 1,
            id: to_id.to_string(),
            saved_at: now_ms(),
            blocks,
            engine_messages: Some(engine_messages),
        })?;
        Ok(ConversationFork {
            shared_messages: shared_count,
        })
    }

    pub fn read_permission_rules(&self) -> BTreeMap<String, Vec<PermissionRule>> {
        let mut out = BTreeMap::new();
        let Some(file) = read_json(&self.permissions_file()) else {
            return out;
        };
        let Some(projects) = file.get("projects").and_then(Value::as_object) else {
            return out;
        };
        for (root, value) in projects {
            let Some(root) = normalize_absolute(root) else { continue };
            let Ok(rules) = serde_json::from_value::<Vec<PermissionRule>>(value.clone()) else {
                continue;
            };
            out.insert(root, rules);
        }
        out
    }

    pub fn write_permission_rules(
        &self,
        projects: &BTreeMap<String, Vec<PermissionRule>>,
    ) -> Result<(), String> {
        write_json(
            &self.permissions_file(),
            &json!({"version": STORE_VERSION, "projects": projects}),
        )
    }

    pub fn set_permission_rules(&self, root: &str, rules: &[PermissionRule]) -> bool {
        let Some(root) = normalize_absolute(root) else {
            return false;
        };
        let mut map = self.read_permission_rules();
        if rules.is_empty() {
            map.remove(&root);
        } else {
            map.insert(root, rules.to_vec());
        }
        self.write_permission_rules(&map).is_ok()
    }

    pub fn read_engine_settings(&self) -> BTreeMap<String, Value> {
        let mut out = BTreeMap::new();
        let Some(file) = read_json(&self.engine_file()) else {
            return out;
        };
        let Some(projects) = file.get("projects").and_then(Value::as_object) else {
            return out;
        };
        for (root, value) in projects {
            let Some(root) = normalize_absolute(root) else { continue };
            if value.is_object() {
                out.insert(root, value.clone());
            }
        }
        out
    }

    pub fn write_engine_settings(&self, projects: &BTreeMap<String, Value>) -> Result<(), String> {
        write_json(
            &self.engine_file(),
            &json!({"version": STORE_VERSION, "projects": projects}),
        )
    }

    pub fn set_engine_settings(&self, root: &str, settings: &Value) -> bool {
        let Some(root) = normalize_absolute(root) else {
            return false;
        };
        let mut map = self.read_engine_settings();
        map.insert(root, settings.clone());
        self.write_engine_settings(&map).is_ok()
    }

    pub fn read_blocked(&self) -> Vec<Value> {
        read_json(&self.blocked_file())
            .and_then(|file| file.get("entries").and_then(Value::as_array).cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(Value::is_object)
            .take(200)
            .collect()
    }

    pub fn write_blocked(&self, entries: &[Value]) -> Result<(), String> {
        write_json(
            &self.blocked_file(),
            &json!({"version": STORE_VERSION, "entries": entries}),
        )
    }

    pub fn record_blocked(&self, entry: &Value) -> bool {
        if !entry.is_object() {
            return false;
        }
        let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
        if id.trim().is_empty() {
            return false;
        }
        let mut next: Vec<Value> = self
            .read_blocked()
            .into_iter()
            .filter(|existing| existing.get("id").and_then(Value::as_str) != Some(id))
            .collect();
        next.insert(0, entry.clone());
        next.truncate(200);
        self.write_blocked(&next).is_ok()
    }

    pub fn clear_blocked(&self) -> bool {
        self.write_blocked(&[]).is_ok()
    }

    pub fn browse_log_path(&self, root: &str) -> PathBuf {
        self.dir.join("browse").join(format!("{}.json", browse_key(root)))
    }

    pub fn read_browse(&self, root: &str) -> Vec<Value> {
        read_json(&self.browse_log_path(root))
            .and_then(|file| file.get("entries").and_then(Value::as_array).cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(Value::is_object)
            .take(500)
            .collect()
    }

    pub fn write_browse(&self, root: &str, entries: &[Value]) -> Result<(), String> {
        write_json(
            &self.browse_log_path(root),
            &json!({"version": STORE_VERSION, "entries": entries}),
        )
    }

    pub fn record_browse(&self, entry: &Value) -> bool {
        let Some(root) = entry.get("projectRoot").and_then(Value::as_str) else {
            return false;
        };
        let Some(root) = normalize_absolute(root) else {
            return false;
        };
        let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
        if id.trim().is_empty() {
            return false;
        }
        let mut next: Vec<Value> = self
            .read_browse(&root)
            .into_iter()
            .filter(|existing| existing.get("id").and_then(Value::as_str) != Some(id))
            .collect();
        next.insert(0, entry.clone());
        next.truncate(500);
        self.write_browse(&root, &next).is_ok()
    }

    pub fn clear_browse(&self, root: &str) -> bool {
        let Some(root) = normalize_absolute(root) else {
            return false;
        };
        self.write_browse(&root, &[]).is_ok()
    }

    pub fn remove_project_data(&self, root: &str) {
        let mut rules = self.read_permission_rules();
        if rules.remove(root).is_some() {
            let _ = self.write_permission_rules(&rules);
        }
        let mut engine = self.read_engine_settings();
        if engine.remove(root).is_some() {
            let _ = self.write_engine_settings(&engine);
        }
        let mut modes = self.read_modes();
        if modes.remove(root).is_some() {
            let _ = self.write_modes(&modes);
        }
        let _ = fs::remove_file(self.browse_log_path(root));
    }

    pub fn read_automations(&self) -> Vec<Value> {
        read_json(&self.automations_file())
            .and_then(|file| file.get("automations").and_then(Value::as_array).cloned())
            .unwrap_or_default()
    }

    pub fn write_automations(&self, automations: &[Value]) -> Result<(), String> {
        write_json(
            &self.automations_file(),
            &json!({"version": STORE_VERSION, "automations": automations}),
        )
    }

    pub fn read_api_keys(&self) -> HashMap<BackendKind, String> {
        let mut out = HashMap::new();
        let Some(Value::Object(map)) = read_json(&self.api_keys_file()) else {
            return out;
        };
        for (key, value) in map {
            let Ok(kind) = serde_json::from_value::<BackendKind>(Value::String(key)) else {
                continue;
            };
            let Some(raw) = value.as_str() else { continue };
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > API_KEY_MAX {
                continue;
            }
            out.insert(kind, trimmed.to_string());
        }
        out
    }

    pub fn api_key_kinds(&self) -> Vec<BackendKind> {
        self.read_api_keys().into_keys().collect()
    }

    pub fn api_key(&self, kind: BackendKind) -> Option<String> {
        self.read_api_keys().get(&kind).cloned()
    }

    pub fn set_api_key(&self, kind: BackendKind, key: Option<&str>) -> bool {
        let mut keys = self.read_api_keys();
        match key {
            None => {
                keys.remove(&kind);
            }
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.len() > API_KEY_MAX {
                    return false;
                }
                keys.insert(kind, trimmed.to_string());
            }
        }
        let map: BTreeMap<String, String> = keys
            .into_iter()
            .filter_map(|(kind, value)| serde_json::to_value(kind).ok()?.as_str().map(|key| (key.to_string(), value)))
            .collect();
        let value = serde_json::to_value(map).unwrap_or_else(|_| json!({}));
        // Private-write discipline (audit F7): 0600 from birth, chmod checked —
        // see `write_json_private`. A write or chmod failure is `false`.
        write_json_private(&self.api_keys_file(), &value).is_ok()
    }

    pub fn load(&self) -> Value {
        let projects = self.read_projects();
        let mut browse = serde_json::Map::new();
        let mut browse_log_path = serde_json::Map::new();
        for project in &projects {
            browse.insert(
                project.root.clone(),
                serde_json::to_value(self.read_browse(&project.root)).unwrap_or_else(|_| json!([])),
            );
            browse_log_path.insert(
                project.root.clone(),
                Value::String(self.browse_log_path(&project.root).to_string_lossy().to_string()),
            );
        }
        let permission_rules = self.read_permission_rules();
        let permission_value: Value = permission_rules
            .iter()
            .map(|(root, rules)| (root.clone(), serde_json::to_value(rules).unwrap_or_else(|_| json!([]))))
            .collect::<serde_json::Map<String, Value>>()
            .into();
        let engine_settings = self.read_engine_settings();
        let engine_value: Value = engine_settings
            .into_iter()
            .collect::<serde_json::Map<String, Value>>()
            .into();
        // Corrupted settings are an explicit error in the payload — defaults
        // plus a message the UI can surface — never a silent reset (audit F6).
        let (settings, settings_error) = self.read_settings_state();
        let mut payload = json!({
            "ok": true,
            "storePath": self.dir.to_string_lossy(),
            "projects": projects,
            "sessions": self.read_sessions(),
            "modes": self.read_modes(),
            "settings": settings,
            "permissionRules": permission_value,
            "blocked": self.read_blocked(),
            "engineSettings": engine_value,
            "browse": Value::Object(browse),
            "browseLogPath": Value::Object(browse_log_path),
        });
        if let Some(error) = settings_error {
            payload["settingsError"] = json!(error);
        }
        payload
    }
}

pub fn parse_project_record(value: &Value) -> Option<ProjectRecord> {
    sanitize_project(value)
}

pub fn parse_session_record(value: &Value) -> Option<SessionRecord> {
    sanitize_session(value)
}

pub fn parse_settings(value: &Value) -> Option<AppSettings> {
    sanitize_settings(value)
}

pub fn parse_conversation(value: &Value, id: &str) -> Option<ConversationFile> {
    sanitize_conversation(value, id)
}

/// Minimal export filename helper matching the TS slug rule.
pub fn export_file_name(title: &str) -> String {
    let slug: String = title
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let clip: String = slug.chars().take(60).collect();
    format!("{}.md", if clip.is_empty() { "session".to_string() } else { clip })
}

pub fn default_attachment_placeholder(_attachments: &[UserAttachment]) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_round_trips_projects_sessions_and_conversations() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path().join("store"));
        let root = temp.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let root_str = root.to_string_lossy().to_string();
        let project = ProjectRecord {
            id: project_id_for(&root_str),
            name: "project".into(),
            root: root_str.clone(),
            git_root: None,
            branch: None,
            isolate_by_default: false,
            created_at: 1,
            last_opened_at: 2,
        };
        store.write_projects(&[project.clone()]).unwrap();
        assert_eq!(store.read_projects(), vec![project]);

        let session = SessionRecord {
            id: "s-1".into(),
            title: "Chat".into(),
            project_id: "unbound".into(),
            project_root: root_str.clone(),
            workdir: root_str.clone(),
            worktree: None,
            backend: BackendConfig { kind: BackendKind::Ollama, base_url: None, api_key: None },
            model_id: Some("m".into()),
            modes: WorkspaceModes { think: "medium".into(), verbose: "standard".into(), permission: "approve".into(), focus: false },
            created_at: 1,
            updated_at: 2,
            preview: "hello".into(),
            turns: 1,
            pinned: None,
            queued: None,
        };
        store.write_sessions(&[session.clone()]).unwrap();
        assert_eq!(store.read_sessions(), vec![session]);

        let conversation = ConversationFile {
            version: 1,
            id: "s-1".into(),
            saved_at: 2,
            blocks: vec![json!({"kind": "user", "content": "hi"})],
            engine_messages: Some("[]".into()),
        };
        store.write_conversation(&conversation).unwrap();
        assert_eq!(store.read_conversation("s-1"), Some(conversation));
    }

    #[test]
    fn fork_shares_the_prefix_and_both_conversations_continue_independently() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        // Six engine messages u1,a1,u2,a2,u3,a3 with stable ids, plus the
        // matching transcript blocks.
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
        let source = ConversationFile {
            version: 1,
            id: "conv-a".into(),
            saved_at: 111,
            blocks,
            engine_messages: Some(serde_json::to_string(&messages).unwrap()),
        };
        store.write_conversation(&source).unwrap();

        // Fork at message 3: the child shares messages[0..3] — everything
        // strictly before the boundary.
        let fork = store
            .fork_conversation("conv-a", "conv-b", "m-3")
            .expect("fork succeeds");
        assert_eq!(fork.shared_messages, 3);

        let parent = store.read_conversation("conv-a").expect("parent survives");
        let child = store.read_conversation("conv-b").expect("child exists");
        // The parent is completely untouched.
        assert_eq!(parent.saved_at, 111);
        assert_eq!(parent.blocks.len(), 6);
        let parent_rows: Vec<Value> =
            serde_json::from_str(parent.engine_messages.as_deref().unwrap()).unwrap();
        assert_eq!(parent_rows.len(), 6);
        // The child holds exactly the shared prefix.
        let child_rows: Vec<Value> =
            serde_json::from_str(child.engine_messages.as_deref().unwrap()).unwrap();
        assert_eq!(child_rows.len(), 3);
        assert_eq!(child_rows[0]["id"], json!("m-0"));
        assert_eq!(child_rows[2]["id"], json!("m-2"));
        // Blocks carried over up to the second user turn (m-0, m-2 are the
        // shared user messages; the third user block onward is dropped).
        assert_eq!(child.blocks.len(), 4);
        assert_eq!(child.blocks[0]["kind"], json!("user"));
        assert_eq!(child.blocks[3]["kind"], json!("assistant"));

        // Both continue independently: extending one never leaks into the other.
        let mut parent_next = parent.clone();
        let mut parent_rows: Vec<Value> =
            serde_json::from_str(parent_next.engine_messages.as_deref().unwrap()).unwrap();
        parent_rows.push(json!({"id": "m-6", "role": "assistant", "content": "parent only"}));
        parent_next.engine_messages = Some(serde_json::to_string(&parent_rows).unwrap());
        store.write_conversation(&parent_next).unwrap();

        let mut child_next = child.clone();
        let mut child_rows: Vec<Value> =
            serde_json::from_str(child_next.engine_messages.as_deref().unwrap()).unwrap();
        child_rows.push(json!({"id": "m-c6", "role": "assistant", "content": "child only"}));
        child_next.engine_messages = Some(serde_json::to_string(&child_rows).unwrap());
        store.write_conversation(&child_next).unwrap();

        let parent_after: Vec<Value> = serde_json::from_str(
            store
                .read_conversation("conv-a")
                .unwrap()
                .engine_messages
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        let child_after: Vec<Value> = serde_json::from_str(
            store
                .read_conversation("conv-b")
                .unwrap()
                .engine_messages
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(parent_after.len(), 7);
        assert_eq!(child_after.len(), 4);
        assert_eq!(
            parent_after.last().unwrap()["content"],
            json!("parent only")
        );
        assert_eq!(child_after.last().unwrap()["content"], json!("child only"));
        assert!(parent_after.iter().all(|row| row["id"] != json!("m-c6")));
        assert!(child_after.iter().all(|row| row["id"] != json!("m-6")));
    }

    #[test]
    fn fork_rejects_unknown_boundaries_and_self_forks() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        let messages = vec![
            json!({"id": "m-0", "role": "user", "content": "first"}),
            json!({"id": "m-1", "role": "assistant", "content": "second"}),
        ];
        let source = ConversationFile {
            version: 1,
            id: "conv-a".into(),
            saved_at: 5,
            blocks: vec![json!({"kind": "user", "turnId": "t0"})],
            engine_messages: Some(serde_json::to_string(&messages).unwrap()),
        };
        store.write_conversation(&source).unwrap();

        // Unknown boundary message.
        assert_eq!(
            store
                .fork_conversation("conv-a", "conv-b", "m-999")
                .unwrap_err(),
            "That message is not in the conversation."
        );
        // The boundary can be resolved without forking (bridge pre-check).
        assert_eq!(
            store.resolve_fork_boundary("conv-a", "m-999").unwrap_err(),
            "That message is not in the conversation."
        );
        assert_eq!(store.resolve_fork_boundary("conv-a", "m-1").unwrap(), 1);
        // Missing source conversation.
        assert_eq!(
            store
                .fork_conversation("conv-x", "conv-b", "m-0")
                .unwrap_err(),
            "No such conversation: conv-x"
        );
        // Forking onto itself.
        assert_eq!(
            store.fork_conversation("conv-a", "conv-a", "m-1").unwrap_err(),
            "Cannot fork a conversation onto itself."
        );
        // A failed fork never created the child.
        assert!(store.read_conversation("conv-b").is_none());

        // Forking at the first message shares nothing: an empty continuation.
        let fork = store.fork_conversation("conv-a", "conv-c", "m-0").unwrap();
        assert_eq!(fork.shared_messages, 0);
        let child = store.read_conversation("conv-c").unwrap();
        let rows: Vec<Value> =
            serde_json::from_str(child.engine_messages.as_deref().unwrap()).unwrap();
        assert!(rows.is_empty());
        assert!(child.blocks.is_empty());
    }

    #[test]
    fn settings_default_and_cloud_keys_never_enter_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        assert_eq!(store.read_settings(), AppSettings::default());
        let raw = json!({"version": 1, "settings": {"backend": {"kind": "ollama", "apiKey": "secret"}, "theme": "dark"}});
        write_json(&store.settings_file(), &raw).unwrap();
        assert_eq!(store.read_settings(), AppSettings::default());
        assert!(store.set_api_key(BackendKind::Openai, Some("sk-test")));
        assert_eq!(store.api_key(BackendKind::Openai).as_deref(), Some("sk-test"));
        let loaded = store.load();
        assert!(loaded.get("apiKeys").is_none());
    }

    /// Audit F6: a corrupted settings file used to silently reset to
    /// defaults, and the next write destroyed the original forever.
    #[test]
    fn corrupt_settings_are_moved_aside_and_survive_the_next_write() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        // One hand-edited invalid field (theme) is enough to fail sanitizing.
        let raw = json!({"version": 1, "settings": {"backend": {"kind": "ollama"}, "theme": "purple"}});
        write_json(&store.settings_file(), &raw).unwrap();

        assert_eq!(store.read_settings(), AppSettings::default());
        // The original must have been preserved — moved aside with a
        // `.corrupt` suffix before any write can replace it.
        let mut backups: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry.file_name().to_string_lossy().starts_with("settings.json.corrupt-")
            })
            .collect();
        assert_eq!(backups.len(), 1, "exactly one .corrupt-<ts> backup");
        let backup = backups.remove(0).path();
        assert!(
            fs::read_to_string(&backup).unwrap().contains("purple"),
            "the backup holds the original bytes"
        );
        // And the next write buries nothing:
        store.write_settings(&AppSettings::default()).unwrap();
        assert!(
            fs::read_to_string(&backup).unwrap().contains("purple"),
            "the preserved original must survive the next settings write"
        );
    }

    /// Audit F6: corrupted settings carry an explicit error — through
    /// `read_settings_state` and the `workspace:load` payload — instead of
    /// silently resetting. The signal is one-shot: the read that detects the
    /// corruption also moves the file aside.
    #[test]
    fn corrupt_settings_carry_an_explicit_error_in_load() {
        let temp = tempfile::tempdir().unwrap();
        let raw = json!({"version": 1, "settings": {"backend": {"kind": "ollama"}, "theme": "purple"}});

        let store = WorkspaceStore::new(temp.path().join("a"));
        write_json(&store.settings_file(), &raw).unwrap();
        let (settings, error) = store.read_settings_state();
        assert_eq!(settings, AppSettings::default());
        let error = error.expect("corrupt settings must be an explicit error, not a silent reset");
        assert!(error.to_lowercase().contains("corrupt"), "{error}");
        assert!(!store.settings_file().exists(), "the corrupt file was moved aside");

        // `workspace:load` — the renderer's actual settings read — surfaces
        // the same error in its payload.
        let store = WorkspaceStore::new(temp.path().join("b"));
        write_json(&store.settings_file(), &raw).unwrap();
        let payload = store.load();
        assert_eq!(payload["settings"], serde_json::to_value(AppSettings::default()).unwrap());
        assert!(
            payload["settingsError"].as_str().expect("load surfaces the corruption").contains("corrupt"),
            "payload: {payload}"
        );
        assert!(!store.settings_file().exists(), "load moved the corrupt file aside");
    }

    #[test]
    fn missing_settings_stay_a_silent_default() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        let (settings, error) = store.read_settings_state();
        assert_eq!(settings, AppSettings::default());
        assert!(error.is_none(), "no file is not corruption");
        assert!(store.load().get("settingsError").is_none());
    }

    /// Audit F6 covers more than parse failures: an unreadable settings file
    /// is one atomic write away from being silently replaced, so it is
    /// preserved the same way before defaults are served.
    #[test]
    fn unreadable_settings_are_preserved_like_corrupt_ones() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        let path = store.settings_file();
        fs::write(&path, "{\"version\":1,\"settings\":{}}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        }
        #[cfg(unix)]
        let (settings, error) = store.read_settings_state();
        #[cfg(not(unix))]
        let (settings, error) = {
            // Non-unix cannot make a file unreadable via mode bits; the
            // corruption path above covers the semantics.
            let _ = &path;
            (AppSettings::default(), None)
        };
        #[cfg(unix)]
        {
            assert_eq!(settings, AppSettings::default());
            let error = error.expect("an unreadable file must be an explicit error");
            assert!(error.contains("Could not read"), "{error}");
            assert!(
                error.contains("preserved") || !path.exists(),
                "the original must be preserved or moved aside: {error}"
            );
            // One backup exists. (It keeps the original's 000 mode — the
            // bytes are the owner's to recover from after chmodding it.)
            let backups: Vec<_> = fs::read_dir(temp.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("settings.json.corrupt-")
                })
                .collect();
            assert_eq!(backups.len(), 1, "exactly one backup");
            // The next write cannot destroy what it cannot see:
            store.write_settings(&AppSettings::default()).unwrap();
            let still_there: Vec<_> = fs::read_dir(temp.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("settings.json.corrupt-")
                })
                .collect();
            assert_eq!(
                still_there.len(),
                backups.len(),
                "the preserved original survives the next settings write"
            );
            // Restore permissions so the tempdir can be cleaned up.
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
        }
        #[cfg(not(unix))]
        {
            let _ = (settings, error);
        }
    }

    /// The README's `mode 0600` claim, now enforced by the write discipline
    /// itself (no post-hoc chmod).
    #[test]
    fn api_keys_file_is_0600_after_a_successful_write() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        assert!(store.set_api_key(BackendKind::Openai, Some("sk-live")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.api_keys_file()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// Audit F7: the temp file that precedes the atomic rename is the one
    /// instant the API keys live outside the final file — it must be born
    /// 0600, never chmodded after the fact.
    #[test]
    fn a_failed_api_key_write_never_leaves_a_world_readable_temp() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        // A non-empty directory at the target makes the atomic rename fail,
        // so the write stops at (or leaves behind) its temp file.
        let target = store.api_keys_file();
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep"), "x").unwrap();
        assert!(!store.set_api_key(BackendKind::Openai, Some("sk-live")));
        let tmp = target.with_extension(format!("json.{}.tmp", std::process::id()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&tmp)
                .map(|meta| meta.permissions().mode() & 0o777)
                .unwrap_or(0o600);
            assert_eq!(mode, 0o600, "the temp holding API keys must never be world-readable");
        }
    }

    /// Audit F8: the fork's read→slice→write must serialize behind the
    /// store's mutation lock — the old two-read TOCTOU re-read the source
    /// and could panic on `messages[..K]` while a concurrent session flush
    /// rewrote the conversation.
    #[test]
    fn fork_conversation_serializes_behind_the_store_mutation_lock() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        let messages = vec![
            json!({"id": "m-0", "role": "user", "content": "first"}),
            json!({"id": "m-1", "role": "assistant", "content": "second"}),
        ];
        let source = ConversationFile {
            version: 1,
            id: "conv-a".into(),
            saved_at: 5,
            blocks: vec![json!({"kind": "user", "turnId": "t0"})],
            engine_messages: Some(serde_json::to_string(&messages).unwrap()),
        };
        store.write_conversation(&source).unwrap();

        // Hold the store's mutation lock the way a concurrent session flush
        // does; the fork must block for its whole read→slice→write cycle.
        let guard = store.mutation_lock();
        let fork_store = store.clone();
        let (done, got) = std::sync::mpsc::channel();
        let forked = std::thread::spawn(move || {
            let result = fork_store.fork_conversation("conv-a", "conv-b", "m-1");
            let _ = done.send(result.is_ok());
        });
        assert!(
            got.recv_timeout(std::time::Duration::from_millis(750)).is_err(),
            "fork must not run while another store mutation holds the lock"
        );
        drop(guard);
        assert!(
            got.recv_timeout(std::time::Duration::from_secs(10)).unwrap(),
            "fork completes once the lock frees"
        );
        forked.join().unwrap();
        assert_eq!(
            store
                .read_conversation("conv-b")
                .and_then(|child| child.engine_messages)
                .map(|text| serde_json::from_str::<Vec<Value>>(&text).unwrap().len()),
            Some(1)
        );
    }
}

#[cfg(test)]
mod worktree_regression_tests {
    use super::*;

    /// Regression for the audit's CRITICAL finding: worktree chats could
    /// never be saved because the sanitizer rejected vibecode3/ branches
    /// while worktree.rs generates them.
    #[test]
    fn worktree_session_with_vibecode3_branch_round_trips() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        let record = SessionRecord {
            id: "s-worktree-test".into(),
            title: "Worktree chat".into(),
            project_id: "p-test".into(),
            project_root: temp.path().join("project").to_string_lossy().to_string(),
            workdir: temp.path().join("wt").to_string_lossy().to_string(),
            worktree: Some(WorktreeRef {
                path: temp.path().join("wt").to_string_lossy().to_string(),
                branch: "vibecode3/s-worktree-test".into(),
                base: "main".into(),
                created_at: 1,
            }),
            backend: BackendConfig { kind: vibe_protocol::BackendKind::Ollama, base_url: None, api_key: None },
            model_id: None,
            modes: WorkspaceModes { think: "medium".into(), verbose: "standard".into(), permission: "approve".into(), focus: false },
            created_at: 1,
            updated_at: 2,
            preview: "hello".into(),
            turns: 1,
            pinned: None,
            queued: None,
        };
        assert!(store.write_sessions(&[record.clone()]).is_ok());
        let loaded = store.read_sessions();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].worktree.as_ref().unwrap().branch, "vibecode3/s-worktree-test");
    }

    /// Legacy vibecode2/ branches still round-trip (VibeCode2-created worktrees).
    #[test]
    fn legacy_vibecode2_branch_still_round_trips() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path());
        let record = SessionRecord {
            id: "s-legacy".into(),
            title: "Legacy".into(),
            project_id: "p-test".into(),
            project_root: temp.path().to_string_lossy().to_string(),
            workdir: temp.path().to_string_lossy().to_string(),
            worktree: Some(WorktreeRef {
                path: temp.path().to_string_lossy().to_string(),
                branch: "vibecode2/s-legacy".into(),
                base: "main".into(),
                created_at: 1,
            }),
            backend: BackendConfig { kind: vibe_protocol::BackendKind::Ollama, base_url: None, api_key: None },
            model_id: None,
            modes: WorkspaceModes { think: "medium".into(), verbose: "standard".into(), permission: "approve".into(), focus: false },
            created_at: 1,
            updated_at: 2,
            preview: "legacy".into(),
            turns: 0,
            pinned: None,
            queued: None,
        };
        assert!(store.write_sessions(&[record]).is_ok());
        let loaded = store.read_sessions();
        assert_eq!(loaded[0].worktree.as_ref().unwrap().branch, "vibecode2/s-legacy");
    }
}
