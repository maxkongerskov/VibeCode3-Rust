//! Engine IPC for the Tauri shell: an in-process replacement for
//! `src/main/engine-ipc.ts` + `EngineSessionPool` + the Swift sidecar.
//!
//! Each chat key owns one `HarnessSession`; events are broadcast to the
//! webview on `engine:event` as `{ chatKey, message }`. No child process,
//! NDJSON pipe or Swift binary is involved.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use vibe_harness::backend::{is_cloud_backend_kind, validate_backend_url};
use vibe_harness::engine::{thinking_supported, EngineError, EventSink, HarnessSession, SessionOptions};
use vibe_protocol::{
    ApprovalDecision, BackendConfig, BackendKind, EngineSettings, EventMessage, ExecutionMode,
    ModelSpec, PatchDecision, PermissionRule, ThinkingEffort,
};
use vibe_workspace::prepare_worktree_dependencies;

use crate::models::probe_models;
use crate::state::AppState;

pub const DEFAULT_CHAT_KEY: &str = "default";

pub struct TauriEventSink {
    pub app: AppHandle,
    pub chat_key: String,
}

impl EventSink for TauriEventSink {
    fn emit(&self, event: EventMessage) {
        emit_engine_event(&self.app, &self.chat_key, event);
    }
}

pub fn emit_engine_event(app: &AppHandle, chat_key: &str, event: EventMessage) {
    // W8: a serialization failure must not silently degrade the event to
    // `Null` (the audit's evidence loss), and an emit failure must be
    // visible — both are logged instead of swallowed.
    let Ok(value) = serde_json::to_value(&event) else {
        eprintln!("engine:event serialization failed for chat {chat_key} — event dropped");
        return;
    };
    if let Err(error) = app.emit(
        "engine:event",
        json!({
            "chatKey": chat_key,
            "message": value
        }),
    ) {
        eprintln!("engine:event emit failed for chat {chat_key}: {error}");
    }
}

fn emit_exit(app: &AppHandle, chat_key: &str, reason: &str) {
    let _ = app.emit(
        "engine:exit",
        json!({
            "chatKey": chat_key,
            "code": Value::Null,
            "signal": Value::Null,
            "reason": reason
        }),
    );
}

fn error_result(code: &str, message: impl Into<String>) -> Value {
    json!({"ok": false, "code": code, "message": message.into()})
}

