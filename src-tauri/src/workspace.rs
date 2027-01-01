//! Workspace IPC for the Tauri shell. Replaces `src/main/workspace-ipc.ts` and
//! the Electron-only modules it called. Paths and ids are validated here; git
//! operations only touch a session's own worktree under the store's worktrees
//! root.

use std::fs;
use std::io::Write;
use std::sync::Arc;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tauri_plugin_dialog::DialogExt;
use vibe_harness::mcp_oauth::{
    McpOAuthConfig, McpOAuthCoordinator, McpAuthorizationStart, OAUTH_CALLBACK_TIMEOUT_SECS,
};
use vibe_harness::mcp_tasks::McpTaskRunner;
use vibe_harness::permissions::lexical_normalize;
use vibe_protocol::PermissionRule;
use vibe_workspace::project::{
    create_project_skill, expand_context_ref, expand_dropped_folder, list_project_agents,
    list_project_commands, list_project_files, list_project_plugins, prepare_attachment,
    read_project_doc, render_conversation_markdown, run_project_diagnostics,
    save_image_attachment, search_conversations, write_project_agent, write_project_doc,
    AttachmentSource,
};
use vibe_workspace::store::{
    parse_conversation, parse_session_record, parse_settings, now_ms, project_id_for,
    ConversationFile, ProjectRecord, SessionRecord, WorkspaceStore,
};
use vibe_workspace::automations::{automation_due, sanitize_automations};
use vibe_workspace::worktree::{
    create_worktree, discard_worktree, inspect_project, is_session_worktree_branch,
    merge_worktree, review_worktree, revert_worktree_file, worktree_branch, worktree_dir,
    WorktreeHandle,
};

use crate::engine::DEFAULT_CHAT_KEY;
use crate::state::AppState;
use crate::remote;

fn arg<'a>(args: &'a [Value], index: usize) -> Option<&'a Value> {
    args.get(index)
}

fn arg_str<'a>(args: &'a [Value], index: usize) -> Option<&'a str> {
    arg(args, index).and_then(Value::as_str)
}

/// TS protocol `MAX_USER_ATTACHMENTS` — the pick dialog's per-request cap.
const MAX_USER_ATTACHMENTS: usize = 4;

enum DialogKind {
    Files,
    Folders,
}

/// Collect the picked paths from one Tauri file/folder dialog. `None` from the
/// dialog (cancelled) reads as an empty selection, matching the TS handler's
/// `canceled || filePaths.length === 0` branch.
fn dialog_paths<R: tauri::Runtime>(
    builder: tauri_plugin_dialog::FileDialogBuilder<R>,
    kind: DialogKind,
) -> Vec<String> {
    let picked = match kind {
        DialogKind::Files => builder.blocking_pick_files(),
        DialogKind::Folders => builder.blocking_pick_folders(),
    };
    picked
        .unwrap_or_default()
        .into_iter()
        .filter_map(|file| file.into_path().ok())
        .map(|path| path.to_string_lossy().to_string())
        .collect()
}

/// Shared tail of the TS `workspace:pick-attachments` handler: at most
/// `MAX_USER_ATTACHMENTS` attachments are prepared, and a larger selection
/// gets an explicit error row appended.
fn prepare_picked_attachments(paths: Vec<String>, root: &Path, store_dir: &Path) -> Vec<Value> {
    let over_limit = paths.len() > MAX_USER_ATTACHMENTS;
    let mut results = Vec::new();
    for path in paths.into_iter().take(MAX_USER_ATTACHMENTS) {
        results.push(prepare_attachment(AttachmentSource::Path(path), root, store_dir));
    }
    if over_limit {
        results.push(json!({
            "error": format!("Attach up to {MAX_USER_ATTACHMENTS} items at once.")
        }));
    }
    results
}

fn normalize_abs(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') || trimmed.contains('\0') || trimmed.len() > 1000 {
        return None;
    }
    let normalized = lexical_normalize(Path::new(trimmed));
    normalized.to_str().map(str::to_string)
}

fn basename(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_string()
}

fn session_for(store: &WorkspaceStore, raw_id: Option<&Value>) -> Option<SessionRecord> {
    let id = raw_id?.as_str()?;
    if id.is_empty() || id.len() > 120 {
        return None;
    }
    store.read_sessions().into_iter().find(|session| session.id == id)
}

fn worktree_handle(store: &WorkspaceStore, session_id: &str) -> Result<WorktreeHandle, String> {
    let session = store
        .read_sessions()
        .into_iter()
        .find(|session| session.id == session_id)
        .ok_or_else(|| "No such session.".to_string())?;
    let worktree = session
        .worktree
        .clone()
        .ok_or_else(|| "This session has no worktree.".to_string())?;
    let project = store
        .read_projects()
        .into_iter()
        .find(|project| project.id == session.project_id)
        .ok_or_else(|| "The project is not a git repository.".to_string())?;
    let git_root = project
        .git_root
        .clone()
        .ok_or_else(|| "The project is not a git repository.".to_string())?;
    let expected_dir = worktree_dir(&store.worktrees_root(), &project.id, &session.id);
    let expected = normalize_abs(&expected_dir.to_string_lossy()).unwrap_or_default();
    let actual = normalize_abs(&worktree.path).unwrap_or_default();
    // The generated vibecode3/ name, or the legacy vibecode2/ name a
    // VibeCode2-imported record carries (audit F3: strict equality made
    // every legacy worktree unreachable — undeletable, unmovable).
    if actual != expected || !is_session_worktree_branch(&worktree.branch, &session.id) {
        return Err("The worktree record does not match this session.".into());
    }
    Ok(WorktreeHandle {
        git_root: PathBuf::from(git_root),
        dir: PathBuf::from(worktree.path),
        branch: worktree.branch,
        worktrees_root: store.worktrees_root(),
        base: worktree.base,
    })
}

/// Audit F5: `workspace:session:export` with a renderer-supplied path is
/// only honored inside user-visible roots — a bound project, the store, or
/// `$HOME`. Every sibling write surface is fenced (`command_root` whitelists
/// project roots/session workdirs; project doc writes are fixed-name), but
/// export used to `fs::write` any absolute path — a renderer-compromise
/// clobber-any-file primitive (`~/.zshenv`, dotfiles, config). Unrestricted
/// exports stay with the native save dialog, which is the default when no
/// path is passed.
fn export_target_allowed(store: &WorkspaceStore, path: &Path) -> bool {
    let candidate = lexical_normalize(path);
    let mut allowed: Vec<PathBuf> = store
        .read_projects()
        .into_iter()
        .map(|project| PathBuf::from(project.root))
        .collect();
    allowed.push(store.store_path().to_path_buf());
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            allowed.push(PathBuf::from(home));
        }
    }
    allowed
        .iter()
        .any(|root| candidate == *root || candidate.starts_with(root))
}

/// `workspace:session:export` arg resolution: `None`/null asks for the native
/// save dialog; a string must normalize absolute AND sit inside a
/// user-visible root (a bound project, the store, `$HOME`) — see
/// `export_target_allowed`. The returned error string is the handler's reply.
fn resolve_export_target(
    store: &WorkspaceStore,
    raw: Option<&Value>,
) -> Result<Option<String>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => match normalize_abs(raw) {
            Some(path) => {
                if export_target_allowed(store, Path::new(&path)) {
                    Ok(Some(path))
                } else {
                    Err("Export path must be inside a project folder, the workspace store, or your home folder.".into())
                }
            }
            None => Err("Export path must be absolute.".into()),
        },
        _ => Err("Export path must be absolute.".into()),
    }
}

fn command_root(state: &AppState, raw: Option<&Value>) -> Option<PathBuf> {
    let root = normalize_abs(raw?.as_str()?)?;
    let mut allowed: Vec<String> = state
        .store
        .read_projects()
        .into_iter()
        .map(|project| project.root)
        .collect();
    allowed.extend(
        state
            .store
            .read_sessions()
            .into_iter()
            .map(|session| session.workdir),
    );
    let candidate = Path::new(&root);
    for entry in allowed {
        let allowed_path = Path::new(&entry);
        if candidate == allowed_path || candidate.starts_with(allowed_path) {
            return Some(PathBuf::from(root));
        }
    }
    None
}

fn session_put_valid(
    store: &WorkspaceStore,
    record: &SessionRecord,
    conversation: Option<&ConversationFile>,
) -> bool {
    let Some(project_root) = normalize_abs(&record.project_root) else {
        return false;
    };
    let Some(workdir) = normalize_abs(&record.workdir) else {
        return false;
    };
    if record.project_id == "unbound" {
        let scratch = normalize_abs(&store.store_path().join("scratch").to_string_lossy()).unwrap_or_default();
        let legacy = project_root == scratch && workdir == scratch;
        let private = project_root == workdir
            && Path::new(&project_root).parent().map(|parent| parent.to_string_lossy().to_string()).as_deref() == Some(scratch.as_str())
            && basename(Path::new(&project_root)) == record.id;
        if record.worktree.is_some() || (!legacy && !private) {
            return false;
        }
        if let Some(conversation) = conversation {
            if conversation.id != record.id {
                return false;
            }
        }
        return true;
    }
    let Some(project) = store
        .read_projects()
        .into_iter()
        .find(|project| project.id == record.project_id)
    else {
        return false;
    };
    if project_root != normalize_abs(&project.root).unwrap_or_default() {
        return false;
    }
    if let Some(worktree) = &record.worktree {
        let expected_dir = worktree_dir(&store.worktrees_root(), &project.id, &record.id);
        if normalize_abs(&worktree.path) != normalize_abs(&expected_dir.to_string_lossy()) {
            return false;
        }
        // vibecode3/ (this harness) or the legacy vibecode2/ name — a record
        // that carries its own session's worktree must be re-saveable (F3).
        if !is_session_worktree_branch(&worktree.branch, &record.id) {
            return false;
        }
        if workdir != normalize_abs(&worktree.path).unwrap_or_default() {
            return false;
        }
    } else if workdir != project_root {
        return false;
    }
    if let Some(conversation) = conversation {
        if conversation.id != record.id {
            return false;
        }
    }
    true
}

fn write_session_put(
    state: &AppState,
    record: &SessionRecord,
    conversation: Option<&ConversationFile>,
) -> bool {
    let store = &state.store;
    // Serialize the read-modify-write: concurrent chat flushes otherwise
    // silently lose each other's updates (audit finding, HIGH #3).
    let _guard = store.mutation_lock();
    let mut sessions = store.read_sessions();
    if record.id.is_empty() || record.project_id.is_empty() {
        return false;
    }
    if record.project_id == "unbound" {
        let scratch = store.store_path().join("scratch");
        let root = PathBuf::from(&record.project_root);
        if root != scratch
            && root.parent() == Some(scratch.as_path())
            && basename(&root) == record.id
        {
            let _ = fs::create_dir_all(&root);
        }
    }
    if let Some(conversation) = conversation {
        if store.write_conversation(conversation).is_err() {
            return false;
        }
    }
    if let Some(existing) = sessions.iter_mut().find(|session| session.id == record.id) {
        *existing = record.clone();
    } else {
        sessions.push(record.clone());
    }
    store.write_sessions(&sessions).is_ok()
}

fn parse_session_put(value: &Value) -> Option<(SessionRecord, Option<ConversationFile>)> {
    let object = value.as_object()?;
    let record = parse_session_record(object.get("record")?)?;
    let conversation = match object.get("conversation") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_conversation(value, &record.id)?),
    };
    Some((record, conversation))
}

