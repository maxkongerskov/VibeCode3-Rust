//! VibeCode3-Rust — a Tauri shell over an in-process Rust harness.
//!
//! Modular monolith: one process, one window, clear module boundaries
//! (`vibe-protocol`, `vibe-harness`, `vibe-workspace`, this app crate). No
//! Electron main, no Swift sidecar, no NDJSON pipe.

pub mod browser;
pub mod engine;
pub mod models;
pub mod remote;
pub mod state;
pub mod updater;
pub mod workspace;

#[cfg(test)]
pub(crate) mod loopback_mock {
    //! Loopback HTTP mock shared by the models.rs and workspace.rs test
    //! modules: canned responses chosen by (method, path, body) on one
    //! OS-assigned port. The accept loop parks in short intervals so
    //! dropping the server stops its thread.

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    pub struct MockServer {
        pub port: u16,
        stop: Arc<AtomicBool>,
    }

    impl MockServer {
        pub fn spawn(
            handler: Arc<dyn Fn(&str, &str, &str) -> Option<(u16, String)> + Send + Sync + 'static>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let port = listener.local_addr().unwrap().port();
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            listener.set_nonblocking(true).expect("mock server nonblocking");
            std::thread::spawn(move || {
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            // Accepted sockets can inherit the listener's
                            // non-blocking mode (a macOS quirk); force the
                            // stream back to blocking so the timed read
                            // below waits for the request bytes instead of
                            // racing them.
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let (method, path, body) = match read_request(&mut stream) {
                                Some(request) => request,
                                None => continue,
                            };
                            let (status, payload) =
                                handler(&method, &path, &body).unwrap_or((404, String::new()));
                            let response = format!(
                                "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                if (200..=299).contains(&status) { "OK" } else { "Error" },
                                payload.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
            Self { port, stop }
        }

        pub fn url(&self) -> String {
            format!("http://127.0.0.1:{}/v1", self.port)
        }

        pub fn origin(&self) -> String {
            format!("http://127.0.0.1:{}", self.port)
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    /// Read one HTTP request head plus its Content-Length body.
    fn read_request(stream: &mut std::net::TcpStream) -> Option<(String, String, String)> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") || buffer.len() > 16_384 {
                break;
            }
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                Err(_) => return None,
            }
        }
        let text = String::from_utf8(buffer).ok()?;
        let head_end = text.find("\r\n\r\n")?;
        let head = &text[..head_end];
        let request_line = head.lines().next()?;
        let mut parts = request_line.split(' ');
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let content_length: usize = head
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                if key.trim().eq_ignore_ascii_case("content-length") {
                    value.trim().parse().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let mut body = text[head_end + 4..].to_string();
        while body.len() < content_length {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => body.push_str(&String::from_utf8_lossy(&chunk[..read])),
                Err(_) => break,
            }
        }
        Some((method, path, body))
    }
}

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager};
use vibe_harness::mcp_oauth::McpOAuthCoordinator;
use vibe_workspace::WorkspaceStore;