fn cloud_disabled(settings: &vibe_workspace::AppSettings, kind: BackendKind) -> bool {
    is_cloud_backend_kind(kind) && !settings.allow_cloud_providers
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartInput {
    session_id: String,
    project_root: String,
    backend: BackendConfig,
    model: ModelSpec,
    permission: ExecutionMode,
    #[serde(default)]
    sandbox: Option<bool>,
    #[serde(default)]
    effort: Option<ThinkingEffort>,
    #[serde(default)]
    rules: Option<Vec<PermissionRule>>,
    #[serde(default)]
    engine: Option<EngineSettings>,
    #[serde(default)]
    history: Option<String>,
    #[serde(default)]
    main_checkout: Option<String>,
    #[serde(default)]
    chat_key: Option<String>,
}

fn sanitize_start(raw: &Value) -> Option<StartInput> {
    let object = raw.as_object()?;
    let session_id = object.get("sessionId")?.as_str()?.trim();
    if session_id.is_empty() || session_id.len() > 120 {
        return None;
    }
    let project_root = object.get("projectRoot")?.as_str()?.trim();
    if !project_root.starts_with('/') || project_root.len() > 1000 {
        return None;
    }
    let mut input: StartInput = serde_json::from_value(raw.clone()).ok()?;
    // Keys are owned by main, never accepted from the renderer payload.
    input.backend.api_key = None;
    if input.model.id.trim().is_empty() {
        return None;
    }
    if let Some(main) = input.main_checkout.as_ref() {
        if !main.trim().starts_with('/') {
            return None;
        }
    }
    if let Some(chat_key) = input.chat_key.as_ref() {
        if chat_key.is_empty() || chat_key.len() > 200 {
            return None;
        }
    }
    Some(input)
}

fn settings_or_default(engine: Option<EngineSettings>) -> EngineSettings {
    engine.unwrap_or(EngineSettings {
        tools: None,
        hooks: None,
        skills: None,
        mcp: None,
        memory: None,
        browser: None,
        computer_use: None,
    })
}

pub async fn engine_probe(state: &AppState, args: &[Value]) -> Value {
    let raw = args.first().cloned().unwrap_or(Value::Null);
    let record = raw.as_object();
    let base_url = if let Some(text) = raw.as_str() {
        text.to_string()
    } else {
        record
            .and_then(|object| object.get("baseURL"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    if base_url.is_empty() || base_url.len() > 400 {
        return json!({
            "ok": false,
            "baseURL": "",
            "models": [],
            "latencyMs": 0,
            "probedAt": vibe_workspace::now_ms(),
            "error": "Base URL must be an http(s) URL"
        });
    }
    let kind = record
        .and_then(|object| object.get("kind"))
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_value::<BackendKind>(json!(text)).ok());
    if let Some(kind) = kind {
        let settings = state.store.read_settings();
        if cloud_disabled(&settings, kind) {
            return json!({
                "ok": false,
                "baseURL": base_url,
                "models": [],
                "latencyMs": 0,
                "probedAt": vibe_workspace::now_ms(),
                "error": "Cloud providers are disabled in Settings"
            });
        }
    }
    let api_key = kind.and_then(|kind| state.store.api_key(kind));
    probe_models(&state.http, &base_url, kind, api_key.as_deref()).await
}

pub async fn engine_start(state: &AppState, app: &AppHandle, args: &[Value]) -> Value {
    let Some(raw) = args.first() else {
        return error_result("bad_request", "invalid session.start input");
    };
    let Some(input) = sanitize_start(raw) else {
        return error_result("bad_request", "invalid session.start input");
    };
    let settings = state.store.read_settings();
    if cloud_disabled(&settings, input.backend.kind) {
        return error_result("unsupported_backend", "Cloud providers are disabled in Settings");
    }
    if let Some(raw_url) = input.backend.base_url.as_deref().filter(|url| !url.trim().is_empty()) {
        if let Err(reason) = validate_backend_url(raw_url, Some(input.backend.kind)) {
            return error_result("bad_request", reason);
        }
    } else if input.backend.kind == BackendKind::Custom {
        return error_result("bad_request", "Custom backend needs a base URL");
    }
    if let Some(main_checkout) = input.main_checkout.as_deref() {
        let main = PathBuf::from(main_checkout);
        let workspace = PathBuf::from(&input.project_root);
        if main != workspace {
            prepare_worktree_dependencies(&main, &workspace);
        }
    }
    let chat_key = input.chat_key.clone().unwrap_or_else(|| DEFAULT_CHAT_KEY.to_string());
    let mut backend = input.backend.clone();
    backend.api_key = state.store.api_key(backend.kind);
    let sandbox = input.sandbox.unwrap_or(settings.sandbox);
    let sink = Arc::new(TauriEventSink {
        app: app.clone(),
        chat_key: chat_key.clone(),
    });
    let session = HarnessSession::new(SessionOptions {
        session_id: input.session_id.clone(),
        project_root: PathBuf::from(&input.project_root),
        main_checkout: input.main_checkout.as_ref().map(PathBuf::from),
        backend,
        model: input.model.clone(),
        permission: input.permission,
        effort: input.effort,
        rules: input.rules.clone().unwrap_or_default(),
        engine: settings_or_default(input.engine.clone()),
        history: input.history.clone(),
        store_dir: state.store.store_path().to_path_buf(),
        sandbox,
        sink: sink.clone(),
        client: Some(state.http.clone()),
    });
    let session = match session {
        Ok(session) => session,
        Err(error) => return error_result(error.code(), error.message()),
    };

    let resumable_turn_id = session.resumable_turn_id();
    let thinking_supported = thinking_supported(&input.model);
    let mut pool = match state.pool.lock() {
        Ok(pool) => pool,
        Err(_) => return error_result("internal", "engine pool is unavailable"),
    };
    if let Some(old) = pool.sessions.remove(&chat_key) {
        old.close();
        // The replaced chat's browser driver is bound to the old session's
        // desk/sink — shut its window down so the fresh session gets a
        // fresh driver (and the label does not collide).
        state.browser_drivers.remove(&chat_key);
        pool.backends.remove(&chat_key);
        pool.last_used.remove(&chat_key);
    }
    // Bounded LRU: evict the least-recently-used idle chat before exceeding the
    // session cap. Busy chats are never evicted — busy means an active
    // turn, a running background job, or an open interaction row (Audit
    // F13); a chat whose rows have all settled is evictable again.
    while pool.sessions.len() >= pool.max_sessions {
        let victim = pool
            .sessions
            .iter()
            .filter(|(key, session)| key.as_str() != chat_key && !session.is_busy_for_eviction())
            .min_by_key(|(key, _)| pool.last_used.get(*key).copied().unwrap_or(0))
            .map(|(key, _)| key.clone());
        let Some(victim) = victim else { break };
        if let Some(old) = pool.sessions.remove(&victim) {
            old.close();
        }
        state.browser_drivers.remove(&victim);
        pool.backends.remove(&victim);
        pool.last_used.remove(&victim);
        drop(pool);
        emit_exit(app, &victim, "Idle session released");
        pool = match state.pool.lock() {
            Ok(pool) => pool,
            Err(_) => return error_result("internal", "engine pool is unavailable"),
        };
    }
    pool.touch(&chat_key);
    let session_for_driver = Arc::clone(&session);
    pool.sessions.insert(chat_key.clone(), session);
    pool.backends.insert(chat_key.clone(), input.backend.kind);
    drop(pool);
    // Install the host browser driver when the project's browsing switch
    // is on (Swift `syncBrowserDriver` on session start): the harness
    // fails every browser tool closed until this is injected.
    let engine_settings = settings_or_default(input.engine.clone());
    let visit_journal = Some(
        state
            .store
            .store_path()
            .join("engine")
            .join(format!("browser-visits-{}.jsonl", session_for_driver.id())),
    );
    crate::browser::sync_session_driver(
        app,
        &state.browser_drivers,
        &session_for_driver,
        &chat_key,
        engine_settings.browser.as_ref(),
        visit_journal,
    );
    let mut reply = json!({
        "ok": true,
        "sessionId": input.session_id,
        "thinkingSupported": thinking_supported
    });
    if let Some(turn_id) = resumable_turn_id {
        reply["resumableTurnId"] = json!(turn_id);
    }
    reply
}

pub fn engine_set_key(state: &AppState, args: &[Value]) -> Value {
    let Some(kind) = args
        .first()
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_value::<BackendKind>(json!(text)).ok())
    else {
        return json!(false);
    };
    let key = match args.get(1) {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.as_str()),
        _ => return json!(false),
    };
    json!(state.store.set_api_key(kind, key))
}

pub fn engine_key_kinds(state: &AppState) -> Value {
    let kinds: Vec<Value> = state
        .store
        .api_key_kinds()
        .into_iter()
        .filter_map(|kind| serde_json::to_value(kind).ok())
        .collect();
    Value::Array(kinds)
}

fn parse_field<T: serde::de::DeserializeOwned>(raw: &Value, key: &str) -> Option<T> {
    serde_json::from_value(raw.get(key)?.clone()).ok()
}

pub async fn engine_command(state: &AppState, app: &AppHandle, args: &[Value]) -> Value {
    let Some(raw) = args.first().cloned() else {
        return error_result("bad_request", "invalid engine command");
    };
    let Some(object) = raw.as_object() else {
        return error_result("bad_request", "invalid engine command");
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return error_result("bad_request", "invalid engine command");
    };
    let chat_key = object
        .get("chatKey")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty() && key.len() <= 200)
        .unwrap_or(DEFAULT_CHAT_KEY)
        .to_string();

    // `close` has no session requirement: closing an already-closed chat is a no-op success.
    if kind == "close" {
        if let Ok(mut pool) = state.pool.lock() {
            if let Some(session) = pool.sessions.remove(&chat_key) {
                session.close();
            }
            pool.backends.remove(&chat_key);
            pool.last_used.remove(&chat_key);
        }
        state.browser_drivers.remove(&chat_key);
        return json!({"ok": true});
    }

    let session = match state.pool.lock() {
        Ok(pool) => pool.sessions.get(&chat_key).cloned(),
        Err(_) => return error_result("internal", "engine pool is unavailable"),
    };
    let Some(session) = session else {
        return error_result("transport", "No session is open");
    };
    if let Ok(mut pool) = state.pool.lock() {
        pool.touch(&chat_key);
    }
    let settings = state.store.read_settings();
    if matches!(
        kind,
        "user.message" | "user.steer" | "turn.resume" | "context.compact"
    ) {
        let active_kind = state
            .pool
            .lock()
            .ok()
            .and_then(|pool| pool.backends.get(&chat_key).copied());
        if let Some(active_kind) = active_kind {
            if cloud_disabled(&settings, active_kind) {
                return error_result("unsupported_backend", "Cloud providers are disabled in Settings");
            }
        }
    }

    match kind {
        "user.message" => {
            let Some(text) = object.get("text").and_then(Value::as_str) else {
                return error_result("bad_request", "user.message needs text");
            };
            let display_text = object.get("displayText").and_then(Value::as_str).map(str::to_string);
            let images = object
                .get("images")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>());
            let attachments: Option<Vec<vibe_protocol::UserAttachment>> = object
                .get("attachments")
                .and_then(|value| serde_json::from_value(value.clone()).ok());
            match session.start_turn(text.to_string(), display_text, images, attachments) {
                Ok(turn_id) => json!({"ok": true, "turnId": turn_id}),
                Err(error) => error_result(error.code(), error.message()),
            }
        }
        "user.steer" => {
            let text = object.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            match session.steer(text) {
                Ok(_) => json!({"ok": true}),
                Err(error) => error_result(error.code(), error.message()),
            }
        }
        "mode.set" => {
            let permission: Option<ExecutionMode> = parse_field(&raw, "permission");
            let effort: Option<ThinkingEffort> = parse_field(&raw, "effort");
            if permission.is_none() && effort.is_none() {
                return error_result("bad_request", "mode.set needs permission, effort, or both");
            }
            match session.set_mode(permission, effort) {
                Ok(_) => json!({"ok": true}),
                Err(error) => error_result(error.code(), error.message()),
            }
        }
        "model.set" => {
            let model: Option<ModelSpec> = parse_field(&raw, "model");
            let backend: Option<BackendConfig> = parse_field(&raw, "backend");
            if model.is_none() && backend.is_none() {
                return error_result("bad_request", "model.set needs model, backend, or both");
            }
            if let Some(backend) = backend.as_ref() {
                if cloud_disabled(&settings, backend.kind) {
                    return error_result("unsupported_backend", "Cloud providers are disabled in Settings");
                }
            }
            let active_kind = state
                .pool
                .lock()
                .ok()
                .and_then(|pool| pool.backends.get(&chat_key).copied());
            if let Some(active_kind) = active_kind {
                if cloud_disabled(&settings, active_kind) && backend.is_none() {
                    return error_result("unsupported_backend", "Cloud providers are disabled in Settings");
                }
            }
            let mut backend = backend;
            if let Some(value) = backend.as_mut() {
                if value.base_url.as_deref().map(|url| !url.trim().is_empty()).unwrap_or(false) {
                    if let Some(raw_url) = value.base_url.as_deref() {
                        if let Err(reason) = validate_backend_url(raw_url, Some(value.kind)) {
                            return error_result("bad_request", reason);
                        }
                    }
                }
                value.api_key = state.store.api_key(value.kind);
            }
            match session.set_model(model, backend.clone()) {
                Ok(_) => {
                    if let (Some(value), Ok(mut pool)) = (backend, state.pool.lock()) {
                        pool.backends.insert(chat_key.clone(), value.kind);
                    }
                    json!({"ok": true})
                }
                Err(error) => error_result(error.code(), error.message()),
            }
        }
        "approval.decision" => {
            let Some(request_id) = object.get("requestId").and_then(Value::as_str) else {
                return error_result("bad_request", "approval.decision needs requestId");
            };
            let Some(decision) = parse_field::<ApprovalDecision>(&raw, "decision") else {
                return error_result("bad_request", "approval.decision needs a valid decision");
            };
            // Audit F13: a stale/unknown requestId must not answer ok:true.
            if session.resolve_approval(request_id, decision) {
                json!({"ok": true})
            } else {
                error_result("invalid_state", format!("No pending approval with request id {request_id}."))
            }
        }
        "question.answer" => {
            let Some(request_id) = object.get("requestId").and_then(Value::as_str) else {
                return error_result("bad_request", "question.answer needs requestId");
            };
            let answer = object.get("answer").and_then(Value::as_str).unwrap_or("").to_string();
            if session.answer_question(request_id, answer) {
                json!({"ok": true})
            } else {
                error_result("invalid_state", format!("No pending question with request id {request_id}."))
            }
        }
        "patch.decision" => {
            let Some(request_id) = object.get("requestId").and_then(Value::as_str) else {
                return error_result("bad_request", "patch.decision needs requestId");
            };
            let Some(decision) = parse_field::<PatchDecision>(&raw, "decision") else {
                return error_result("bad_request", "patch.decision needs a valid decision");
            };
            if session.resolve_patch(request_id, decision) {
                json!({"ok": true})
            } else {
                error_result("invalid_state", format!("No pending patch review with request id {request_id}."))
            }
        }
        "permissions.set" => {
            let Some(rules) = parse_field::<Vec<PermissionRule>>(&raw, "rules") else {
                return error_result("bad_request", "permissions.set needs rules");
            };
            match session.set_rules(rules) {
                Ok(_) => json!({"ok": true}),
                Err(error) => error_result(error.code(), error.message()),
            }
        }
        "capabilities.inspect" => {
            json!({"ok": true, "report": serde_json::to_value(session.inspect_capabilities()).unwrap_or(Value::Null)})
        }
        "settings.update" => {
            let Some(settings_patch) = parse_field::<EngineSettings>(&raw, "settings") else {
                return error_result("bad_request", "settings.update needs settings");
            };
            match session.update_settings(&settings_patch) {
                Ok(report) => {
                    // Keep the host driver in step with the browsing switch
                    // (Swift `syncBrowserDriver` after every settings sync):
                    // re-install/refresh when browsing stays on, shut the
                    // webview down when it went off (the harness clears its
                    // own driver slot inside `update_settings`).
                    let visit_journal = Some(
                        state
                            .store
                            .store_path()
                            .join("engine")
                            .join(format!("browser-visits-{}.jsonl", session.id())),
                    );
                    crate::browser::sync_session_driver(
                        app,
                        &state.browser_drivers,
                        &session,
                        &chat_key,
                        Some(&report.browser),
                        visit_journal,
                    );
                    json!({"ok": true, "report": serde_json::to_value(report).unwrap_or(Value::Null)})
                }
                Err(error) => error_result(error.code(), error.message()),
            }
        }
        "context.compact" => {
            let focus = object.get("focus").and_then(Value::as_str).map(str::to_string);
            match session.compact(focus).await {
                Ok(_) => json!({"ok": true}),
                Err(error) => error_result(error.code(), error.message()),
            }
        }
        "checkpoint.list" => {
            let checkpoints = serde_json::to_value(session.list_checkpoints()).unwrap_or_else(|_| json!([]));
            json!({"ok": true, "checkpoints": checkpoints})
        }
        "checkpoint.restore" => {
            let turn_id = object.get("turnId").and_then(Value::as_str).map(str::to_string);
            let rewind = object.get("rewind").and_then(Value::as_bool).unwrap_or(false);
            match session.restore_checkpoint(turn_id, rewind) {
                Ok((restored_turn, rewound_messages)) => {
                    if let Some(messages) = rewound_messages {
                        emit_engine_event(
                            app,
                            &chat_key,
                            EventMessage::SessionRewound {
                                turn_id: restored_turn,
                                messages,
                            },
                        );
                    }
                    json!({"ok": true})
                }
                Err(error) => error_result(error.code(), error.message()),
            }
        }
        "jobs.list" => {
            let jobs: Vec<Value> = session.list_jobs();
            json!({"ok": true, "jobs": jobs})
        }
        "jobs.kill" => {
            let Some(task_id) = object.get("taskId").and_then(Value::as_str) else {
                return error_result("bad_request", "jobs.kill needs taskId");
            };
            if session.kill_job(task_id) {
                json!({"ok": true})
            } else {
                error_result("invalid_state", "No running background job with that task id.")
            }
        }
        "turn.resume" => {
            let turn_id = object.get("turnId").and_then(Value::as_str).map(str::to_string);
            match session.resume_turn(turn_id) {
                Ok(turn_id) => json!({"ok": true, "turnId": turn_id}),
                Err(error) => error_result(error.code(), error.message()),
            }
        }
        "cancel" => {
            // Audit F13: cancelling with no active turn is not a success
            // that delivered anything — say so instead of ok:true.
            if session.cancel() {
                json!({"ok": true})
            } else {
                error_result("invalid_state", "No active turn to cancel.")
            }
        }
        "session.close" => {
            if let Ok(mut pool) = state.pool.lock() {
                if let Some(old) = pool.sessions.remove(&chat_key) {
                    old.close();
                }
                pool.backends.remove(&chat_key);
                pool.last_used.remove(&chat_key);
            }
            state.browser_drivers.remove(&chat_key);
            json!({"ok": true})
        }
        other => error_result("unknown_type", format!("unknown client message type {other}")),
    }
}

pub fn close_all(state: &AppState) {
    if let Ok(mut pool) = state.pool.lock() {
        for (_, session) in pool.sessions.drain() {
            session.close();
        }
        pool.backends.clear();
        pool.last_used.clear();
    }
    // Hidden browser-driver windows die with the app (Swift shuts the
    // WKWebView box down when the session closes).
    state.browser_drivers.clear();
}

#[allow(dead_code)]
fn _error_code(error: &EngineError) -> &'static str {
    error.code()
}

#[allow(dead_code)]
fn _unused_hashmap(_: HashMap<String, String>) {}