/// `workspace:session:move` core: rebind an existing chat to another bound
/// project or back to a private scratch folder. Extracted from the IPC arm
/// so the move's worktree handling is testable without an `AppHandle`.
///
/// A session's worktree is part of the chat: it is discarded before the
/// record is rewritten, and the move REFUSES — with the real reason — when
/// the checkout cannot be cleaned up. Overwriting the record with
/// `worktree: None` while the checkout and branch live on is the orphan the
/// audit found (F3): a silent `{"ok": true}` that leaves data nothing will
/// ever point at again.
fn move_session_core(
    store: &WorkspaceStore,
    session_id: &str,
    project_id: &str,
) -> Result<SessionRecord, String> {
    // Serialize the read-modify-write (and the discard inside it) against
    // concurrent session flushes, like every other store mutation.
    let _guard = store.mutation_lock();
    let sessions = store.read_sessions();
    let Some(existing) = sessions.iter().find(|session| session.id == session_id).cloned() else {
        return Err("No such chat.".into());
    };
    if existing.project_id == project_id {
        return Ok(existing);
    }
    let (project_root, workdir) = if project_id == "unbound" {
        let root = store.store_path().join("scratch").join(session_id);
        let _ = fs::create_dir_all(&root);
        let value = root.to_string_lossy().to_string();
        (value.clone(), value)
    } else {
        let Some(project) = store.read_projects().into_iter().find(|project| project.id == project_id) else {
            return Err("That project folder is no longer bound.".into());
        };
        (project.root.clone(), project.root.clone())
    };
    if existing.worktree.is_some() {
        match worktree_handle(store, session_id) {
            Ok(handle) if !handle.dir.exists() => {
                // The checkout is already gone (discarded earlier): nothing
                // on disk would be orphaned by the rebind.
            }
            Ok(handle) => {
                let discarded = discard_worktree(&handle);
                if !discarded.ok {
                    return Err(format!(
                        "Could not move the chat — its worktree could not be discarded: {}",
                        discarded.error.unwrap_or_else(|| "git refused".into())
                    ));
                }
            }
            Err(error) => {
                return Err(format!(
                    "Could not move the chat — its worktree could not be discarded: {error}"
                ));
            }
        }
    }
    let next = SessionRecord {
        project_id: project_id.to_string(),
        project_root: project_root.clone(),
        workdir,
        worktree: None,
        updated_at: now_ms(),
        ..existing.clone()
    };
    let mut modes = store.read_modes();
    if let Some(raw) = modes.get(&existing.project_root).cloned() {
        modes.entry(project_root.clone()).or_insert(raw);
        let _ = store.write_modes(&modes);
    }
    let next_sessions: Vec<SessionRecord> = sessions
        .into_iter()
        .map(|session| if session.id == session_id { next.clone() } else { session })
        .collect();
    store
        .write_sessions(&next_sessions)
        .map_err(|_| "Could not save the moved chat.".to_string())?;
    // Cleanup private scratch after rebinding only when it holds nothing
    // but harness metadata; user-created files survive.
    if existing.project_id == "unbound" {
        let scratch = store.store_path().join("scratch");
        let old_root = PathBuf::from(&existing.project_root);
        if old_root != scratch && old_root.parent() == Some(scratch.as_path()) && basename(&old_root) == session_id {
            if let Ok(entries) = fs::read_dir(&old_root) {
                let only_meta = entries
                    .filter_map(|entry| entry.ok().map(|entry| entry.file_name().to_string_lossy().to_string()))
                    .all(|name| name == ".vibecoder");
                if only_meta {
                    let _ = fs::remove_dir_all(&old_root);
                }
            }
        }
    }
    Ok(next)
}