use crate::state::{AppState, EnginePool, StartupProbe};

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
    state: tauri::State<'_, Arc<AppState>>,
    method: String,
    args: Option<Vec<Value>>,
) -> Result<Value, String> {
    // First-IPC mark for the opt-in startup probe (no-op when unset).
    if let Some(probe) = &state.bench_probe {
        probe.mark("first-ipc");
    }
    let args = args.unwrap_or_default();
    // The app manages one `Arc<AppState>` (shared with the automation
    // scheduler); deref to the inner state for the handlers below. Managing
    // the Arc while the command requested `State<'_, AppState>` made every
    // invoke reject with "state not managed" and silently killed the whole
    // IPC surface in the packaged app.
    let state: &AppState = state.inner();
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
    // Opt-in startup probe: `BENCH startup <label> <ms>` marks on stdout
    // when VIBECODE3_BENCH_STARTUP=1 (see crates/vibe-bench). The probe
    // starts at process main — everything downstream is measured from it.
    let bench_probe = StartupProbe::from_env();
    if let Some(probe) = &bench_probe {
        probe.mark("main");
    }
    let window_probe = bench_probe.clone();
    let setup_probe = bench_probe.clone();
    tauri::Builder::default()
        // Single-instance guard: must be registered first. A second launch
        // (double-click, `open` of another copy, stale benchmark leftovers)
        // exits immediately and focuses this window instead. Two app
        // processes share one store on disk; the in-process mutation lock
        // cannot serialize across processes, so the app enforces one process.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        // Updater: endpoint + minisign pubkey come from `plugins > updater`
        // in tauri.conf.json (endpoint may be overridden at runtime via
        // VIBECODE3_UPDATE_ENDPOINT; see updater.rs).
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(move |app| {
            // Config windows are built by Tauri immediately before this hook
            // runs (tauri's app::setup creates them from tauri.conf.json,
            // then invokes this closure) — so this mark is "all windows exist".
            if let Some(probe) = &setup_probe {
                probe.mark("windows-created");
            }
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
            let task_http = http.clone();
            let state_probe = setup_probe.clone();
            let state = Arc::new(AppState {
                store,
                pool: Arc::new(Mutex::new(EnginePool::new(6))),
                http,
                remote,
                browser_drivers: browser::DriverRegistry::default(),
                bench_probe: state_probe,
                mcp_tasks: {
                    // The TS registerMcpTaskIpc wiring: a window event sink
                    // for `mcp:task:update` and the mcp-oauth token file as
                    // the HTTP authorizationHeader source. The same shared
                    // fetch client the TS used, per-request 300 s cap inside.
                    let emit_app = app.handle().clone();
                    let auth_store = store_dir.clone();
                    vibe_harness::mcp_tasks::McpTaskRunner::new(
                        task_http,
                        Arc::new(move |record| {
                            let _ = emit_app.emit("mcp:task:update", record.clone());
                        }),
                        Arc::new(move |server_id, url| {
                            // TS authorizationHeader: a stored, fresh token
                            // becomes `Bearer …`. The Swift-format credential
                            // carries no token endpoint, so a stale token
                            // cannot refresh here (the same limitation
                            // mcp:oauth:status documents in workspace.rs).
                            let coordinator = McpOAuthCoordinator::new(
                                vibe_harness::mcp_oauth::McpTokenStore::default_path(&auth_store),
                            );
                            coordinator
                                .token_store()
                                .load(&McpOAuthCoordinator::token_key(
                                    server_id,
                                    url.unwrap_or_default(),
                                ))
                                .filter(|credential| !credential.is_expired())
                                .map(|credential| format!("Bearer {}", credential.access_token))
                        }),
                    )
                },
            });
            // Scheduler shares the same managed state; it ticks until the app exits.
            // `setup` runs on the main thread outside any Tokio worker, so a bare
            // `tokio::spawn` panics ("no reactor running") and takes the packaged
            // app down at launch. Tauri's global async runtime is the safe owner.
            {
                let scheduler_state = Arc::clone(&state);
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    workspace::run_automation_scheduler(scheduler_state, app_handle).await;
                });
            }
            app.manage(state);
            if let Some(probe) = &setup_probe {
                probe.mark("setup-complete");
            }
            Ok(())
        })
        .on_window_event(move |window, event| {
            // Window-on-screen marks for the opt-in startup probe: the first
            // builder-level window event observed on macOS is Focused(true)
            // (window on screen and key); a creation-time Resized never
            // arrives. One-shot marks — later events are no-ops.
            if let Some(probe) = &window_probe {
                probe.mark("window-event");
            }
            if let tauri::WindowEvent::Focused(focused) = event {
                if *focused {
                    if let Some(probe) = &window_probe {
                        probe.mark("window-focused");
                    }
                }
            }
            if let tauri::WindowEvent::Destroyed = event {
                // Hidden browser-driver windows are destroyed by their own
                // shutdown path — they must not be mistaken for the user
                // closing the app's main window.
                if window
                    .label()
                    .starts_with(browser::WINDOW_LABEL_PREFIX)
                {
                    return;
                }
                if let Some(state) = window.app_handle().try_state::<Arc<AppState>>() {
                    engine::close_all(state.inner());
                    // The TS registerMcpTaskIpc dispose: cancel every
                    // running task so stdio children are stopped.
                    state.mcp_tasks.cancel_all();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            vibe_invoke,
            updater::check_for_updates,
            updater::install_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running VibeCode3");
}
