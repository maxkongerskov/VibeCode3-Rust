//! Workspace IPC for the Tauri shell. Replaces `src/main/workspace-ipc.ts` and
//! the Electron-only modules it called. Paths and ids are validated here; git
//! operations only touch a session's own worktree under the store's worktrees
//! root.

use std::fs;
use std::io::Write;
use std::sync::Arc;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use base64::Engine;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tauri_plugin_dialog::DialogExt;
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
    create_worktree, discard_worktree, inspect_project, merge_worktree, review_worktree,
    revert_worktree_file, worktree_branch, worktree_dir, WorktreeHandle,
};

use crate::state::AppState;

fn arg<'a>(args: &'a [Value], index: usize) -> Option<&'a Value> {
    args.get(index)
}

fn arg_str<'a>(args: &'a [Value], index: usize) -> Option<&'a str> {
    arg(args, index).and_then(Value::as_str)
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
    if actual != expected || worktree.branch != worktree_branch(&session.id) {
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
        if worktree.branch != worktree_branch(&record.id) {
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
    let store = &state.store;
    let mut tasks = store.read_automations();
    let Some(index) = tasks.iter().position(|task| task.get("id").and_then(Value::as_str) == Some(id)) else {
        return json!({"ok": false, "error": "No such automation."});
    };
    let task = tasks[index].clone();
    let Some(target) = automation_target(store, &task) else {
        return json!({"ok": false, "error": "Target chat or project is no longer available."});
    };
    let run_id = format!("run-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let now = now_ms();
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
    let _ = app.emit(
        "workspace:automation:due",
        json!({"automation": next, "runId": run_id, "sessionId": target.id}),
    );
    json!({"ok": true, "runId": run_id})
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
            let sessions = store.read_sessions();
            let Some(existing) = sessions.iter().find(|session| session.id == session_id).cloned() else {
                return Ok(json!({"ok": false, "error": "No such chat."}));
            };
            if existing.project_id == project_id {
                return Ok(json!({"ok": true, "session": existing}));
            }
            let (project_root, workdir) = if project_id == "unbound" {
                let root = store.store_path().join("scratch").join(session_id);
                let _ = fs::create_dir_all(&root);
                let value = root.to_string_lossy().to_string();
                (value.clone(), value)
            } else {
                let Some(project) = store.read_projects().into_iter().find(|project| project.id == project_id) else {
                    return Ok(json!({"ok": false, "error": "That project folder is no longer bound."}));
                };
                (project.root.clone(), project.root.clone())
            };
            if let Some(worktree) = existing.worktree.as_ref() {
                if let Some(old_project) = store.read_projects().into_iter().find(|project| project.id == existing.project_id) {
                    if let Some(git_root) = old_project.git_root {
                        let old_dir = worktree_dir(&store.worktrees_root(), &old_project.id, &existing.id);
                        if normalize_abs(&worktree.path) == normalize_abs(&old_dir.to_string_lossy())
                            && worktree.branch == worktree_branch(&existing.id)
                        {
                            let handle = WorktreeHandle {
                                git_root: PathBuf::from(git_root),
                                dir: old_dir,
                                branch: worktree.branch.clone(),
                                worktrees_root: store.worktrees_root(),
                                base: worktree.base.clone(),
                            };
                            let _ = discard_worktree(&handle);
                        }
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
            if store.write_sessions(&next_sessions).is_err() {
                return Ok(json!({"ok": false, "error": "Could not save the moved chat."}));
            }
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
            Ok(json!({"ok": true, "session": next}))
        }
        "workspace:session:delete" => {
            let Some(id) = arg_str(args, 0) else { return Ok(json!(false)) };
            let record = store.read_sessions().into_iter().find(|session| session.id == id);
            let sessions: Vec<SessionRecord> = store
                .read_sessions()
                .into_iter()
                .filter(|session| session.id != id)
                .collect();
            if store.write_sessions(&sessions).is_err() {
                return Ok(json!(false));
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
            Ok(json!(true))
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
            let mut path = match arg(args, 1) {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) => match normalize_abs(raw) {
                    Some(path) => Some(path),
                    None => return Ok(json!({"ok": false, "error": "Export path must be absolute."})),
                },
                _ => return Ok(json!({"ok": false, "error": "Export path must be absolute."})),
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
            let picked = app
                .dialog()
                .file()
                .set_title("Attach files or folders")
                .blocking_pick_files();
            let Some(paths) = picked else { return Ok(json!([])) };
            let mut results = Vec::new();
            for file in paths.into_iter().take(4) {
                let Ok(path) = file.into_path() else { continue };
                results.push(prepare_attachment(
                    AttachmentSource::Path(path.to_string_lossy().to_string()),
                    &root,
                    store.store_path(),
                ));
            }
            Ok(Value::Array(results))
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
        "workspace:mcp:probe" => {
            let server_id = arg(args, 0).and_then(|server| server.get("id")).and_then(Value::as_str).unwrap_or("");
            Ok(json!({
                "ok": false,
                "serverId": server_id,
                "tools": [],
                "error": "MCP servers are not yet available in the Rust harness port.",
                "durationMs": 0
            }))
        }
        "mcp:oauth:status" => Ok(json!({"signedIn": false, "expiresAt": null})),
        "mcp:oauth:begin" => Ok(json!({"ok": false, "error": "MCP OAuth is not yet available in the Rust harness port."})),
        "mcp:task:start" => Ok(json!({"ok": false, "error": "MCP tasks are not yet available in the Rust harness port."})),
        "mcp:task:cancel" => Ok(json!(false)),
        "mcp:task:list" => Ok(json!([])),
        "mcp:task:clear" => Ok(json!(true)),
        "remote:status" => Ok(json!({
            "enabled": false,
            "running": false,
            "url": null,
            "tokenPreview": null,
            "hasTelegramToken": false,
            "telegramChatId": null,
            "hasDiscordToken": false,
            "discordChannelId": null,
            "hasSlackToken": false,
            "slackChannelId": null,
            "lastError": "Remote control is not yet available in the Rust harness port."
        })),
        "remote:configure" => Ok(json!({
            "enabled": false,
            "running": false,
            "url": null,
            "tokenPreview": null,
            "hasTelegramToken": false,
            "telegramChatId": null,
            "hasDiscordToken": false,
            "discordChannelId": null,
            "hasSlackToken": false,
            "slackChannelId": null,
            "lastError": "Remote control is not yet available in the Rust harness port."
        })),
        "remote:reply" | "remote:event" | "remote:control-reply" => Ok(json!(false)),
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