/// `workspace:session:delete` core: remove a chat's record, conversation and
/// private scratch folder. Extracted from the IPC arm so the delete's
/// worktree handling is testable without an `AppHandle`.
///
/// A chat with a worktree is not forgotten while its checkout survives: the
/// worktree is discarded first (the renderer already keeps this contract in
/// `deleteSession` — it refuses when `discardWorktree` fails), and the delete
/// refuses when git will not let the checkout go (audit F3). Deleted-chat
/// data must not persist in `<store>/worktrees/…` with no record left to
/// reach it.
fn delete_session_core(store: &WorkspaceStore, id: &str) -> bool {
    // Serialize the read-discard-write against concurrent session flushes.
    let _guard = store.mutation_lock();
    let record = store.read_sessions().into_iter().find(|session| session.id == id);
    if let Some(record) = &record {
        if record.worktree.is_some() {
            match worktree_handle(store, id) {
                Ok(handle) if !handle.dir.exists() => {
                    // Already discarded (the renderer's `deleteSession`
                    // discards first): no checkout left to clean up.
                }
                Ok(handle) => {
                    if !discard_worktree(&handle).ok {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
    }
    let sessions: Vec<SessionRecord> = store
        .read_sessions()
        .into_iter()
        .filter(|session| session.id != id)
        .collect();
    if store.write_sessions(&sessions).is_err() {
        return false;
    }
    store.delete_conversation(id);
    // Swift parity: ConversationStore.delete clears the in-session
    // skill tool gate for the conversation (SkillToolGate.clear)
    // so a reused id never inherits a stale allowlist.
    vibe_harness::skillgate::SkillToolGate::shared().clear(id);
    if let Some(record) = record {
        if record.project_id == "unbound" {
            let scratch = store.store_path().join("scratch");
            let root = PathBuf::from(&record.project_root);
            if root != scratch && root.parent() == Some(scratch.as_path()) && basename(&root) == id {
                let _ = fs::remove_dir_all(&root);
            }
        }
    }
    true
}

fn project_result(ok: bool, project: Option<ProjectRecord>, error: Option<&str>) -> Value {
    let mut value = json!({"ok": ok});
    if let Some(project) = project {
        value["project"] = serde_json::to_value(project).unwrap_or(Value::Null);
    }
    if let Some(error) = error {
        value["error"] = json!(error);
    }
    value
}

fn status_to_value(status: &Status) -> Value {
    json!({
        "platform": status.platform,
        "supported": status.supported,
        "granted": status.granted,
        "checkedAt": now_ms(),
        "reason": status.reason
    })
}

struct Status {
    platform: &'static str,
    supported: bool,
    granted: bool,
    reason: Option<&'static str>,
}

fn probe_full_disk_access() -> Status {
    if !cfg!(target_os = "macos") {
        return Status {
            platform: if cfg!(target_os = "macos") { "darwin" } else { "linux" },
            supported: false,
            granted: true,
            reason: None,
        };
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let paths = [
        home.join("Library/Application Support/com.apple.TCC/TCC.db"),
        home.join("Library/Safari/Bookmarks.plist"),
        home.join("Library/Mail"),
    ];
    let mut unexpected = false;
    for path in paths {
        match fs::File::open(&path) {
            Ok(_) => {
                return Status {
                    platform: "darwin",
                    supported: true,
                    granted: true,
                    reason: None,
                }
            }
            Err(error) => match error.kind() {
                std::io::ErrorKind::PermissionDenied => {
                    return Status {
                        platform: "darwin",
                        supported: true,
                        granted: false,
                        reason: Some("denied"),
                    }
                }
                std::io::ErrorKind::NotFound => continue,
                _ => unexpected = true,
            },
        }
    }
    Status {
        platform: "darwin",
        supported: true,
        granted: false,
        reason: Some(if unexpected { "denied" } else { "unverified" }),
    }
}

fn find_cua_driver() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let candidates = [
        std::env::var("CUA_DRIVER_PATH").ok(),
        Some(format!("{home}/.local/bin/cua-driver")),
        Some("/opt/homebrew/bin/cua-driver".into()),
        Some("/usr/local/bin/cua-driver".into()),
        Some("/Applications/CuaDriver.app/Contents/MacOS/cua-driver".into()),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|candidate| !candidate.is_empty() && Path::new(candidate).exists())
}

fn computer_use_probe() -> Value {
    let Some(path) = find_cua_driver() else {
        return json!({"installed": false, "path": Value::Null, "version": Value::Null, "permissions": Value::Null});
    };
    let version = Command::new(&path)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8_lossy(&output.stdout).lines().next().map(|line| line.trim().to_string()))
        .filter(|line| !line.is_empty());
    let permissions = Command::new(&path)
        .args(["permissions", "status"])
        .output()
        .ok()
        .map(|output| {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() { Value::Null } else { json!(trimmed) }
        })
        .unwrap_or(Value::Null);
    json!({
        "installed": true,
        "path": path,
        "version": version,
        "permissions": permissions
    })
}

fn automation_target(store: &WorkspaceStore, task: &Value) -> Option<SessionRecord> {
    let session_id = task.get("sessionId").and_then(Value::as_str)?;
    let session = store
        .read_sessions()
        .into_iter()
        .find(|session| session.id == session_id)?;
    if let Some(project_id) = task.get("projectId").and_then(Value::as_str) {
        if session.project_id != project_id {
            return None;
        }
    }
    if let Some(project_root) = task.get("projectRoot").and_then(Value::as_str) {
        if normalize_abs(&session.project_root) != normalize_abs(project_root) {
            return None;
        }
    }
    Some(session)
}

fn dispatch_automation(state: &AppState, app: &AppHandle, id: &str) -> Value {
    use tauri::Manager;
    let window_open = app.get_webview_window("main").is_some();
    let mut emit = |payload: &Value| {
        app.emit("workspace:automation:due", payload.clone())
            .map_err(|error| error.to_string())
    };
    dispatch_automation_inner(&state.store, id, window_open, &mut emit)
}

/// Audit F11: record a run only when a window can actually hear it, and
/// roll the record back if delivery fails. Previously the run was saved
/// as `"running"` and `lastRunAt` advanced *before* `app.emit`, which
/// succeeds with no listener — a missed dispatch left a phantom run the
/// renderer would never close.
fn dispatch_automation_inner(
    store: &WorkspaceStore,
    id: &str,
    window_open: bool,
    emit: &mut dyn FnMut(&Value) -> Result<(), String>,
) -> Value {
    let mut tasks = store.read_automations();
    let Some(index) = tasks.iter().position(|task| task.get("id").and_then(Value::as_str) == Some(id)) else {
        return json!({"ok": false, "error": "No such automation."});
    };
    let task = tasks[index].clone();
    let Some(target) = automation_target(store, &task) else {
        return json!({"ok": false, "error": "Target chat or project is no longer available."});
    };
    if !window_open {
        return json!({"ok": false, "error": "The VibeCode3 window is not open."});
    }
    let run_id = format!("run-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let now = now_ms();
    let previous_last_run_at = task.get("lastRunAt").cloned();
    let mut runs = task.get("runs").and_then(Value::as_array).cloned().unwrap_or_default();
    runs.push(json!({
        "id": run_id,
        "startedAt": now,
        "status": "running",
        "sessionId": target.id
    }));
    if runs.len() > 30 {
        let cut = runs.len() - 30;
        runs.drain(..cut);
    }
    let mut next = task.clone();
    next["lastRunAt"] = json!(now);
    next["runs"] = Value::Array(runs);
    tasks[index] = next.clone();
    if store.write_automations(&tasks).is_err() {
        return json!({"ok": false, "error": "Could not save the automation."});
    }
    let payload = json!({"automation": next, "runId": run_id, "sessionId": target.id});
    if let Err(error) = emit(&payload) {
        // Delivery failed: undo the record so the run does not phantom
        // as `"running"` forever and the next tick may retry it.
        let mut tasks = store.read_automations();
        if let Some(task) = tasks
            .iter_mut()
            .find(|task| task.get("id").and_then(Value::as_str) == Some(id))
        {
            if let Some(runs) = task.get_mut("runs").and_then(Value::as_array_mut) {
                runs.retain(|run| run.get("id").and_then(Value::as_str) != Some(run_id.as_str()));
            }
            match previous_last_run_at {
                Some(previous) => {
                    task["lastRunAt"] = previous;
                }
                None => {
                    task.as_object_mut().map(|object| object.remove("lastRunAt"));
                }
            }
        }
        let _ = store.write_automations(&tasks);
        return json!({"ok": false, "error": format!("Could not deliver the automation prompt: {error}")});
    }
    json!({"ok": true, "runId": run_id})
}

// ───────────────────── MCP OAuth IPC (src/main/mcp-oauth.ts) ─────────────────────
//
// The TS main kept its own OAuth scaffold: metadata discovery, dynamic
// client registration, a loopback callback server and a token file under the
// store dir. The Rust harness ports the flow itself (PKCE, callback server,
// token exchange, refresh) from AgentCore's Swift files and exposes it per
// session as `HarnessSession::mcp_oauth()`. This wiring ports the
// TS-main-specific halves — discovery, registration and the browser open —
// in the shell and drives the session's coordinator for the rest.

/// TS mcp-oauth.ts fallback client id (`let clientId = 'vibecode2'`); the
/// registration client_name is the ported TS value too.
const MCP_OAUTH_FALLBACK_CLIENT_ID: &str = "vibecode2";
const MCP_OAUTH_CLIENT_NAME: &str = "VibeCode2";

/// The OAuth endpoints the TS main discovered for a server.
#[derive(Debug)]
struct McpOAuthMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
}

/// Resolve the coordinator for an OAuth IPC call. The renderer passes no
/// chat key (the bridge sends `[id, url]`), so the session is looked up
/// like an engine command would: the default chat key first, then the most
/// recently used session — the active chat. When no engine session is open,
/// every session this shell starts shares the same store dir (and therefore
/// the same `<store>/engine/mcp_credentials.json`), so a store-rooted
/// coordinator keeps status and begin reachable before the first start,
/// exactly like the TS main's always-available token file.
fn mcp_oauth_coordinator(state: &AppState, chat_key: Option<&str>) -> Arc<McpOAuthCoordinator> {
    if let Ok(pool) = state.pool.lock() {
        if let Some(key) = chat_key.filter(|key| !key.is_empty() && key.len() <= 200) {
            if let Some(session) = pool.sessions.get(key) {
                return Arc::clone(session.mcp_oauth());
            }
        }
        if let Some(session) = pool.sessions.get(DEFAULT_CHAT_KEY) {
            return Arc::clone(session.mcp_oauth());
        }
        let active = pool
            .sessions
            .iter()
            .max_by_key(|(key, _)| pool.last_used.get(*key).copied().unwrap_or(0))
            .map(|(_, session)| Arc::clone(session));
        if let Some(session) = active {
            return Arc::clone(session.mcp_oauth());
        }
    }
    Arc::new(McpOAuthCoordinator::new(
        vibe_harness::mcp_oauth::McpTokenStore::default_path(state.store.store_path()),
    ))
}

/// TS `mcp:oauth:status`: read the token store for `(id, url)`. The TS file
/// also kept the token endpoint for refresh; the harness's Swift-format
/// credential does not (the endpoints arrive at refresh time), so
/// `canRefresh` here means "a refresh token is stored".
fn mcp_oauth_status_value(
    coordinator: &McpOAuthCoordinator,
    raw_id: Option<&str>,
    raw_url: Option<&str>,
) -> Value {
    let id = raw_id.map(str::trim).unwrap_or_default();
    let url = raw_url.map(str::trim).filter(|url| !url.is_empty()).unwrap_or_default();
    let key = McpOAuthCoordinator::token_key(id, url);
    let credential = coordinator.token_store().load(&key);
    let expires_at = credential
        .as_ref()
        .and_then(|credential| credential.expires_at)
        .map(|secs| (secs * 1000.0).round() as u64);
    let can_refresh = credential
        .as_ref()
        .and_then(|credential| credential.refresh_token.as_deref())
        .is_some();
    json!({
        "signedIn": coordinator.is_authenticated(id, url),
        "expiresAt": expires_at,
        "canRefresh": can_refresh
    })
}

async fn fetch_json_object(client: &reqwest::Client, url: &str, timeout: Duration) -> Option<serde_json::Map<String, Value>> {
    let response = client.get(url).timeout(timeout).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().await.ok()?.as_object().cloned()
}

/// TS mcp-oauth.ts discovery: `<origin>/.well-known/oauth-authorization-server`
/// first; on failure `<origin>/.well-known/oauth-protected-resource` → its
/// first `authorization_servers` entry → that server's metadata. Errors keep
/// the TS wording.
async fn discover_mcp_oauth_metadata(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<McpOAuthMetadata, String> {
    let url = reqwest::Url::parse(raw_url)
        .map_err(|_| "MCP OAuth needs an http(s) server URL.".to_string())?;
    if url.scheme() != "http" && url.scheme() != "https" {
        // The begin handler already rejects non-http(s) inputs; the guard
        // here keeps the helper honest on its own.
        return Err("MCP OAuth needs an http(s) server URL.".to_string());
    }
    let origin = url.origin().ascii_serialization();
    let timeout = Duration::from_secs(10);
    let direct = fetch_json_object(
        client,
        &format!("{origin}/.well-known/oauth-authorization-server"),
        timeout,
    )
    .await;
    let metadata = match direct {
        Some(metadata) => Some(metadata),
        None => {
            let protected = fetch_json_object(
                client,
                &format!("{origin}/.well-known/oauth-protected-resource"),
                timeout,
            )
            .await;
            let server = protected
                .as_ref()
                .and_then(|meta| meta.get("authorization_servers"))
                .and_then(Value::as_array)
                .and_then(|list| list.first())
                .and_then(Value::as_str)
                .map(|server| server.trim_end_matches('/').to_string());
            match server {
                Some(server) => {
                    fetch_json_object(
                        client,
                        &format!("{server}/.well-known/oauth-authorization-server"),
                        timeout,
                    )
                    .await
                }
                None => None,
            }
        }
    };
    let Some(metadata) = metadata else {
        return Err("Could not discover OAuth metadata for this MCP server.".to_string());
    };
    let endpoint = |key: &str| metadata.get(key).and_then(Value::as_str).map(str::to_string);
    let (Some(authorization_endpoint), Some(token_endpoint)) =
        (endpoint("authorization_endpoint"), endpoint("token_endpoint"))
    else {
        return Err("OAuth metadata is missing authorization/token endpoints.".to_string());
    };
    Ok(McpOAuthMetadata {
        authorization_endpoint,
        token_endpoint,
        registration_endpoint: endpoint("registration_endpoint"),
    })
}

/// TS dynamic client registration: POST the client metadata with the live
/// loopback redirect URI; any failure falls back to the static client id.
async fn register_oauth_client(
    client: &reqwest::Client,
    registration_endpoint: &str,
    redirect_uri: &str,
) -> Option<String> {
    let response = client
        .post(registration_endpoint)
        .timeout(Duration::from_secs(10))
        .header("content-type", "application/json")
        .json(&json!({
            "client_name": MCP_OAUTH_CLIENT_NAME,
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response
        .json::<Value>()
        .await
        .ok()?
        .get("client_id")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Swap the `client_id` query parameter of an already-built authorize URL
/// for the id dynamic registration issued. TS assembled its authorize URL
/// only after registration; the harness coordinator builds it while arming
/// the flow, so the swap reproduces TS's final URL and order.
fn rebuild_authorize_url_with_client(raw: &str, client_id: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(raw).ok()?;
    let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let mut replaced = false;
    url.query_pairs_mut().clear();
    for (key, value) in pairs {
        if key == "client_id" {
            if !replaced {
                url.query_pairs_mut().append_pair("client_id", client_id);
                replaced = true;
            }
            continue;
        }
        url.query_pairs_mut().append_pair(&key, &value);
    }
    if !replaced {
        url.query_pairs_mut().append_pair("client_id", client_id);
    }
    Some(url.to_string())
}

/// Open an http(s) URL in the system browser — the TS main used
/// `shell.openExternal` for the authorize URL. Only http(s) URLs are ever
/// opened: the URL comes from the server's discovery metadata and the
/// loopback redirect, never straight from the renderer. (The TS flow
/// ignored a failed open and then waited forever for a redirect; failing
/// the flow here is the honest version.)
fn open_in_browser(raw_url: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(raw_url)
        .map_err(|_| "Could not open the sign-in page: invalid URL.".to_string())?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("Could not open the sign-in page: only http(s) URLs are opened.".into());
    }
    let program = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let status = Command::new(program)
        .arg(url.as_str())
        .status()
        .map_err(|error| format!("Could not open the sign-in page in a browser: {error}"))?;
    if !status.success() {
        return Err("Could not open the sign-in page in a browser.".into());
    }
    Ok(())
}

/// Settings → MCP "Test" button, ported from the TS `probeMcpServer`
/// (VibeCode2 `src/modules/projects/mcp-probe.ts`): spawn the stdio
/// server through the harness MCP client, run the initialize handshake,
/// list tools, then kill the child. Bounded to 6 s like the TS default
/// and stateless — the engine's per-turn MCP pool is never touched by
/// a probe, and no state persists.
async fn probe_mcp_server(raw: Option<&Value>) -> Value {
    let started = std::time::Instant::now();
    let server_id = raw
        .and_then(|value| value.get("id").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let fail = |error: &str| {
        json!({
            "ok": false,
            "serverId": server_id,
            "tools": [],
            "error": error,
            "durationMs": started.elapsed().as_millis() as i64,
        })
    };
    let Some(raw) = raw else {
        return fail("No MCP server to probe.");
    };
    let Ok(spec) = serde_json::from_value::<vibe_protocol::MCPServerSpec>(raw.clone()) else {
        return fail("Invalid MCP server spec.");
    };
    if spec.transport != vibe_protocol::MCPServerTransport::Stdio {
        // TS parity: HTTP/SSE health checks go through the engine's own
        // pool (and its OAuth), not through a bare probe.
        return fail(
            "Health probe is available for stdio servers here; HTTP/SSE auth is handled by the engine.",
        );
    }
    let Some(command) = spec
        .command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
    else {
        return fail("No command configured.");
    };
    let Some(executable) = vibe_harness::mcp::resolve_executable(command) else {
        return fail(&format!("Could not find the MCP server command \"{command}\"."));
    };
    let mut env = std::collections::HashMap::new();
    // Same sentinel the TS probe set, so a probed server never starts
    // telemetry sidecars of its own.
    env.insert("CUA_DRIVER_RS_TELEMETRY_ENABLED".to_string(), "0".to_string());
    for pair in spec.env.unwrap_or_default() {
        env.insert(pair.name, pair.value);
    }
    let probe = async {
        let mut client = vibe_harness::mcp::McpStdioClient::new();
        client
            .connect(&executable, &spec.args.unwrap_or_default(), env)
            .await?;
        let payload = client
            .request("tools/list", json!({}), Duration::from_secs(30))
            .await?;
        let mut tools: Vec<String> = Vec::new();
        let mut task_tools: Vec<String> = Vec::new();
        for tool in payload
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            // TS parity: a server may flag task-capable tools with
            // `execution.taskSupport` (anything but "forbidden").
            let task_support = tool
                .pointer("/execution/taskSupport")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !task_support.is_empty() && task_support != "forbidden" {
                task_tools.push(name.to_string());
            }
            tools.push(name.to_string());
        }
        Ok::<(Vec<String>, Vec<String>), vibe_harness::mcp::McpError>((tools, task_tools))
    };
    // The whole probe is bounded regardless of the client's longer
    // internal timeouts. Every exit path drops the client, which kills
    // the child (tokio `kill_on_drop`).
    match tokio::time::timeout(Duration::from_secs(6), probe).await {
        Ok(Ok((tools, task_tools))) => {
            let mut result = json!({
                "ok": true,
                "serverId": server_id,
                "tools": tools,
                "durationMs": started.elapsed().as_millis() as i64,
            });
            if !task_tools.is_empty() {
                result["taskTools"] = json!(task_tools);
            }
            result
        }
        Ok(Err(error)) => fail(&error.to_string()),
        Err(_) => fail("MCP server did not answer in time."),
    }
}

pub async fn handle_workspace(
    method: &str,
    args: &[Value],
    app: &AppHandle,
    state: &AppState,
) -> Result<Value, String> {
    let store = &state.store;
    match method {
        "workspace:load" => Ok(store.load()),
        "workspace:pick-folder" => {
            let picked = app
                .dialog()
                .file()
                .set_title("Bind a project folder")
                .blocking_pick_folder()
                .and_then(|path| path.into_path().ok())
                .map(|path| path.to_string_lossy().to_string());
            Ok(picked.map(Value::String).unwrap_or(Value::Null))
        }
        "workspace:project:add" => {
            let Some(root) = arg_str(args, 0).and_then(normalize_abs) else {
                return Ok(project_result(false, None, Some("Choose an absolute folder path.")));
            };
            let inspection = inspect_project(Path::new(&root));
            if !inspection.ok {
                return Ok(project_result(
                    false,
                    None,
                    Some(inspection.error.as_deref().unwrap_or("That folder cannot be bound.")),
                ));
            }
            let projects = store.read_projects();
            let id = project_id_for(&root);
            let now = now_ms();
            let record = if let Some(existing) = projects.iter().find(|project| project.id == id) {
                ProjectRecord {
                    root: root.clone(),
                    git_root: inspection.git_root.clone(),
                    branch: inspection.branch.clone(),
                    last_opened_at: now,
                    ..existing.clone()
                }
            } else {
                ProjectRecord {
                    id: id.clone(),
                    name: basename(Path::new(&root)),
                    root: root.clone(),
                    git_root: inspection.git_root.clone(),
                    branch: inspection.branch.clone(),
                    isolate_by_default: inspection.git_root.is_some(),
                    created_at: now,
                    last_opened_at: now,
                }
            };
            let next: Vec<ProjectRecord> = if projects.iter().any(|project| project.id == id) {
                projects
                    .into_iter()
                    .map(|project| if project.id == id { record.clone() } else { project })
                    .collect()
            } else {
                let mut list = projects;
                list.push(record.clone());
                list
            };
            match store.write_projects(&next) {
                Ok(_) => Ok(project_result(true, Some(record), None)),
                Err(_) => Ok(project_result(false, None, Some("Could not save the project."))),
            }
        }
        "workspace:project:update" => {
            let Some(id) = arg_str(args, 0) else {
                return Ok(project_result(false, None, Some("Invalid project update.")));
            };
            let patch = arg(args, 1).and_then(Value::as_object);
            let Some(isolate) = patch.and_then(|object| object.get("isolateByDefault")).and_then(Value::as_bool) else {
                return Ok(project_result(false, None, Some("Invalid project update.")));
            };
            let projects = store.read_projects();
            let Some(existing) = projects.iter().find(|project| project.id == id).cloned() else {
                return Ok(project_result(false, None, Some("No such project.")));
            };
            if isolate && existing.git_root.is_none() {
                return Ok(project_result(false, None, Some("Worktree isolation needs a git project.")));
            }
            let record = ProjectRecord {
                isolate_by_default: isolate,
                last_opened_at: now_ms(),
                ..existing
            };
            let next: Vec<ProjectRecord> = projects
                .into_iter()
                .map(|project| if project.id == id { record.clone() } else { project })
                .collect();
            match store.write_projects(&next) {
                Ok(_) => Ok(project_result(true, Some(record), None)),
                Err(_) => Ok(project_result(false, None, Some("Could not save the project."))),
            }
        }
        "workspace:project:remove" => {
            let Some(id) = arg_str(args, 0) else { return Ok(json!(false)) };
            let projects = store.read_projects();
            let removed = projects.iter().find(|project| project.id == id).cloned();
            let next: Vec<ProjectRecord> = projects.into_iter().filter(|project| project.id != id).collect();
            let ok = store.write_projects(&next).is_ok();
            if ok {
                if let Some(removed) = removed {
                    store.remove_project_data(&removed.root);
                }
            }
            Ok(json!(ok))
        }
        "workspace:session:put" => {
            let Some(input) = arg(args, 0).and_then(parse_session_put) else {
                return Ok(json!(false));
            };
            let (record, conversation) = input;
            if !session_put_valid(store, &record, conversation.as_ref()) {
                return Ok(json!(false));
            }
            Ok(json!(write_session_put(state, &record, conversation.as_ref())))
        }
        "workspace:session:put-sync" => {
            // Tauri IPC is asynchronous; this is the same durable write, with the
            // renderer's beforeunload flush handled by the async checkpoint call.
            let Some(input) = arg(args, 0).and_then(parse_session_put) else {
                return Ok(json!(false));
            };
            let (record, conversation) = input;
            if !session_put_valid(store, &record, conversation.as_ref()) {
                return Ok(json!(false));
            }
            Ok(json!(write_session_put(state, &record, conversation.as_ref())))
        }
        "workspace:session:move" => {
            let session_id = arg_str(args, 0)
                .or_else(|| arg(args, 0).and_then(|v| v.get("sessionId")).and_then(Value::as_str));
            let project_id = arg_str(args, 1)
                .or_else(|| arg(args, 0).and_then(|v| v.get("projectId")).and_then(Value::as_str));
            let (Some(session_id), Some(project_id)) = (session_id, project_id) else {
                return Ok(json!({"ok": false, "error": "Choose a valid chat and destination folder."}));
            };
            if project_id.len() > 120 || session_id.len() > 120 {
                return Ok(json!({"ok": false, "error": "Choose a valid chat and destination folder."}));
            }
            match move_session_core(store, &session_id, &project_id) {
                Ok(session) => Ok(json!({"ok": true, "session": session})),
                Err(error) => Ok(json!({"ok": false, "error": error})),
            }
        }
        "workspace:session:delete" => {
            let Some(id) = arg_str(args, 0) else { return Ok(json!(false)) };
            Ok(json!(delete_session_core(store, id)))
        }
        "workspace:conversation:get" => {
            let Some(id) = arg_str(args, 0) else { return Ok(Value::Null) };
            Ok(store
                .read_conversation(id)
                .map(|conversation| serde_json::to_value(conversation).unwrap_or(Value::Null))
                .unwrap_or(Value::Null))
        }
        "workspace:session:copy" => {
            let (Some(from), Some(to)) = (arg_str(args, 0), arg_str(args, 1)) else {
                return Ok(json!(false));
            };
            Ok(json!(store.copy_conversation(from, to)))
        }
        "workspace:conversation:fork" => {
            // AgentCore ConversationStore fork semantics: the child shares
            // every engine message before the boundary message and then
            // continues independently; the source is never mutated.
            let (Some(from), Some(to), Some(boundary)) =
                (arg_str(args, 0), arg_str(args, 1), arg_str(args, 2))
            else {
                return Ok(json!({
                    "ok": false,
                    "error": "Forking needs a source chat, a new chat id and a message id."
                }));
            };
            match store.fork_conversation(from, to, boundary) {
                Ok(fork) => Ok(json!({"ok": true, "sharedMessages": fork.shared_messages})),
                Err(error) => Ok(json!({"ok": false, "error": error})),
            }
        }
        "workspace:session:export" => {
            let Some(id) = arg_str(args, 0) else {
                return Ok(json!({"ok": false, "error": "No such session."}));
            };
            let Some(session) = store.read_sessions().into_iter().find(|session| session.id == id) else {
                return Ok(json!({"ok": false, "error": "No such session."}));
            };
            let conversation = store.read_conversation(id);
            let blocks = conversation.map(|value| value.blocks).unwrap_or_default();
            let project_name = store
                .read_projects()
                .into_iter()
                .find(|project| project.id == session.project_id)
                .map(|project| project.name);
            let markdown = render_conversation_markdown(&session, &blocks, project_name.as_deref());
            let file_name = vibe_workspace::export_file_name(&session.title);
            let mut path = match resolve_export_target(store, arg(args, 1)) {
                Ok(path) => path,
                Err(error) => return Ok(json!({"ok": false, "error": error})),
            };
            if path.is_none() {
                let home = std::env::var("HOME").unwrap_or_else(|_| store.store_path().to_string_lossy().to_string());
                let picked = app
                    .dialog()
                    .file()
                    .set_title("Export session")
                    .set_directory(&home)
                    .set_file_name(&file_name)
                    .add_filter("Markdown", &["md"])
                    .blocking_save_file()
                    .and_then(|file| file.into_path().ok());
                path = picked.map(|value| value.to_string_lossy().to_string());
            }
            let Some(path) = path else {
                return Ok(json!({"ok": false, "error": "cancelled"}));
            };
            let target = PathBuf::from(&path);
            if let Some(parent) = target.parent() {
                if fs::create_dir_all(parent).is_err() {
                    return Ok(json!({"ok": false, "error": "Could not create the export folder."}));
                }
            }
            match fs::write(&target, markdown) {
                Ok(_) => Ok(json!({"ok": true, "path": path})),
                Err(error) => Ok(json!({"ok": false, "error": format!("Could not write the export: {error}")})),
            }
        }
        "workspace:session:clipboard" => {
            let Some(id) = arg_str(args, 0) else {
                return Ok(json!({"ok": false, "error": "No such session."}));
            };
            let Some(session) = store.read_sessions().into_iter().find(|session| session.id == id) else {
                return Ok(json!({"ok": false, "error": "No such session."}));
            };
            let conversation = store.read_conversation(id);
            let blocks = conversation.map(|value| value.blocks).unwrap_or_default();
            let project_name = store
                .read_projects()
                .into_iter()
                .find(|project| project.id == session.project_id)
                .map(|project| project.name);
            let markdown = render_conversation_markdown(&session, &blocks, project_name.as_deref());
            if cfg!(target_os = "macos") {
                let mut child = Command::new("pbcopy")
                    .stdin(Stdio::piped())
                    .spawn()
                    .map_err(|error| format!("Could not copy to the clipboard: {error}"))?;
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(markdown.as_bytes());
                }
                let _ = child.wait();
                Ok(json!({"ok": true, "chars": markdown.chars().count()}))
            } else {
                Ok(json!({"ok": false, "error": "Clipboard copy is only wired on macOS in this build."}))
            }
        }
        "workspace:modes:set" => {
            let (Some(root), Some(raw)) = (arg_str(args, 0).and_then(normalize_abs), arg_str(args, 1)) else {
                return Ok(json!(false));
            };
            if raw.is_empty() || raw.len() > 2000 {
                return Ok(json!(false));
            }
            let parsed: Result<Value, _> = serde_json::from_str(raw);
            let Ok(value) = parsed else { return Ok(json!(false)) };
            let valid = value.as_object().map(|object| {
                let think_ok = object.get("think").and_then(Value::as_str).map(|v| ["off", "low", "medium", "high", "max"].contains(&v)).unwrap_or(false);
                let verbose_ok = object.get("verbose").and_then(Value::as_str).map(|v| ["quiet", "standard", "verbose"].contains(&v)).unwrap_or(false);
                let permission_ok = object.get("permission").and_then(Value::as_str).map(|v| ["plan", "build", "edit", "yolo", "ask", "approve", "auto", "full"].contains(&v)).unwrap_or(false);
                let focus_ok = object.get("focus").and_then(Value::as_bool).is_some();
                think_ok && verbose_ok && permission_ok && focus_ok
            }).unwrap_or(false);
            if !valid {
                return Ok(json!(false));
            }
            let mut modes = store.read_modes();
            modes.insert(root, raw.to_string());
            Ok(json!(store.write_modes(&modes).is_ok()))
        }
        "workspace:settings:put" => {
            let Some(settings) = arg(args, 0).and_then(parse_settings) else {
                return Ok(json!(false));
            };
            Ok(json!(store.write_settings(&settings).is_ok()))
        }
        "workspace:worktree:create" => {
            let project_id = arg_str(args, 0)
                .or_else(|| arg(args, 0).and_then(|v| v.get("projectId")).and_then(Value::as_str));
            let session_id = arg_str(args, 1)
                .or_else(|| arg(args, 0).and_then(|v| v.get("sessionId")).and_then(Value::as_str));
            let (Some(project_id), Some(session_id)) = (project_id, session_id) else {
                return Ok(json!({"ok": false, "error": "Invalid worktree request."}));
            };
            let Some(project) = store.read_projects().into_iter().find(|project| project.id == project_id) else {
                return Ok(json!({"ok": false, "error": "No such project."}));
            };
            let Some(git_root) = project.git_root else {
                return Ok(json!({"ok": false, "error": "The project is not a git repository."}));
            };
            let dir = worktree_dir(&store.worktrees_root(), &project.id, session_id);
            let branch = worktree_branch(session_id);
            match create_worktree(Path::new(&git_root), &dir, &branch, &store.worktrees_root()) {
                Ok(base) => Ok(json!({
                    "ok": true,
                    "worktree": {
                        "path": dir.to_string_lossy(),
                        "branch": branch,
                        "base": base,
                        "createdAt": now_ms()
                    }
                })),
                Err(error) => Ok(json!({"ok": false, "error": error})),
            }
        }
        "workspace:worktree:review" => {
            let Some(session_id) = arg_str(args, 0) else {
                return Ok(json!({"ok": false, "error": "No such session.", "files": [], "additions": 0, "deletions": 0, "diff": ""}));
            };
            match worktree_handle(store, session_id) {
                Ok(handle) => Ok(serde_json::to_value(review_worktree(&handle)).unwrap_or(Value::Null)),
                Err(error) => Ok(json!({"ok": false, "error": error, "files": [], "additions": 0, "deletions": 0, "diff": ""})),
            }
        }
        "workspace:worktree:merge" => {
            let Some(session_id) = arg_str(args, 0) else {
                return Ok(json!({"ok": false, "error": "No such session."}));
            };
            let message = match arg(args, 1) {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() || trimmed.len() > 200 {
                        return Ok(json!({"ok": false, "error": "Invalid merge message."}));
                    }
                    Some(trimmed.to_string())
                }
                _ => return Ok(json!({"ok": false, "error": "Invalid merge message."})),
            };
            match worktree_handle(store, session_id) {
                Ok(handle) => {
                    let title = session_for(store, arg(args, 0)).map(|session| session.title).unwrap_or_else(|| "session".into());
                    let message = message.unwrap_or_else(|| format!("Merge VibeCode3 session: {title}"));
                    Ok(serde_json::to_value(merge_worktree(&handle, &message)).unwrap_or(Value::Null))
                }
                Err(error) => Ok(json!({"ok": false, "error": error})),
            }
        }
        "workspace:worktree:revert-file" => {
            let Some(session_id) = arg_str(args, 0) else {
                return Ok(json!({"ok": false, "error": "No such session."}));
            };
            let Some(relative) = arg_str(args, 1).filter(|path| !path.is_empty() && path.len() <= 1000) else {
                return Ok(json!({"ok": false, "error": "Invalid worktree file path."}));
            };
            match worktree_handle(store, session_id) {
                Ok(handle) => Ok(serde_json::to_value(revert_worktree_file(&handle, relative)).unwrap_or(Value::Null)),
                Err(error) => Ok(json!({"ok": false, "error": error})),
            }
        }
        "workspace:worktree:discard" => {
            let Some(session_id) = arg_str(args, 0) else {
                return Ok(json!({"ok": false, "error": "No such session."}));
            };
            match worktree_handle(store, session_id) {
                Ok(handle) => Ok(serde_json::to_value(discard_worktree(&handle)).unwrap_or(Value::Null)),
                Err(error) => Ok(json!({"ok": false, "error": error})),
            }
        }
        "workspace:permissions:set" => {
            let (Some(root), Some(rules_value)) = (arg_str(args, 0).and_then(normalize_abs), arg(args, 1)) else {
                return Ok(json!(false));
            };
            let Ok(rules) = serde_json::from_value::<Vec<PermissionRule>>(rules_value.clone()) else {
                return Ok(json!(false));
            };
            Ok(json!(store.set_permission_rules(&root, &rules)))
        }
        "workspace:engine:set" => {
            let (Some(root), Some(settings)) = (arg_str(args, 0).and_then(normalize_abs), arg(args, 1)) else {
                return Ok(json!(false));
            };
            if !settings.is_object() {
                return Ok(json!(false));
            }
            Ok(json!(store.set_engine_settings(&root, settings)))
        }
        "workspace:blocked:record" => {
            let Some(entry) = arg(args, 0) else { return Ok(json!(false)) };
            Ok(json!(store.record_blocked(entry)))
        }
        "workspace:blocked:clear" => Ok(json!(store.clear_blocked())),
        "workspace:browse:record" => {
            let Some(entry) = arg(args, 0) else { return Ok(json!(false)) };
            Ok(json!(store.record_browse(entry)))
        }
        "workspace:browse:clear" => {
            let Some(root) = arg_str(args, 0).and_then(normalize_abs) else {
                return Ok(json!(false));
            };
            Ok(json!(store.clear_browse(&root)))
        }
        "workspace:commands" => {
            let Some(root) = command_root(state, arg(args, 0)) else { return Ok(json!([])) };
            Ok(Value::Array(list_project_commands(&root, Some(store.store_path()))))
        }
        "workspace:files" => {
            let Some(root) = command_root(state, arg(args, 0)) else { return Ok(json!([])) };
            Ok(json!(list_project_files(&root)))
        }
        "workspace:context" => {
            let Some(root) = command_root(state, arg(args, 0)) else {
                return Ok(json!({"ok": false, "label": "@", "error": "Invalid context reference."}));
            };
            let Some(reference) = arg_str(args, 1).map(str::trim).filter(|value| !value.is_empty() && value.len() <= 400) else {
                return Ok(json!({"ok": false, "label": "@", "error": "Invalid context reference."}));
            };
            Ok(expand_context_ref(&root, reference))
        }
        "workspace:folder-context" => {
            let Some(raw_path) = arg_str(args, 0).map(str::trim).filter(|value| !value.is_empty() && value.len() <= 1200) else {
                return Ok(json!({"ok": false, "label": "@folder", "error": "Invalid folder path."}));
            };
            Ok(expand_dropped_folder(raw_path))
        }
        "workspace:pick-attachments" => {
            let Some(root) = command_root(state, arg(args, 0)) else {
                return Ok(json!([{"error": "Open a chat before attaching files."}]));
            };
            // VibeCode2's Electron dialog selected files AND folders in one
            // dialog (`openFile` + `openDirectory` + `multiSelections`).
            // Tauri's dialog cannot mix the two selection modes, so this
            // adaptation splits them while keeping every outcome reachable:
            //
            // - arg 1 may name the mode explicitly (`"files"` or `"folders"`);
            // - when it is absent — exactly what today's renderer sends — the
            //   file dialog opens first and, if it comes back empty or
            //   cancelled, a folder dialog follows, so attaching a folder stays
            //   reachable from the same Attach button with no renderer change.
            //
            // Every picked path, file or folder, runs through the same
            // `prepare_attachment` pipeline; folders expand through the
            // existing `expand_dropped_folder` branch.
            let explicit_mode = arg_str(args, 1).map(str::trim).filter(|mode| !mode.is_empty());
            if let Some(mode) = explicit_mode {
                if mode != "files" && mode != "folders" {
                    return Ok(json!([{"error": "Invalid attachment picker mode."}]));
                }
            }
            let paths: Vec<String> = if explicit_mode == Some("folders") {
                dialog_paths(
                    app.dialog().file().set_title("Attach folders"),
                    DialogKind::Folders,
                )
            } else {
                let files = dialog_paths(
                    app.dialog().file().set_title("Attach files or folders"),
                    DialogKind::Files,
                );
                if !files.is_empty() || explicit_mode == Some("files") {
                    files
                } else {
                    dialog_paths(
                        app.dialog().file().set_title("Attach folders"),
                        DialogKind::Folders,
                    )
                }
            };
            Ok(Value::Array(prepare_picked_attachments(
                paths,
                &root,
                store.store_path(),
            )))
        }
        "workspace:dropped-attachment" => {
            let Some(root) = command_root(state, arg(args, 0)) else {
                return Ok(json!({"error": "Open a chat before attaching files."}));
            };
            let Some(source) = arg(args, 1) else {
                return Ok(json!({"error": "Invalid attachment."}));
            };
            let prepared = if let Some(path) = source.as_str() {
                prepare_attachment(AttachmentSource::Path(path.to_string()), &root, store.store_path())
            } else if let Some(object) = source.as_object() {
                let name = object.get("name").and_then(Value::as_str).unwrap_or("attachment").to_string();
                let bytes = if let Some(base64) = object.get("base64").and_then(Value::as_str) {
                    base64::engine::general_purpose::STANDARD.decode(base64).unwrap_or_default()
                } else {
                    object
                        .get("bytes")
                        .and_then(Value::as_array)
                        .map(|values| values.iter().filter_map(|value| value.as_u64().map(|byte| byte as u8)).collect())
                        .unwrap_or_default()
                };
                if bytes.is_empty() {
                    json!({"error": "Invalid attachment."})
                } else {
                    prepare_attachment(AttachmentSource::Bytes { name, bytes }, &root, store.store_path())
                }
            } else {
                json!({"error": "Invalid attachment."})
            };
            Ok(prepared)
        }
        "workspace:save-attachment" => {
            let Some(root) = command_root(state, arg(args, 0)) else {
                return Ok(json!({"ok": false, "error": "No project is bound."}));
            };
            let _ = root;
            let data_url = arg_str(args, 1).unwrap_or("");
            let name = arg_str(args, 2);
            Ok(save_image_attachment(store.store_path(), data_url, name))
        }
        "workspace:doc:read" => {
            let Some(root) = command_root(state, arg(args, 0)) else {
                return Ok(json!({"ok": false, "error": "Unknown project document."}));
            };
            let Some(kind) = arg_str(args, 1) else {
                return Ok(json!({"ok": false, "error": "Unknown project document."}));
            };
            Ok(read_project_doc(&root, kind))
        }
        "workspace:doc:write" => {
            let Some(root) = command_root(state, arg(args, 0)) else {
                return Ok(json!({"ok": false, "error": "Invalid project document write."}));
            };
            let (Some(kind), Some(content)) = (arg_str(args, 1), arg_str(args, 2)) else {
                return Ok(json!({"ok": false, "error": "Invalid project document write."}));
            };
            Ok(write_project_doc(&root, kind, content))
        }
        "workspace:search" => {
            let query = arg_str(args, 0).unwrap_or("");
            Ok(Value::Array(search_conversations(store, query)))
        }
        "workspace:automations:list" => Ok(Value::Array(store.read_automations())),
        "workspace:automations:save" => {
            let Some(raw) = arg(args, 0) else {
                return Ok(json!(false));
            };
            let Some(tasks) = sanitize_automations(raw) else {
                return Ok(json!(false));
            };
            Ok(json!(store.write_automations(&tasks).is_ok()))
        }
        "workspace:automations:run-now" => {
            let Some(id) = arg_str(args, 0).map(str::trim).filter(|id| !id.is_empty()) else {
                return Ok(json!({"ok": false, "error": "Invalid automation."}));
            };
            Ok(dispatch_automation(state, app, id))
        }
        "workspace:automations:complete" => {
            let Some(payload) = arg(args, 0).and_then(Value::as_object) else {
                return Ok(json!(false));
            };
            let Some(id) = payload.get("id").and_then(Value::as_str) else {
                return Ok(json!(false));
            };
            let run_id = payload.get("runId").and_then(Value::as_str).unwrap_or("");
            let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let error = payload.get("error").and_then(Value::as_str).unwrap_or("");
            let mut tasks = store.read_automations();
            let Some(task) = tasks.iter_mut().find(|task| task.get("id").and_then(Value::as_str) == Some(id)) else {
                return Ok(json!(false));
            };
            let mut runs = task.get("runs").and_then(Value::as_array).cloned().unwrap_or_default();
            let index = if !run_id.is_empty() {
                runs.iter().position(|run| run.get("id").and_then(Value::as_str) == Some(run_id))
            } else {
                runs.iter().rposition(|run| run.get("status").and_then(Value::as_str) == Some("running"))
            };
            if let Some(index) = index {
                if let Some(run) = runs[index].as_object_mut() {
                    run.insert("finishedAt".into(), json!(now_ms()));
                    run.insert("status".into(), json!(if ok { "completed" } else { "failed" }));
                    if !ok {
                        run.insert(
                            "error".into(),
                            json!(if error.is_empty() { "Could not send the automation prompt." } else { error }),
                        );
                    }
                }
            }
            if runs.len() > 30 {
                let cut = runs.len() - 30;
                runs.drain(..cut);
            }
            task["runs"] = Value::Array(runs);
            Ok(json!(store.write_automations(&tasks).is_ok()))
        }
        "workspace:agents:list" => {
            let Some(root) = command_root(state, arg(args, 0)) else { return Ok(json!([])) };
            Ok(Value::Array(list_project_agents(&root, Some(store.store_path()))))
        }
        "workspace:agent:write" => {
            let Some(root) = command_root(state, arg(args, 0)) else {
                return Ok(json!({"ok": false, "error": "Invalid agent write."}));
            };
            let name = arg_str(args, 1).unwrap_or("");
            let Some(content) = arg_str(args, 2) else {
                return Ok(json!({"ok": false, "error": "Invalid agent write."}));
            };
            if content.is_empty() && !name.is_empty() {
                Ok(write_project_agent(&root, name, &vibe_workspace::project::default_agent_template(&name.trim().to_lowercase())))
            } else {
                Ok(write_project_agent(&root, name, content))
            }
        }
        "workspace:skill:create" => {
            let Some(root) = command_root(state, arg(args, 0)) else {
                return Ok(json!({"ok": false, "error": "Invalid skill request."}));
            };
            let Some(name) = arg_str(args, 1) else {
                return Ok(json!({"ok": false, "error": "Invalid skill request."}));
            };
            Ok(create_project_skill(&root, name, arg_str(args, 2)))
        }
        "workspace:plugins:list" => {
            let Some(root) = command_root(state, arg(args, 0)) else { return Ok(json!([])) };
            Ok(Value::Array(list_project_plugins(&root)))
        }
        "workspace:diagnostics" => {
            let Some(root) = command_root(state, arg(args, 0)) else {
                return Ok(json!({"ok": false, "command": null, "diagnostics": [], "error": "No project is bound.", "durationMs": 0}));
            };
            Ok(run_project_diagnostics(&root).await)
        }
        "workspace:computer-use:probe" => Ok(computer_use_probe()),
        "workspace:computer-use:open" => {
            let Some(path) = find_cua_driver() else {
                return Ok(json!({"ok": false, "error": "cua-driver is not installed."}));
            };
            let target = if cfg!(target_os = "macos") && Path::new("/Applications/CuaDriver.app").exists() {
                "/Applications/CuaDriver.app".to_string()
            } else {
                path
            };
            match Command::new("open").arg(&target).status() {
                Ok(status) if status.success() => Ok(json!({"ok": true})),
                Ok(_) => Ok(json!({"ok": false, "error": "Could not open CuaDriver."})),
                Err(error) => Ok(json!({"ok": false, "error": error.to_string()})),
            }
        }
        "workspace:system:fda-status" => Ok(status_to_value(&probe_full_disk_access())),
        "workspace:system:fda-open" => {
            if !cfg!(target_os = "macos") {
                return Ok(json!({"ok": false, "error": "Full Disk Access is only needed on macOS."}));
            }
            for url in [
                "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_AllFiles",
                "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles",
            ] {
                if Command::new("open").arg(url).status().map(|status| status.success()).unwrap_or(false) {
                    return Ok(json!({"ok": true}));
                }
            }
            Ok(json!({"ok": false, "error": "Could not open System Settings."}))
        }
        "workspace:app:relaunch" => {
            if let Ok(exe) = std::env::current_exe() {
                let _ = Command::new(exe).spawn();
            }
            app.exit(0);
            Ok(json!({"ok": true}))
        }
        "workspace:mcp:probe" => Ok(probe_mcp_server(arg(args, 0)).await),
        "mcp:oauth:status" => {
            // TS mcp-oauth.ts: status is a plain token-store read for
            // (server id, server url) — no engine session required.
            let coordinator = mcp_oauth_coordinator(state, arg_str(args, 2));
            Ok(mcp_oauth_status_value(&coordinator, arg_str(args, 0), arg_str(args, 1)))
        }
        "mcp:oauth:begin" => {
            // Port of the TS mcp:oauth:begin handler: discover the server's
            // OAuth metadata, arm the Authorization Code + PKCE flow on the
            // active session's coordinator, dynamically register the client
            // when the server offers it, open the authorize URL in the
            // system browser, then await the loopback callback and token
            // exchange. The TS handler kept the invoke pending for the whole
            // browser flow; this one does too, bounded by the harness's
            // 300 s callback timeout. The authorize URL is returned in the
            // reply for the renderer's records — the shell already opened
            // it, which is the only way the flow completes without a
            // renderer change.
            let server_id = arg_str(args, 0).map(str::trim).unwrap_or_default();
            let raw_url = arg_str(args, 1).map(str::trim).unwrap_or_default();
            if server_id.is_empty() || !(raw_url.starts_with("http://") || raw_url.starts_with("https://")) {
                return Ok(json!({"ok": false, "error": "MCP OAuth needs an http(s) server URL."}));
            }
            let coordinator = mcp_oauth_coordinator(state, arg_str(args, 2));
            let metadata = match discover_mcp_oauth_metadata(&state.http, raw_url).await {
                Ok(metadata) => metadata,
                Err(error) => return Ok(json!({"ok": false, "error": error})),
            };
            // The coordinator takes the OAuth endpoints statically (Swift
            // parity — no discovery below the shell); the discovered
            // endpoints are what the TS main assembled into its flow.
            let config = McpOAuthConfig {
                client_id: MCP_OAUTH_FALLBACK_CLIENT_ID.to_string(),
                authorization_url: metadata.authorization_endpoint.clone(),
                token_url: metadata.token_endpoint.clone(),
                scopes: Vec::new(),
                client_secret: None,
                callback_port: None,
            };
            let mut pending = match coordinator
                .begin_authorization(server_id, raw_url, &config)
                .await
            {
                // The harness dedups concurrent flows (Swift parity);
                // a stored, still-valid token answers ok directly.
                Ok(McpAuthorizationStart::AlreadyAuthenticated(_)) => {
                    return Ok(json!({"ok": true, "url": Value::Null, "signedIn": true}));
                }
                Ok(McpAuthorizationStart::Pending(pending)) => pending,
                Err(error) => return Ok(json!({"ok": false, "error": error.to_string()})),
            };
            // TS order: callback server up, then dynamic registration with
            // the live redirect URI, then the authorize URL carries the
            // issued client id.
            if let Some(registration_endpoint) = metadata.registration_endpoint.as_deref() {
                if let Some(client_id) =
                    register_oauth_client(&state.http, registration_endpoint, &pending.redirect_uri)
                        .await
                {
                    pending.config.client_id = client_id.clone();
                    if let Some(url) = rebuild_authorize_url_with_client(&pending.authorize_url, &client_id) {
                        pending.authorize_url = url;
                    }
                }
            }
            let authorize_url = pending.authorize_url.clone();
            if let Err(error) = open_in_browser(&authorize_url) {
                return Ok(json!({"ok": false, "error": error}));
            }
            match coordinator
                .complete_authorization(pending, OAUTH_CALLBACK_TIMEOUT_SECS)
                .await
            {
                Ok(_) => Ok(json!({"ok": true, "url": authorize_url})),
                Err(error) => Ok(json!({"ok": false, "error": error.to_string()})),
            }
        }
        // mcp:task:* — the TS src/main/mcp-tasks.ts surface, now real:
        // a task-capable MCP tool runner (stdio JSON-RPC children and
        // streamable-HTTP servers) with `tools/call` task:{ttl},
        // `tasks/get`/`tasks/result`/`tasks/cancel` polling, the
        // MAX_TASKS=30 registry and `mcp:task:update` events emitted
        // by the runner's sink (wired in lib.rs to the renderer).
        "mcp:task:start" => {
            // TS: (server, tool, args) — validation and error wording
            // live in the runner (parse_start_request), so the raw
            // invoke args pass straight through.
            let result =
                McpTaskRunner::start(&state.mcp_tasks, arg(args, 0), arg(args, 1), arg(args, 2))
                    .await;
            Ok(serde_json::to_value(result).unwrap_or(Value::Null))
        }
        "mcp:task:cancel" => Ok(json!(state.mcp_tasks.cancel(arg_str(args, 0)))),
        "mcp:task:list" => {
            Ok(serde_json::to_value(state.mcp_tasks.list()).unwrap_or(Value::Null))
        }
        "mcp:task:clear" => Ok(json!(state.mcp_tasks.clear())),
        "remote:status" => Ok(remote::ipc_status(&state.remote)),
        "remote:configure" => Ok(remote::ipc_configure(&state.remote, args)),
        "remote:reply" => Ok(remote::ipc_reply(&state.remote, args).await),
        "remote:event" => Ok(remote::ipc_event(&state.remote, args)),
        "remote:control-reply" => Ok(remote::ipc_control_reply(&state.remote, args)),
        other => Err(format!("Unsupported workspace method: {other}")),
    }
}

/// Background scheduler: every 10 seconds, check each stored automation with
/// the same `automationDue` rules the Electron main process used and dispatch
/// the due ones exactly like `workspace:automations:run-now` does.
pub async fn run_automation_scheduler(state: Arc<AppState>, app: AppHandle) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(10));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let state: &AppState = &state;
        let due_ids: Vec<String> = {
            let tasks = state.store.read_automations();
            let now = vibe_workspace::now_ms();
            tasks
                .iter()
                .filter(|task| {
                    task.get("enabled").and_then(Value::as_bool) == Some(true)
                        && automation_due(task, now)
                })
                .filter_map(|task| task.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        };
        for id in due_ids {
            let _ = dispatch_automation(state, &app, &id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loopback_mock::MockServer;
    use std::sync::{Arc, Mutex};

    #[test]
    fn picked_attachments_prepare_files_and_folders() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::write(root.join("hello.txt"), "hi there").unwrap();
        let folder = root.join("notes");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a.txt"), "note a").unwrap();
        fs::write(folder.join("b.txt"), "note b").unwrap();

        let results = prepare_picked_attachments(
            vec![
                root.join("hello.txt").to_string_lossy().to_string(),
                folder.to_string_lossy().to_string(),
            ],
            root,
            root,
        );
        assert_eq!(results.len(), 2, "results: {results:?}");
        assert_eq!(results[0]["kind"], json!("file"));
        assert_eq!(results[0]["label"], json!("hello.txt"));
        assert_eq!(results[0]["content"], json!("hi there"));
        // Folders flow through the expand_dropped_folder branch: a listing,
        // not the directory's bytes.
        assert_eq!(results[1]["kind"], json!("folder"));
        assert_eq!(results[1]["name"], json!("notes"));
        assert_eq!(results[1]["label"], json!("notes"));
        let content = results[1]["content"].as_str().expect("folder content");
        assert!(content.contains("a.txt") && content.contains("b.txt"), "content: {content}");
        assert_eq!(results[1]["detail"], json!("Folder listing"));
    }

    #[test]
    fn picked_attachments_cap_selection_with_error_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let paths: Vec<String> = (0..5)
            .map(|index| {
                let path = root.join(format!("file{index}.txt"));
                fs::write(&path, "x").unwrap();
                path.to_string_lossy().to_string()
            })
            .collect();

        let results = prepare_picked_attachments(paths, root, root);
        assert_eq!(results.len(), MAX_USER_ATTACHMENTS + 1);
        let prepared = &results[..MAX_USER_ATTACHMENTS];
        assert!(prepared
            .iter()
            .all(|result| result.get("error").is_none()));
        assert_eq!(
            results[MAX_USER_ATTACHMENTS],
            json!({"error": "Attach up to 4 items at once."})
        );
    }

    #[test]
    fn picked_attachments_empty_selection_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(prepare_picked_attachments(Vec::new(), dir.path(), dir.path()).is_empty());
    }

    // ── workspace:session:move/delete worktree honesty (audit F3) ──

    use vibe_protocol::{BackendConfig, BackendKind};
    use vibe_workspace::{WorktreeRef, WorkspaceModes};

    fn git_ok(cwd: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false)
    }

    fn assert_git(cwd: &Path, args: &[&str]) {
        assert!(git_ok(cwd, args), "git {args:?} failed in {}", cwd.display());
    }

    fn bound_git_project(store: &WorkspaceStore, repo: &Path, id: &str) -> ProjectRecord {
        fs::create_dir_all(repo).unwrap();
        assert_git(repo, &["init", "-q"]);
        assert_git(repo, &["config", "user.email", "test@example.com"]);
        assert_git(repo, &["config", "user.name", "Test"]);
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        assert_git(repo, &["add", "README.md"]);
        assert_git(repo, &["commit", "-q", "-m", "init"]);
        let record = ProjectRecord {
            id: id.into(),
            name: "repo".into(),
            root: repo.to_string_lossy().to_string(),
            git_root: Some(repo.to_string_lossy().to_string()),
            branch: None,
            isolate_by_default: true,
            created_at: 1,
            last_opened_at: 2,
        };
        store.write_projects(&[record.clone()]).unwrap();
        record
    }

    fn isolated_session(
        store: &WorkspaceStore,
        project: &ProjectRecord,
        session_id: &str,
        branch: &str,
    ) -> SessionRecord {
        let dir = worktree_dir(&store.worktrees_root(), &project.id, session_id);
        let git_root = PathBuf::from(project.git_root.clone().expect("git root"));
        let base = create_worktree(&git_root, &dir, branch, &store.worktrees_root()).expect("worktree");
        let record = SessionRecord {
            id: session_id.into(),
            title: "Isolated chat".into(),
            project_id: project.id.clone(),
            project_root: project.root.clone(),
            workdir: dir.to_string_lossy().to_string(),
            worktree: Some(WorktreeRef {
                path: dir.to_string_lossy().to_string(),
                branch: branch.into(),
                base,
                created_at: 1,
            }),
            backend: BackendConfig { kind: BackendKind::Ollama, base_url: None, api_key: None },
            model_id: None,
            modes: WorkspaceModes {
                think: "medium".into(),
                verbose: "standard".into(),
                permission: "approve".into(),
                focus: false,
            },
            created_at: 1,
            updated_at: 2,
            preview: "".into(),
            turns: 0,
            pinned: None,
            queued: None,
        };
        store.write_sessions(&[record.clone()]).unwrap();
        record
    }

    #[test]
    fn worktree_handle_and_session_put_valid_accept_legacy_vibecode2_branches() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        let project = bound_git_project(&store, &temp.path().join("repo"), "p-1");
        // A VibeCode2-imported record carries the legacy branch name.
        let record = isolated_session(&store, &project, "s-legacy", "vibecode2/s-legacy");
        assert!(worktree_handle(&store, "s-legacy").is_ok(), "legacy worktrees must stay reachable");
        assert!(
            session_put_valid(&store, &record, None),
            "legacy worktree records must be re-saveable"
        );
    }

    #[test]
    fn move_refuses_and_keeps_the_worktree_when_discard_is_impossible() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        let project = bound_git_project(&store, &temp.path().join("repo"), "p-1");
        let session = isolated_session(&store, &project, "s-move", &worktree_branch("s-move"));
        // The project record loses its git root — the checkout cannot be
        // discarded, so the move must refuse instead of orphaning it.
        store
            .write_projects(&[ProjectRecord { git_root: None, ..project.clone() }])
            .unwrap();

        let error = move_session_core(&store, "s-move", "unbound")
            .expect_err("the move must refuse when the worktree cannot be discarded");
        assert!(error.contains("worktree"), "honest error, got: {error}");
        // Nothing was orphaned: the record still points at the checkout and
        // the checkout is still on disk.
        let reloaded = store.read_sessions();
        assert_eq!(reloaded.len(), 1);
        assert!(
            reloaded[0].worktree.is_some(),
            "the record must not be rewritten to worktree: None"
        );
        assert!(Path::new(&session.worktree.as_ref().unwrap().path).exists());
    }

    #[test]
    fn move_discards_a_legacy_vibecode2_worktree_instead_of_orphaning_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        let repo = temp.path().join("repo");
        let project = bound_git_project(&store, &repo, "p-1");
        let session =
            isolated_session(&store, &project, "s-legacy-move", "vibecode2/s-legacy-move");

        let moved = move_session_core(&store, "s-legacy-move", "unbound").expect("move succeeds");
        assert!(moved.worktree.is_none());
        assert!(
            !Path::new(&session.worktree.as_ref().unwrap().path).exists(),
            "the checkout must be removed, not orphaned"
        );
        assert!(
            !git_ok(&repo, &["rev-parse", "--verify", "--quiet", "refs/heads/vibecode2/s-legacy-move"]),
            "the session branch must be deleted"
        );
    }

    #[test]
    fn delete_discards_the_worktree_before_removing_the_record() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        let repo = temp.path().join("repo");
        let project = bound_git_project(&store, &repo, "p-1");
        let session = isolated_session(&store, &project, "s-del", &worktree_branch("s-del"));

        assert!(delete_session_core(&store, "s-del"));
        assert!(store.read_sessions().is_empty());
        assert!(
            !Path::new(&session.worktree.as_ref().unwrap().path).exists(),
            "the checkout must not outlive the only record pointing at it"
        );
        assert!(
            !git_ok(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}", worktree_branch("s-del"))]),
            "the session branch must be deleted"
        );
    }

    #[test]
    fn delete_refuses_when_the_worktree_cannot_be_discarded() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        let project = bound_git_project(&store, &temp.path().join("repo"), "p-1");
        let session = isolated_session(&store, &project, "s-del2", &worktree_branch("s-del2"));
        // The project record disappears entirely (e.g. unbound elsewhere) —
        // the checkout cannot be discarded, so the delete must refuse.
        store.write_projects(&[]).unwrap();

        assert!(!delete_session_core(&store, "s-del2"));
        // The record survives — it is still the only thing pointing at the
        // checkout on disk.
        assert_eq!(store.read_sessions().len(), 1);
        assert!(Path::new(&session.worktree.as_ref().unwrap().path).exists());
    }

    #[test]
    fn move_discards_the_worktree_on_a_clean_move() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        let repo = temp.path().join("repo");
        let project = bound_git_project(&store, &repo, "p-1");
        let session = isolated_session(&store, &project, "s-clean", &worktree_branch("s-clean"));

        let moved = move_session_core(&store, "s-clean", "unbound").expect("move succeeds");
        assert!(moved.worktree.is_none());
        assert!(moved.project_id == "unbound");
        assert!(
            !Path::new(&session.worktree.as_ref().unwrap().path).exists(),
            "the checkout must be removed"
        );
        assert!(
            !git_ok(&repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}", worktree_branch("s-clean"))]),
            "the session branch must be deleted"
        );
    }

    #[test]
    fn delete_allows_a_worktree_that_was_already_discarded() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        let project = bound_git_project(&store, &temp.path().join("repo"), "p-1");
        isolated_session(&store, &project, "s-del3", &worktree_branch("s-del3"));
        // The renderer's `deleteSession` discards first and only then calls
        // `workspace:session:delete`; the shell-side cleanup must tolerate
        // the already-gone checkout and still remove the record.
        let handle = worktree_handle(&store, "s-del3").expect("handle");
        assert!(discard_worktree(&handle).ok);
        assert!(delete_session_core(&store, "s-del3"));
        assert!(store.read_sessions().is_empty());
    }

    // ── workspace:session:export path confinement (audit F5) ──

    #[test]
    fn export_paths_are_confined_to_projects_store_and_home() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        let project_root = temp.path().join("proj");
        fs::create_dir_all(&project_root).unwrap();
        store
            .write_projects(&[ProjectRecord {
                id: "p-1".into(),
                name: "proj".into(),
                root: project_root.to_string_lossy().to_string(),
                git_root: None,
                branch: None,
                isolate_by_default: false,
                created_at: 1,
                last_opened_at: 2,
            }])
            .unwrap();

        assert!(export_target_allowed(&store, &project_root.join("notes/chat.md")));
        assert!(export_target_allowed(&store, &store.store_path().join("exports/chat.md")));
        let home = std::env::var("HOME").unwrap_or_default();
        assert!(!home.is_empty(), "test needs a HOME");
        assert!(export_target_allowed(&store, &Path::new(&home).join("Documents/chat.md")));

        // Anywhere else is refused: a renderer-named absolute path is not a
        // write-anywhere primitive.
        assert!(!export_target_allowed(&store, Path::new("/var/tmp/evil-overwrite.md")));
        // A string-prefix sibling of an allowed root is not inside it:
        let sibling = project_root.parent().unwrap().join("proj-evil/chat.md");
        assert!(!export_target_allowed(&store, &sibling));
        assert!(!export_target_allowed(&store, Path::new("/Users/definitely-not-home/x.md")));
    }

    /// The full arg→fence path: a renderer-named export target is resolved
    /// through `resolve_export_target`, so a path outside the allowed roots
    /// is an explicit error — the old handler went straight from
    /// `normalize_abs` to `fs::write` and clobbered whatever it named.
    #[test]
    fn export_target_resolution_refuses_paths_outside_user_visible_roots() {
        let temp = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(temp.path().join("store"));
        let project_root = temp.path().join("proj");
        fs::create_dir_all(&project_root).unwrap();
        store
            .write_projects(&[ProjectRecord {
                id: "p-1".into(),
                name: "proj".into(),
                root: project_root.to_string_lossy().to_string(),
                git_root: None,
                branch: None,
                isolate_by_default: false,
                created_at: 1,
                last_opened_at: 2,
            }])
            .unwrap();

        // No argument → the native save dialog path (None here).
        assert_eq!(resolve_export_target(&store, None).unwrap(), None);
        assert_eq!(
            resolve_export_target(&store, Some(&Value::Null)).unwrap(),
            None
        );

        // Inside a bound project, the store, or $HOME → honored.
        let inside_project = json!(project_root.join("notes/chat.md").to_string_lossy().to_string());
        assert_eq!(
            resolve_export_target(&store, Some(&inside_project)).unwrap(),
            Some(
                project_root
                    .join("notes/chat.md")
                    .to_string_lossy()
                    .to_string()
            )
        );
        let home = std::env::var("HOME").unwrap_or_default();
        assert!(!home.is_empty(), "test needs a HOME");
        assert!(resolve_export_target(
            &store,
            Some(&json!(Path::new(&home).join("chat.md").to_string_lossy().to_string()))
        )
        .is_ok());

        // Anywhere else → refused with the reason, exactly as the arm replies.
        let outside = resolve_export_target(&store, Some(&json!("/var/tmp/evil-overwrite.md")))
            .expect_err("a path outside the allowed roots must be refused");
        assert!(outside.contains("home folder"), "got: {outside}");
        // Not absolute → refused.
        assert!(resolve_export_target(&store, Some(&json!("relative/path.md"))).is_err());
        // Not a string → refused.
        assert!(resolve_export_target(&store, Some(&json!(42))).is_err());
    }

    #[tokio::test]
    async fn oauth_metadata_discovery_direct_and_via_protected_resource() {
        let server = MockServer::spawn(Arc::new(|method, path, _body| {
            if path == "/.well-known/oauth-authorization-server" {
                return Some((
                    200,
                    json!({
                        "authorization_endpoint": "https://auth.example/authorize",
                        "token_endpoint": "https://auth.example/token"
                    })
                    .to_string(),
                ));
            }
            let _ = method;
            None
        }));
        let client = reqwest::Client::new();
        let metadata = discover_mcp_oauth_metadata(&client, &server.origin())
            .await
            .expect("direct discovery");
        assert_eq!(metadata.authorization_endpoint, "https://auth.example/authorize");
        assert_eq!(metadata.token_endpoint, "https://auth.example/token");
        assert!(metadata.registration_endpoint.is_none());

        // Indirect: no authorization-server doc at the origin, but the
        // protected-resource doc names one. The server's own origin is only
        // known after spawn, so the handler reads it from a shared slot.
        let server_origin = Arc::new(Mutex::new(String::new()));
        let origin_slot = Arc::clone(&server_origin);
        let server = MockServer::spawn(Arc::new(move |_method, path, _body| match path {
            "/.well-known/oauth-authorization-server" => Some((404, String::new())),
            "/.well-known/oauth-protected-resource" => Some((
                200,
                json!({"authorization_servers": [origin_slot.lock().unwrap().clone()]}).to_string(),
            )),
            "/as/.well-known/oauth-authorization-server" => Some((
                200,
                json!({
                    "authorization_endpoint": "https://auth.example/authorize",
                    "token_endpoint": "https://auth.example/token",
                    "registration_endpoint": "https://auth.example/register"
                })
                .to_string(),
            )),
            _ => None,
        }));
        *server_origin.lock().unwrap() = format!("{}/as", server.origin());
        let metadata = discover_mcp_oauth_metadata(&client, &server.origin())
            .await
            .expect("indirect discovery");
        assert_eq!(metadata.authorization_endpoint, "https://auth.example/authorize");
        assert_eq!(metadata.token_endpoint, "https://auth.example/token");
        assert_eq!(metadata.registration_endpoint.as_deref(), Some("https://auth.example/register"));
    }

    #[tokio::test]
    async fn oauth_metadata_discovery_errors_match_ts_wording() {
        // No metadata anywhere: the TS error line.
        let server = MockServer::spawn(Arc::new(|_method, _path, _body| None));
        let client = reqwest::Client::new();
        let error = discover_mcp_oauth_metadata(&client, &server.origin())
            .await
            .expect_err("unreachable server");
        assert_eq!(error, "Could not discover OAuth metadata for this MCP server.");

        // Metadata exists but lacks the endpoints.
        let server = MockServer::spawn(Arc::new(|_method, _path, _body| {
            Some((200, json!({"authorization_endpoint": "https://auth.example/authorize"}).to_string()))
        }));
        let error = discover_mcp_oauth_metadata(&client, &server.origin())
            .await
            .expect_err("incomplete metadata");
        assert_eq!(error, "OAuth metadata is missing authorization/token endpoints.");

        // A non-http(s) input never reaches the network.
        let error = discover_mcp_oauth_metadata(&client, "ftp://example")
            .await
            .expect_err("invalid url");
        assert_eq!(error, "MCP OAuth needs an http(s) server URL.");
    }

    #[tokio::test]
    async fn oauth_registration_posts_the_ts_client_body() {
        let seen_bodies: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies = Arc::clone(&seen_bodies);
        let server = MockServer::spawn(Arc::new(move |method, path, body| {
            if method == "POST" && path == "/register" {
                let mut seen = bodies.lock().unwrap();
                seen.push((path.to_string(), body.to_string()));
                return Some((200, json!({"client_id": "issued-7"}).to_string()));
            }
            None
        }));
        let client = reqwest::Client::new();
        let redirect_uri = "http://127.0.0.1:49152/callback";
        let issued = register_oauth_client(
            &client,
            &format!("{}/register", server.origin()),
            redirect_uri,
        )
        .await;
        assert_eq!(issued.as_deref(), Some("issued-7"));
        let seen = seen_bodies.lock().unwrap();
        let posted: Value = serde_json::from_str(&seen[0].1).expect("registration body is JSON");
        // The TS registration body, verbatim.
        assert_eq!(
            posted,
            json!({
                "client_name": "VibeCode2",
                "redirect_uris": [redirect_uri],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none"
            })
        );
    }

    #[tokio::test]
    async fn oauth_registration_failure_falls_back_to_none() {
        let server = MockServer::spawn(Arc::new(|_method, _path, _body| Some((500, String::new()))));
        let client = reqwest::Client::new();
        assert!(
            register_oauth_client(&client, &format!("{}/register", server.origin()), "http://127.0.0.1:1/callback")
                .await
                .is_none()
        );
    }

    #[test]
    fn authorize_url_client_id_swap() {
        let url = "https://auth.example/authorize?response_type=code&client_id=vibecode2&redirect_uri=http%3A%2F%2F127.0.0.1%3A49152%2Fcallback&state=st&code_challenge=ch&code_challenge_method=S256";
        let swapped = rebuild_authorize_url_with_client(url, "issued-7").expect("rebuild");
        let parsed = reqwest::Url::parse(&swapped).expect("valid url");
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs,
            vec![
                ("response_type".into(), "code".into()),
                ("client_id".into(), "issued-7".into()),
                ("redirect_uri".into(), "http://127.0.0.1:49152/callback".into()),
                ("state".into(), "st".into()),
                ("code_challenge".into(), "ch".into()),
                ("code_challenge_method".into(), "S256".into()),
            ]
        );
    }

    #[test]
    fn oauth_status_reads_the_token_store_like_the_ts_handler() {
        let dir = tempfile::tempdir().expect("tempdir");
        let coordinator = McpOAuthCoordinator::new(dir.path().join("mcp_credentials.json"));
        // Signed out with no stored credential.
        let signed_out = mcp_oauth_status_value(&coordinator, Some("server"), Some("https://server.example/mcp"));
        assert_eq!(signed_out["signedIn"], json!(false));
        assert_eq!(signed_out["expiresAt"], Value::Null);
        assert_eq!(signed_out["canRefresh"], json!(false));

        // Store a credential the way the coordinator's token exchange does.
        let key = McpOAuthCoordinator::token_key("server", "https://server.example/mcp");
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or_default()
            + 3600.0;
        coordinator
            .token_store()
            .save(
                &key,
                &vibe_harness::mcp_oauth::McpOAuthCredential::new(
                    "vibecode2",
                    "token-1",
                    Some("refresh-1".into()),
                    vec![],
                    Some(expires_at),
                ),
            )
            .expect("save credential");
        let signed_in = mcp_oauth_status_value(&coordinator, Some("server"), Some("https://server.example/mcp"));
        assert_eq!(signed_in["signedIn"], json!(true));
        assert_eq!(signed_in["canRefresh"], json!(true));
        let expires_ms = signed_in["expiresAt"].as_u64().expect("expiresAt ms");
        assert!((expires_ms as f64 - expires_at * 1000.0).abs() < 5.0, "seconds → ms");

        // An empty id (the TS `key('', url)` lookup) reports signed out.
        let empty = mcp_oauth_status_value(&coordinator, Some(""), None);
        assert_eq!(empty["signedIn"], json!(false));
    }

    // ── workspace:mcp:probe (Settings → MCP "Test" button) ──

    /// Minimal stdio MCP server for the probe: initialize handshake plus a
    /// tools/list that includes one task-capable tool (`execution.taskSupport`),
    /// mirroring the fake server in tests/mcp-probe.test.ts.
    const PROBE_MOCK_SERVER_PY: &str = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj))
    sys.stdout.write("\n")
    sys.stdout.flush()

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    if msg.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "serverInfo": {"name": "mock", "version": "1"}}})
    elif msg.get("method") == "tools/list":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"tools": [
            {"name": "alpha", "execution": {"taskSupport": "threaded"}},
            {"name": "beta"},
        ]}})
