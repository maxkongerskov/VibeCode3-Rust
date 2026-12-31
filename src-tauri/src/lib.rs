//! VibeCode3-Rust — a Tauri shell over an in-process Rust harness.
//!
//! Modular monolith: one process, one window, clear module boundaries
//! (`vibe-protocol`, `vibe-harness`, `vibe-workspace`, this app crate). No
//! Electron main, no Swift sidecar, no NDJSON pipe.

pub mod engine;
pub mod models;
pub mod remote;
pub mod state;
pub mod workspace;

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tauri::{AppHandle, Manager};
use vibe_workspace::WorkspaceStore;

use crate::state::{AppState, EnginePool};

fn resolve_store_dir(app: &AppHandle) -> PathBuf {
    if let Ok(raw) = std::env::var("VIBECODE3_STORE_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join("Library/Application Support/VibeCode3");
    }
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from(".vibecode3"))
}

#[tauri::command]
async fn vibe_invoke(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    method: String,
    args: Option<Vec<Value>>,
) -> Result<Value, String> {
    let args = args.unwrap_or_default();
    let state = state.inner();
    match method.as_str() {
        "engine:probe" => Ok(engine::engine_probe(state, &args).await),
        "engine:start" => Ok(engine::engine_start(state, &app, &args).await),
        "engine:set-key" => Ok(engine::engine_set_key(state, &args)),
        "engine:key-kinds" => Ok(engine::engine_key_kinds(state)),
        "engine:command" => Ok(engine::engine_command(state, &app, &args).await),
        _ => workspace::handle_workspace(&method, &args, &app, state).await,
    }
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let store_dir = resolve_store_dir(app.handle());
            let _ = fs::create_dir_all(&store_dir);
            let store = Arc::new(WorkspaceStore::new(store_dir.clone()));
            let http = reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(15))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new());
            // Remote control hub: fail-closed until `remote:configure` enables
            // it. Construction persists the config and starts nothing.
            let remote = remote::RemoteHub::new(
                remote::RemoteOptions {
                    store_dir: store_dir.clone(),
                    poll_interval_ms: None,
                    endpoints: remote::GatewayEndpoints::from_env(),
                },
                http.clone(),
                Arc::new(remote::AppSink { app: app.handle().clone() }),
            );
            let state = Arc::new(AppState {
                store,
                pool: Arc::new(Mutex::new(EnginePool::new(6))),
                http,
                remote,
            });
            // Scheduler shares the same managed state; it ticks until the app exits.
            {
                let scheduler_state = Arc::clone(&state);
                let app_handle = app.handle().clone();
                tokio::spawn(async move {
                    workspace::run_automation_scheduler(scheduler_state, app_handle).await;
                });
            }
            app.manage(state);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Destroyed = event {
                if let Some(state) = window.app_handle().try_state::<AppState>() {
                    engine::close_all(&state);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![vibe_invoke])
        .run(tauri::generate_context!())
        .expect("error while running VibeCode3");
}
