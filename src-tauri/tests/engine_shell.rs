//! Shell-level engine invariants over the real Tauri event bus.
//!
//! The harness-side behaviors are proven by `crates/vibe-harness/tests`;
//! these scenarios drive the *shell* arms that the JS webview would drive,
//! through the production `engine_start` / `engine_command` dispatchers and
//! a real `AppHandle<Wry>` — no mock runtime, no signature surgery:
//!
//!   • Session-pool eviction (ARCH §4): with 6 pooled chats, starting a 7th
//!     evicts the least-recently-used IDLE chat and broadcasts
//!     `engine:exit` with reason "Idle session released"; a chat with an
//!     active turn is never the victim, no matter how old it is.
//!   • Rewind event (ARCH §7): `checkpoint.restore` with `rewind: true`
//!     makes the shell broadcast `engine:event` carrying a
//!     `session.rewound` message with the restored history JSON.
//!
//! Like `browser_webview.rs`, this binary uses `harness = false`: macOS
//! wants the tao event loop on the process main thread, so the main thread
//! runs the app while a worker drives the engine and reports the verdict
//! through the process exit code. Skipped loudly when there is no window
//! server (the real-Wry app would be meaningless over SSH anyway).

#[cfg(target_os = "macos")]
fn main() {
    if std::env::var_os("SSH_TTY").is_some() || std::env::var_os("SSH_CLIENT").is_some() {
        println!(
            "SKIP: engine shell test — no Aqua session (SSH); \
             the Wry app needs a window server"
        );
        return;
    }
    let context = tauri::generate_context!(
        "tests/tauri.conf.json",
        assets = tauri::test::noop_assets(),
        test = true
    );
    let app = tauri::Builder::default()
        .build(context)
        .expect("build the engine shell test app");
    let handle = app.handle().clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let worker = std::thread::Builder::new()
        .name("engine-shell-driver".into())
        .spawn(move || {
            let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                shell::drive(handle.clone())
            }))
            .unwrap_or_else(|panic| {
                Err(format!(
                    "engine shell driver panicked: {}",
                    panic
                        .downcast_ref::<&str>()
                        .map(|text| text.to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "unknown panic".into())
                ))
            });
            let exit_code = match &verdict {
                Ok(()) => {
                    println!("engine shell test: PASS");
                    0
                }
                Err(failure) => {
                    eprintln!("engine shell test: FAIL\n{failure}");
                    1
                }
            };
            let _ = done_tx.send(verdict);
            // tao's run() terminates the process with this code on macOS.
            handle.exit(exit_code);
        })
        .expect("spawn the engine shell worker");
    app.run(|_app, _event| {});
    let _ = worker.join();
    let verdict = done_rx
        .recv_timeout(std::time::Duration::from_secs(180))
        .unwrap_or(Err("the engine shell worker never reported".into()));
    match verdict {
        Ok(()) => println!("engine shell test: PASS"),
        Err(failure) => {
            eprintln!("engine shell test: FAIL\n{failure}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("SKIP: engine shell test — macOS (tao loop) only for now");
}

#[cfg(target_os = "macos")]
mod shell {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{json, Value};
    use tauri::Listener;
    use vibecode3_lib::engine;
    use vibecode3_lib::remote;
    use vibecode3_lib::state::{AppState, EnginePool};
    use vibe_harness::mcp_tasks::McpTaskRunner;
    use vibe_workspace::WorkspaceStore;

    // ────────────────────────── mock backends ──────────────────────────

    /// A loopback backend that accepts requests and never answers: any turn
    /// sent here stays active forever (the pool's "busy" state).
    struct StallServer {
        port: u16,
        stop: Arc<AtomicBool>,
    }

    impl StallServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind stall server");
            let port = listener.local_addr().unwrap().port();
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            listener.set_nonblocking(true).expect("stall server nonblocking");
            std::thread::spawn(move || {
                // Holding the accepted sockets keeps the HTTP requests
                // pending; they die when the server drops.
                let mut held: Vec<std::net::TcpStream> = Vec::new();
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            held.push(stream);
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
            Self { port, stop }
        }

        fn url(&self) -> String {
            format!("http://127.0.0.1:{}/v1", self.port)
        }
    }

    impl Drop for StallServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    /// A loopback backend answering scripted HTTP responses (full responses,
    /// bytes verbatim), one per request in order; requests are recorded.
    struct ScriptedServer {
        port: u16,
        requests: Arc<Mutex<Vec<Value>>>,
        stop: Arc<AtomicBool>,
    }

    impl ScriptedServer {
        fn start(responses: Vec<String>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind scripted server");
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_requests = Arc::clone(&requests);
            let thread_stop = Arc::clone(&stop);
            listener.set_nonblocking(true).expect("scripted server nonblocking");
            std::thread::spawn(move || {
                let mut index = 0usize;
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let Some(body) = read_request_body(&mut stream) else {
                                continue;
                            };
                            if let Ok(value) = serde_json::from_str::<Value>(&body) {
                                thread_requests.lock().unwrap().push(value);
                            }
                            let response = responses.get(index).cloned().unwrap_or_else(|| {
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                                 Connection: close\r\n\r\ndata: [DONE]\n\n"
                                    .into()
                            });
                            index += 1;
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
            Self {
                port,
                requests,
                stop,
            }
        }

        fn url(&self) -> String {
            format!("http://127.0.0.1:{}/v1", self.port)
        }

        fn requests(&self) -> Vec<Value> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for ScriptedServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    /// Read one HTTP request head plus its Content-Length body.
    fn read_request_body(stream: &mut std::net::TcpStream) -> Option<String> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") || buffer.len() > 512 * 1024 {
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
        Some(body)
    }

    fn sse_chunk(value: Value) -> String {
        format!("data: {}\n\n", value)
    }

    fn sse_response(chunks: &[String]) -> String {
        let mut response = String::from(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        );
        for chunk in chunks {
            response.push_str(chunk);
        }
        response
    }

    fn text_stream(text: &str) -> String {
        sse_response(&[
            sse_chunk(json!({"choices": [{"delta": {"content": text}, "finish_reason": "stop"}]})),
            "data: [DONE]\n\n".into(),
        ])
    }

    fn tool_call_stream(call_id: &str, name: &str, arguments: &str) -> String {
        sse_response(&[
            sse_chunk(json!({"choices": [{"delta": {"role": "assistant", "tool_calls": [
                {"index": 0, "id": call_id, "type": "function",
                 "function": {"name": name, "arguments": arguments}}
            ]}}]})),
            sse_chunk(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
            "data: [DONE]\n\n".into(),
        ])
    }

    // ────────────────────────── app scaffolding ──────────────────────────

    fn make_state(handle: &tauri::AppHandle, root: &std::path::Path) -> Arc<AppState> {
        let store_dir = root.join("store");
        std::fs::create_dir_all(&store_dir).expect("create the test store dir");
        let http = reqwest::Client::new();
        Arc::new(AppState {
            store: Arc::new(WorkspaceStore::new(store_dir.clone())),
            // The production cap: 6 pooled chats, LRU-idle eviction.
            pool: Arc::new(Mutex::new(EnginePool::new(6))),
            http: http.clone(),
            remote: remote::RemoteHub::new(
                remote::RemoteOptions {
                    store_dir,
                    poll_interval_ms: None,
                    endpoints: remote::GatewayEndpoints::from_env(),
                },
                http.clone(),
                Arc::new(remote::AppSink {
                    app: handle.clone(),
                }),
            ),
            browser_drivers: Default::default(),
            bench_probe: None,
            mcp_tasks: McpTaskRunner::new(
                http,
                Arc::new(|_record| {}),
                Arc::new(|_server_id, _url| None),
            ),
        })
    }

    fn start_args(session_id: &str, chat_key: &str, base_url: &str, project_root: &str) -> Value {
        json!({
            "sessionId": session_id,
            "projectRoot": project_root,
            "backend": {"kind": "custom", "baseURL": base_url},
            "model": {
                "id": "mock-model",
                "displayName": "Mock Model",
                "contextLength": 32768,
                "supportsTools": true,
                "supportsThinking": false,
                "supportsVision": false
            },
            "permission": "approve",
            "sandbox": false,
            "chatKey": chat_key
        })
    }

    async fn wait_until(
        what: &str,
        limit: Duration,
        mut predicate: impl FnMut() -> bool,
    ) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if predicate() {
                return Ok(());
            }
            if tokio::time::Instant::now() > deadline {
                return Err(format!("timed out waiting for {what}"));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    // ────────────────────────── scenario 1: pool eviction ──────────────────────────

    async fn pool_evicts_oldest_idle_chat_and_never_a_busy_one(
        handle: &tauri::AppHandle,
        state: &AppState,
        root: &std::path::Path,
        exit_events: &Arc<Mutex<Vec<Value>>>,
    ) -> Result<(), String> {
        let stall = StallServer::start();
        let project = root.join("evict-project");
        std::fs::create_dir_all(&project).expect("create the eviction project");
        let project_str = project.to_string_lossy().to_string();

        // The oldest chat — started first — immediately holds an active
        // turn against a backend that never answers.
        let reply = engine::engine_start(
            state,
            handle,
            &[start_args("s-evict-busy", "busy-old", &stall.url(), &project_str)],
        )
        .await;
        assert_ok(&reply, "start busy-old")?;
        let reply = engine::engine_command(
            state,
            handle,
            &[json!({"type": "user.message", "chatKey": "busy-old", "text": "hold the line"})],
        )
        .await;
        assert_ok(&reply, "message on busy-old")?;
        let session_busy = state
            .pool
            .lock()
            .unwrap()
            .sessions
            .get("busy-old")
            .cloned()
            .ok_or("busy-old must be pooled")?;
        wait_until("busy-old to have an active turn", Duration::from_secs(15), || {
            session_busy.has_active_turn()
        })
        .await?;

        // Fill the pool to the cap with idle chats.
        for index in 1..=5 {
            let reply = engine::engine_start(
                state,
                handle,
                &[start_args(
                    &format!("s-evict-idle-{index}"),
                    &format!("idle-{index}"),
                    &stall.url(),
                    &project_str,
                )],
            )
            .await;
            assert_ok(&reply, "start an idle chat")?;
        }
        {
            let pool = state.pool.lock().unwrap();
            assert_eq!(pool.sessions.len(), 6, "the pool must sit exactly at its cap");
        }

        // Start the 7th chat: the pool must evict the least-recently-used
        // IDLE chat. busy-old is the oldest of all — but it is mid-turn.
        let reply = engine::engine_start(
            state,
            handle,
            &[start_args("s-evict-new", "new-chat", &stall.url(), &project_str)],
        )
        .await;
        assert_ok(&reply, "start the 7th chat")?;
        wait_until("the idle-1 eviction to broadcast", Duration::from_secs(15), || {
            exit_events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event["chatKey"] == "idle-1")
        })
        .await?;
        let exits = exit_events.lock().unwrap().clone();
        assert_eq!(exits.len(), 1, "exactly one eviction per overflow start: {exits:?}");
        assert_eq!(exits[0]["chatKey"], "idle-1", "the oldest idle chat is the victim");
        assert_eq!(exits[0]["reason"], "Idle session released");
        assert!(exits[0]["code"].is_null() && exits[0]["signal"].is_null());

        {
            let pool = state.pool.lock().unwrap();
            assert!(!pool.sessions.contains_key("idle-1"), "the victim is gone");
            assert!(pool.sessions.contains_key("busy-old"), "a busy chat is never evicted");
            assert!(pool.sessions.contains_key("new-chat"), "the new chat is pooled");
            assert_eq!(pool.sessions.len(), 6, "the pool stays at its cap");
            assert!(
                pool.sessions.get("busy-old").unwrap().has_active_turn(),
                "busy-old keeps its turn through the eviction"
            );
        }

        // A second overflow start evicts the NEXT-oldest idle chat — still
        // never the busy one.
        let reply = engine::engine_start(
            state,
            handle,
            &[start_args("s-evict-newer", "newer-chat", &stall.url(), &project_str)],
        )
        .await;
        assert_ok(&reply, "start the 8th chat")?;
        wait_until("the idle-2 eviction to broadcast", Duration::from_secs(15), || {
            exit_events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event["chatKey"] == "idle-2")
        })
        .await?;
        let exits = exit_events.lock().unwrap().clone();
        assert_eq!(exits.len(), 2, "one more eviction: {exits:?}");
        assert_eq!(exits[1]["chatKey"], "idle-2");
        assert_eq!(exits[1]["reason"], "Idle session released");
        {
            let pool = state.pool.lock().unwrap();
            assert!(
                pool.sessions.contains_key("busy-old"),
                "busy-old must survive a second eviction round"
            );
            assert!(
                pool.sessions.get("busy-old").unwrap().has_active_turn(),
                "busy-old's turn must still be running"
            );
            assert!(!pool.sessions.contains_key("idle-2"));
            assert_eq!(pool.sessions.len(), 6);
        }

        engine::close_all(state);
        drop(stall);
        Ok(())
    }

    // ────────────────────────── scenario 2: session.rewound ──────────────────────────

    async fn checkpoint_restore_rewind_broadcasts_session_rewound(
        handle: &tauri::AppHandle,
        state: &AppState,
        root: &std::path::Path,
        engine_events: &Arc<Mutex<Vec<Value>>>,
    ) -> Result<(), String> {
        let workspace = root.join("rewind-workspace");
        std::fs::create_dir_all(&workspace).expect("create the rewind workspace");
        let target = workspace.join("notes/rewind-me.txt");

        // Turn 1 answers with text; turn 2 writes a file, then answers.
        let server = ScriptedServer::start(vec![
            text_stream("First answer."),
            tool_call_stream(
                "call_w",
                "write_file",
                "{\"path\":\"notes/rewind-me.txt\",\"content\":\"from the turn\\n\"}",
            ),
            text_stream("Wrote it."),
        ]);

        let reply = engine::engine_start(
            state,
            handle,
            &[start_args(
                "s-shell-rewind",
                "rewind-chat",
                &server.url(),
                &workspace.to_string_lossy().to_string(),
            )],
        )
        .await;
        assert_ok(&reply, "start rewind-chat")?;

        let turn_finished_count = |chat_key: &str| {
            engine_events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| {
                    event["chatKey"] == chat_key && event["message"]["type"] == "turn.finished"
                })
                .count()
        };

        let reply = engine::engine_command(
            state,
            handle,
            &[json!({"type": "user.message", "chatKey": "rewind-chat", "text": "Say hi"})],
        )
        .await;
        assert_ok(&reply, "first user.message")?;
        wait_until("turn 1 to finish", Duration::from_secs(30), || {
            turn_finished_count("rewind-chat") >= 1
        })
        .await?;

        let reply = engine::engine_command(
            state,
            handle,
            &[json!({"type": "user.message", "chatKey": "rewind-chat", "text": "Write notes/rewind-me.txt"})],
        )
        .await;
        assert_ok(&reply, "second user.message")?;
        wait_until("turn 2 to finish", Duration::from_secs(30), || {
            turn_finished_count("rewind-chat") >= 2
        })
        .await?;
        assert_eq!(
            std::fs::read_to_string(&target).map_err(|error| error.to_string())?,
            "from the turn\n",
            "the tool turn must have written the file"
        );
        assert_eq!(server.requests().len(), 3, "two model calls for turn 2's tool round trip plus one for turn 1");

        // Rewind through the shell dispatcher. The restore itself must
        // succeed and put the file back.
        let known_events = engine_events.lock().unwrap().len();
        let reply = engine::engine_command(
            state,
            handle,
            &[json!({"type": "checkpoint.restore", "chatKey": "rewind-chat", "rewind": true})],
        )
        .await;
        assert_ok(&reply, "checkpoint.restore with rewind")?;
        assert!(
            !target.exists(),
            "the restore must delete the turn's created file"
        );

        // The shell relayed the restored conversation as session.rewound,
        // after everything the turns themselves emitted.
        wait_until("session.rewound to broadcast", Duration::from_secs(15), || {
            let events = engine_events.lock().unwrap();
            let from = known_events.min(events.len());
            events[from..].iter().any(|event| {
                event["chatKey"] == "rewind-chat"
                    && event["message"]["type"] == "session.rewound"
            })
        })
        .await?;
        let rewound = engine_events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| {
                event["chatKey"] == "rewind-chat" && event["message"]["type"] == "session.rewound"
            })
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(rewound.len(), 1, "exactly one session.rewound: {rewound:?}");
        let message = &rewound[0]["message"];
        assert!(
            message["turnId"].as_str().map(|id| !id.is_empty()).unwrap_or(false),
            "session.rewound carries the restored checkpoint's turn id"
        );
        let rows: Vec<Value> = serde_json::from_str(
            message["messages"].as_str().ok_or("session.rewound messages must be a JSON string")?,
        )
        .map_err(|error| format!("the restored history is not valid JSON: {error}"))?;
        assert_eq!(
            rows.len(),
            2,
            "the restored history is the pre-turn conversation only: {rows:?}"
        );
        assert_eq!(rows[0]["role"], "user");
        assert!(rows[0]["content"].as_str().unwrap().contains("Say hi"));
        assert_eq!(rows[1]["role"], "assistant");
        assert_eq!(rows[1]["content"], "First answer.");

        engine::close_all(state);
        Ok(())
    }

    // ─────────────────── scenario 1b: stale rows + eviction (F13) ───────────────────

    async fn pending_row_blocks_eviction_until_it_settles(
        handle: &tauri::AppHandle,
        state: &AppState,
        root: &std::path::Path,
        exit_events: &Arc<Mutex<Vec<Value>>>,
        engine_events: &Arc<Mutex<Vec<Value>>>,
    ) -> Result<(), String> {
        let stall = StallServer::start();
        let project = root.join("stale-project");
        std::fs::create_dir_all(&project).expect("create the stale project");
        let project_str = project.to_string_lossy().to_string();

        // The oldest chat opens an approval row (no active turn).
        let reply = engine::engine_start(
            state,
            handle,
            &[start_args("s-stale-pending", "pending-old", &stall.url(), &project_str)],
        )
        .await;
        assert_ok(&reply, "start pending-old")?;
        let pending_session = state
            .pool
            .lock()
            .unwrap()
            .sessions
            .get("pending-old")
            .cloned()
            .ok_or("pending-old must be pooled")?;
        let waiter_session = Arc::clone(&pending_session);
        let project_path = project.clone();
        tokio::spawn(async move {
            let _ = waiter_session
                .interaction()
                .wait_approval(
                    waiter_session.sink().as_ref(),
                    &tokio_util::sync::CancellationToken::new(),
                    vibe_harness::interaction::ApprovalPrompt {
                        tool_name: "run_shell",
                        reason: "Ask for approval",
                        command: Some("echo hi".into()),
                        detail: "test",
                        project_root: &project_path,
                        worktree_root: None,
                        permission_request_already_evaluated: false,
                    },
                )
                .await;
        });
        wait_until("an approval.requested row for pending-old", Duration::from_secs(15), || {
            engine_events.lock().unwrap().iter().any(|event| {
                event["chatKey"] == "pending-old" && event["message"]["type"] == "approval.requested"
            })
        })
        .await?;
        let approval_id = engine_events
            .lock()
            .unwrap()
            .iter()
            .find(|event| {
                event["chatKey"] == "pending-old" && event["message"]["type"] == "approval.requested"
            })
            .map(|event| event["message"]["id"].as_str().unwrap_or_default().to_string())
            .ok_or("approval row id")?;
        assert!(
            pending_session.has_pending_interaction(),
            "the open row must register"
        );
        assert!(
            pending_session.is_busy_for_eviction(),
            "an open approval row is busy even with no active turn"
        );

        // Fill the pool to the cap with idle chats.
        for index in 1..=5 {
            let reply = engine::engine_start(
                state,
                handle,
                &[start_args(
                    &format!("s-stale-idle-{index}"),
                    &format!("idle-{index}"),
                    &stall.url(),
                    &project_str,
                )],
            )
            .await;
            assert_ok(&reply, "start an idle chat")?;
        }

        // Overflow: pending-old is the oldest, but its row is open, so the
        // oldest *idle* chat (idle-1) is the victim.
        let reply = engine::engine_start(
            state,
            handle,
            &[start_args("s-stale-new", "new-chat", &stall.url(), &project_str)],
        )
        .await;
        assert_ok(&reply, "start the 7th chat")?;
        wait_until("the idle-1 eviction to broadcast", Duration::from_secs(15), || {
            exit_events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event["chatKey"] == "idle-1")
        })
        .await?;
        {
            let pool = state.pool.lock().unwrap();
            assert!(pool.sessions.contains_key("pending-old"), "an open row blocks eviction");
            assert!(!pool.sessions.contains_key("idle-1"));
        }

        // A live resolve delivers; the same id a second time is stale.
        let reply = engine::engine_command(
            state,
            handle,
            &[json!({"type": "approval.decision", "chatKey": "pending-old", "requestId": approval_id, "decision": "once"})],
        )
        .await;
        assert_ok(&reply, "resolve the live approval")?;
        let reply = engine::engine_command(
            state,
            handle,
            &[json!({"type": "approval.decision", "chatKey": "pending-old", "requestId": approval_id, "decision": "once"})],
        )
        .await;
        assert_eq!(reply["ok"], json!(false), "a stale resolve must error: {reply}");
        assert_eq!(reply["code"], json!("invalid_state"));
        wait_until("the approval row to settle", Duration::from_secs(15), || {
            !pending_session.has_pending_interaction()
        })
        .await?;

        // Unknown ids on a live session error for every resolve kind.
        for (kind, extra) in [
            ("approval.decision", json!({"decision": "once"})),
            ("question.answer", json!({"answer": "yes"})),
            ("patch.decision", json!({"decision": "acceptAll"})),
        ] {
            let mut command = json!({"type": kind, "chatKey": "new-chat", "requestId": "never-existed"});
            if let Some(object) = command.as_object_mut() {
                for (key, value) in extra.as_object().unwrap() {
                    object.insert(key.clone(), value.clone());
                }
            }
            let reply = engine::engine_command(state, handle, &[command]).await;
            assert_eq!(reply["ok"], json!(false), "{kind} with an unknown id must error: {reply}");
            assert_eq!(reply["code"], json!("invalid_state"), "{kind}: {reply}");
        }
        let reply = engine::engine_command(
            state,
            handle,
            &[json!({"type": "cancel", "chatKey": "new-chat"})],
        )
        .await;
        assert_eq!(reply["ok"], json!(false), "cancel with no active turn must error: {reply}");

        // The resolve above touched pending-old, refreshing its recency.
        // Touch every other pooled chat so pending-old is the LRU idle
        // chat again; the next overflow must then evict it — its settled
        // row no longer protects it.
        for chat_key in ["idle-2", "idle-3", "idle-4", "idle-5", "new-chat"] {
            let reply = engine::engine_command(
                state,
                handle,
                &[json!({"type": "jobs.list", "chatKey": chat_key})],
            )
            .await;
            assert_ok(&reply, &format!("touch {chat_key}"))?;
        }
        let reply = engine::engine_start(
            state,
            handle,
            &[start_args("s-stale-newer", "newer-chat", &stall.url(), &project_str)],
        )
        .await;
        assert_ok(&reply, "start the 8th chat")?;
        wait_until("the pending-old eviction to broadcast", Duration::from_secs(15), || {
            exit_events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event["chatKey"] == "pending-old")
        })
        .await?;
        {
            let pool = state.pool.lock().unwrap();
            assert!(!pool.sessions.contains_key("pending-old"), "a settled row no longer blocks eviction");
            assert!(pool.sessions.contains_key("idle-2"), "idle-2 survives once pending-old is stale");
        }

        engine::close_all(state);
        drop(stall);
        Ok(())
    }

    fn assert_ok(reply: &Value, what: &str) -> Result<(), String> {
        if reply["ok"] != json!(true) {
            return Err(format!("{what} failed: {reply}"));
        }
        Ok(())
    }

    // ────────────────────────── driver ──────────────────────────

    pub fn drive(handle: tauri::AppHandle) -> Result<(), String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("could not start the shell runtime: {error}"))?;
        runtime.block_on(async move {
            let exit_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
            let engine_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
            let exit_slot = Arc::clone(&exit_events);
            let engine_slot = Arc::clone(&engine_events);
            handle.listen_any("engine:exit", move |event| {
                if let Ok(value) = serde_json::from_str::<Value>(event.payload()) {
                    exit_slot.lock().unwrap().push(value);
                }
            });
            handle.listen_any("engine:event", move |event| {
                if let Ok(value) = serde_json::from_str::<Value>(event.payload()) {
                    engine_slot.lock().unwrap().push(value);
                }
            });

            let root = tempfile::tempdir().map_err(|error| error.to_string())?;

            let state = make_state(&handle, root.path());
            pool_evicts_oldest_idle_chat_and_never_a_busy_one(
                &handle,
                &state,
                root.path(),
                &exit_events,
            )
            .await
            .map_err(|failure| format!("pool eviction scenario: {failure}"))?;

            let state = make_state(&handle, root.path());
            pending_row_blocks_eviction_until_it_settles(
                &handle,
                &state,
                root.path(),
                &exit_events,
                &engine_events,
            )
            .await
            .map_err(|failure| format!("stale eviction scenario: {failure}"))?;

            let state = make_state(&handle, root.path());
            checkpoint_restore_rewind_broadcasts_session_rewound(
                &handle,
                &state,
                root.path(),
                &engine_events,
            )
            .await
            .map_err(|failure| format!("rewind scenario: {failure}"))?;

            Ok(())
        })
    }
}