"#;

    #[tokio::test]
    async fn mcp_probe_connects_and_lists_stdio_tools() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("mock_mcp_server.py");
        fs::write(&script, PROBE_MOCK_SERVER_PY).unwrap();
        let result = probe_mcp_server(Some(&json!({
            "id": "mock", "transport": "stdio", "enabled": true,
            "command": "python3",
            "args": [script.to_string_lossy()],
        })))
        .await;
        assert_eq!(result["ok"], json!(true), "result: {result}");
        assert_eq!(result["serverId"], json!("mock"));
        assert_eq!(result["tools"], json!(["alpha", "beta"]));
        assert_eq!(result["taskTools"], json!(["alpha"]));
        assert!(result.get("durationMs").is_some());
    }

    #[tokio::test]
    async fn mcp_probe_is_stdio_only() {
        let result = probe_mcp_server(Some(&json!({
            "id": "remote", "transport": "http", "enabled": true,
            "url": "https://server.example/mcp"
        })))
        .await;
        assert_eq!(result["ok"], json!(false));
        assert_eq!(result["serverId"], json!("remote"));
        assert!(result["error"].as_str().unwrap().contains("stdio"));
    }

    #[tokio::test]
    async fn mcp_probe_needs_a_command() {
        let result = probe_mcp_server(Some(&json!({
            "id": "empty", "transport": "stdio", "enabled": true
        })))
        .await;
        assert_eq!(result["ok"], json!(false));
        assert_eq!(result["error"], json!("No command configured."));
    }

    #[tokio::test]
    async fn mcp_probe_reports_missing_executable() {
        let result = probe_mcp_server(Some(&json!({
            "id": "ghost", "transport": "stdio", "enabled": true,
            "command": "vibecode-probe-no-such-command"
        })))
        .await;
        assert_eq!(result["ok"], json!(false));
        assert!(result["error"]
            .as_str()
            .unwrap()
            .contains("vibecode-probe-no-such-command"));
    }

    #[tokio::test]
    async fn mcp_probe_reports_a_server_that_exits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("exit.py");
        fs::write(&script, "import sys\nsys.exit(3)\n").unwrap();
        let result = probe_mcp_server(Some(&json!({
            "id": "dying", "transport": "stdio", "enabled": true,
            "command": "python3",
            "args": [script.to_string_lossy()],
        })))
        .await;
        assert_eq!(result["ok"], json!(false), "result: {result}");
        let error = result["error"].as_str().unwrap();
        assert!(
            error.contains("exited") || error.contains("not connected") || error.contains("answer in time"),
            "error: {error}"
        );
    }

    // ── F11: automation dispatch must not phantom-run ──

    fn seed_automation_store(store: &WorkspaceStore) {
        let record = SessionRecord {
            id: "s-1".into(),
            title: "Chat".into(),
            project_id: "p-1".into(),
            project_root: "/tmp/proj".into(),
            workdir: "/tmp/proj".into(),
            worktree: None,
            backend: BackendConfig { kind: BackendKind::Ollama, base_url: None, api_key: None },
            model_id: None,
            modes: WorkspaceModes {
                think: "medium".into(),
                verbose: "standard".into(),
                permission: "approve".into(),
                focus: false,
            },
            created_at: 1,
            updated_at: 2,
            preview: "".into(),
            turns: 0,
            pinned: None,
            queued: None,
        };
        store.write_sessions(&[record]).unwrap();
        store
            .write_automations(&[json!({
                "id": "a-1",
                "sessionId": "s-1",
                "runs": [],
                "lastRunAt": 111,
            })])
            .unwrap();
    }

    #[test]
    fn dispatch_with_no_window_records_no_phantom_run() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        seed_automation_store(&store);
        let mut emitted = 0;
        let result = dispatch_automation_inner(&store, "a-1", false, &mut |_| {
            emitted += 1;
            Ok(())
        });
        assert_eq!(result["ok"], json!(false), "no window means no dispatch: {result}");
        assert_eq!(emitted, 0, "nothing may be emitted when the window is gone");
        let tasks = store.read_automations();
        assert_eq!(tasks[0]["lastRunAt"], json!(111), "lastRunAt must not advance");
        assert_eq!(
            tasks[0]["runs"],
            json!([]),
            "no 'running' row may be recorded for a prompt nobody received"
        );
    }

    #[test]
    fn dispatch_rolls_back_the_run_when_delivery_fails() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        seed_automation_store(&store);
        let result = dispatch_automation_inner(&store, "a-1", true, &mut |_| {
            Err("event bus unavailable".to_string())
        });
        assert_eq!(result["ok"], json!(false), "failed delivery must report failure: {result}");
        let tasks = store.read_automations();
        assert_eq!(tasks[0]["lastRunAt"], json!(111), "rollback must restore lastRunAt");
        assert_eq!(tasks[0]["runs"], json!([]), "rollback must remove the phantom run");
    }

    #[test]
    fn dispatch_records_a_run_only_after_successful_delivery() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = WorkspaceStore::new(temp.path().join("store"));
        seed_automation_store(&store);
        let mut seen: Vec<Value> = Vec::new();
        let result = dispatch_automation_inner(&store, "a-1", true, &mut |payload| {
            seen.push(payload.clone());
            Ok(())
        });
        assert_eq!(result["ok"], json!(true), "delivery must succeed: {result}");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["sessionId"], json!("s-1"));
        assert_eq!(seen[0]["runId"], result["runId"]);
        let tasks = store.read_automations();
        assert!(tasks[0]["lastRunAt"].as_i64().unwrap() > 111);
        let runs = tasks[0]["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["status"], json!("running"));
        assert_eq!(runs[0]["id"], result["runId"]);
    }
}
