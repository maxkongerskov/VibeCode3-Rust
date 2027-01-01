//! Interruption / recovery test matrix — the "no lying about state" proofs.
//!
//! Ten scenarios drive real turns through the mock provider and interrupt
//! each one at a different point, then verify the durable truth:
//!
//! 1. cancel mid-stream      → turn.finish(cancelled), nothing committed, no resume
//! 2. cancel mid-tool        → tool.result is an error, journal boundary exact
//! 3. cancel mid-approval    → approval.settled(deny), turn.finished(cancelled)
//! 4. cancel mid-question    → question settles fail-closed, turn uncommitted
//! 5. process kill mid-turn  → journal.reconcile runs, resume offered, no replay
//! 6. kill after safe point  → snapshot intact (sha-verified), resume continues
//! 7. background job killed  → job history repair running→failed + interrupted
//!                             note (and the persistence gap documented below)
//! 8. steer mid-turn         → steer drains into the next model request
//! 9. compaction + crash     → the [Compacted:] boundary survives recovery
//! 10. checkpoint restore    → journal blocks resume, disk == restored files
//!
//! Crash scenarios use a REAL child process (the test binary re-executes
//! itself in child mode) killed with SIGKILL so no cleanup handler runs —
//! the same as a power-loss app quit. An in-process `drop(session)` is not
//! death: the spawned turn task keeps the session Arc alive and the journal
//! owner pid is still live, which scenario 11 proves fail-closed.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};
use vibe_harness::conversation::{ChatMessage, PortableHistory};
use vibe_harness::engine::{EngineError, EventSink, HarnessSession, SessionOptions};
use vibe_harness::jobhistory;
use vibe_harness::journal;
use vibe_harness::NoopEventSink;
use vibe_protocol::{
    ApprovalDecision, BackendConfig, BackendKind, EventMessage, ExecutionMode, ModelSpec,
    TurnOutcome,
};

// ───────────────────────────── mock provider ─────────────────────────────

struct ChannelSink(mpsc::UnboundedSender<EventMessage>);
impl EventSink for ChannelSink {
    fn emit(&self, event: EventMessage) {
        let _ = self.0.send(event);
    }
}

/// What the mock provider does with each incoming connection.
enum Script {
    /// Full SSE response, then close the connection.
    Respond(Vec<String>),
    /// Send the chunks but keep the connection open — the client waits for
    /// more deltas that never come (mid-stream hold).
    RespondHold(Vec<String>),
    /// Read the request and never answer (in-flight request hold).
    Stall,
}

struct StreamingServer {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    shutdown: tokio::sync::oneshot::Sender<()>,
}

async fn read_request(socket: &mut TcpStream) -> Option<Value> {
    let mut buffer = Vec::new();
    let mut temp = [0u8; 4096];
    loop {
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        let read = socket.read(&mut temp).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&temp[..read]);
        if buffer.len() > 200_000 {
            return None;
        }
    }
    let header_end = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| position + 4)?;
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let content_length = header_text
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = socket.read(&mut temp).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&temp[..read]);
    }
    let body = &buffer[header_end..(header_end + content_length).min(buffer.len())];
    serde_json::from_slice(body).ok()
}

async fn write_response(socket: &mut TcpStream, chunks: &[String]) {
    let mut response = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
    );
    for chunk in chunks {
        response.push_str(chunk);
    }
    let _ = socket.write_all(response.as_bytes()).await;
}

impl StreamingServer {
    async fn start(scripts: Vec<Script>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let held: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let (shutdown, mut shutdown_rx) = tokio::sync::oneshot::channel();
        let requests_clone = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut index = 0usize;
            loop {
                let accepted = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    result = listener.accept() => result,
                };
                let Ok((mut socket, _)) = accepted else { break };
                let Some(request) = read_request(&mut socket).await else {
                    continue;
                };
                requests_clone.lock().unwrap().push(request);
                let (kind, chunks) = match scripts.get(index) {
                    Some(Script::Respond(chunks)) => (0u8, chunks.clone()),
                    Some(Script::RespondHold(chunks)) => (1, chunks.clone()),
                    Some(Script::Stall) => (2, Vec::new()),
                    None => (0, vec!["data: [DONE]\n\n".into()]),
                };
                index += 1;
                match kind {
                    0 => {
                        write_response(&mut socket, &chunks).await;
                        let _ = socket.shutdown().await;
                    }
                    1 => {
                        write_response(&mut socket, &chunks).await;
                        held.lock().unwrap().push(socket);
                    }
                    _ => {
                        held.lock().unwrap().push(socket);
                    }
                }
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            requests,
            shutdown,
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    fn stop(self) {
        let _ = self.shutdown.send(());
    }
}

fn sse(value: Value) -> String {
    format!("data: {}\n\n", value)
}

fn backend(base_url: &str) -> BackendConfig {
    BackendConfig {
        kind: BackendKind::Custom,
        base_url: Some(base_url.to_string()),
        api_key: None,
    }
}

fn model() -> ModelSpec {
    ModelSpec {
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
    }
}

// ─────────────────────────── session factories ────────────────────────────

/// One factory for every session in this file so the crash scenarios'
/// recovery sessions compute an identical `scope` to the crashed child's.
#[allow(clippy::too_many_arguments)]
fn harness_session(
    session_id: &str,
    workspace: &Path,
    store: &Path,
    base_url: &str,
    permission: ExecutionMode,
    sandbox: bool,
    history: Option<String>,
    sink: Arc<dyn EventSink>,
) -> Result<Arc<HarnessSession>, EngineError> {
    HarnessSession::new(SessionOptions {
        session_id: session_id.into(),
        project_root: workspace.to_path_buf(),
        main_checkout: None,
        backend: backend(base_url),
        model: model(),
        permission,
        effort: None,
        rules: Vec::new(),
        engine: vibe_protocol::EngineSettings {
            tools: None,
            hooks: None,
            skills: None,
            mcp: None,
            memory: None,
            browser: None,
            computer_use: None,
        },
        history,
        store_dir: store.to_path_buf(),
        sandbox,
        sink,
        client: None,
    })
}

/// Sandboxed session used by both the crashed child and the recovery side.
fn recovery_session(
    session_id: &str,
    workspace: &Path,
    store: &Path,
    base_url: &str,
    history: Option<String>,
    sink: Arc<dyn EventSink>,
) -> Result<Arc<HarnessSession>, EngineError> {
    harness_session(
        session_id,
        workspace,
        store,
        base_url,
        ExecutionMode::Full,
        true,
        history,
        sink,
    )
}

// ───────────────────────────── event helpers ──────────────────────────────

async fn recv_event(rx: &mut mpsc::UnboundedReceiver<EventMessage>) -> EventMessage {
    timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("timed out waiting for an event")
        .expect("event channel closed")
}

async fn collect_until_finished(
    rx: &mut mpsc::UnboundedReceiver<EventMessage>,
) -> Vec<EventMessage> {
    let mut events = Vec::new();
    loop {
        let event = recv_event(rx).await;
        let done = matches!(event, EventMessage::TurnFinished { .. });
        events.push(event);
        if done {
            break;
        }
    }
    events
}

async fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {path:?} to appear"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn finished<'a>(events: &'a [EventMessage]) -> &'a EventMessage {
    events
        .iter()
        .find(|event| matches!(event, EventMessage::TurnFinished { .. }))
        .expect("turn.finished event")
}

fn text_response(text: &str) -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"content": text}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 20, "completion_tokens": 4}})),
        "data: [DONE]\n\n".into(),
    ]
}

fn tool_call_response(id: &str, name: &str, arguments: &str) -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": arguments}}
        ]}}]})),
        sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})),
        "data: [DONE]\n\n".into(),
    ]
}

fn write_file_call(id: &str, path: &str, content: &str) -> Vec<String> {
    let arguments = json!({"path": path, "content": content}).to_string();
    tool_call_response(id, "write_file", &arguments)
}

fn run_shell_call(id: &str, arguments: Value) -> Vec<String> {
    tool_call_response(id, "run_shell", &arguments.to_string())
}

fn ask_user_call(id: &str, question: &str) -> Vec<String> {
    let arguments = json!({"question": question}).to_string();
    tool_call_response(id, "ask_user", &arguments)
}

/// One assistant message with TWO tool calls: read_file then write_file —
/// the read registers read-before-edit for the overwrite.
fn read_then_write_sse(read_id: &str, write_id: &str, path: &str, content: &str) -> Vec<String> {
    let read_arguments = json!({"path": path}).to_string();
    let write_arguments = json!({"path": path, "content": content}).to_string();
    vec![
        sse(json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": read_id, "type": "function", "function": {"name": "read_file", "arguments": read_arguments}},
            {"index": 1, "id": write_id, "type": "function", "function": {"name": "write_file", "arguments": write_arguments}}
        ]}}]})),
        sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 60, "completion_tokens": 12}})),
        "data: [DONE]\n\n".into(),
    ]
}

// ───────────────────────────── journal helpers ─────────────────────────────

fn journal_path(store: &Path, session_id: &str, turn_id: &str) -> PathBuf {
    journal::session_turns_dir(store, session_id).join(format!("{turn_id}.jsonl"))
}

fn journal_rows(store: &Path, session_id: &str, turn_id: &str) -> Vec<Value> {
    let path = journal_path(store, session_id, turn_id);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("journal {path:?} unreadable: {error}"));
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn journal_names(store: &Path, session_id: &str, turn_id: &str) -> Vec<String> {
    journal_rows(store, session_id, turn_id)
        .iter()
        .map(|row| row["event"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn latest_turn_id(store: &Path, session_id: &str) -> String {
    std::fs::read_to_string(journal::session_turns_dir(store, session_id).join("latest"))
        .expect("latest journal marker")
        .trim()
        .to_string()
}

fn snapshot_path(store: &Path, session_id: &str, turn_id: &str) -> PathBuf {
    journal::session_turns_dir(store, session_id).join(format!("{turn_id}.snapshot.json"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// The SessionHistory rows the sink most recently received (decoded JSON).
fn history_rows(json: &str) -> Vec<Value> {
    serde_json::from_str(json).expect("session history json")
}

// ─────────────────────── crash child plumbing ─────────────────────────────

const CHILD_ENV: &str = "VIBECODE_IT_CHILD";
const SCENARIO_ENV: &str = "VIBECODE_IT_SCENARIO";
const SESSION_ENV: &str = "VIBECODE_IT_SESSION";
const WORKSPACE_ENV: &str = "VIBECODE_IT_WORKSPACE";
const STORE_ENV: &str = "VIBECODE_IT_STORE";
const URL_ENV: &str = "VIBECODE_IT_URL";
const HISTORY_ENV: &str = "VIBECODE_IT_HISTORY";
const LOG_ENV: &str = "VIBECODE_IT_LOG";

/// Re-executed test binary in child mode. No-op when the env marker is
/// absent (the normal `cargo test` run); runs the child scenario and parks
/// until the parent SIGKILLs it when the marker is present.
#[test]
fn child_process_entry() {
    if std::env::var(CHILD_ENV).ok().as_deref() != Some("1") {
        return;
    }
    let code = run_child_role();
    std::process::exit(code);
}

fn run_child_role() -> i32 {
    let scenario = std::env::var(SCENARIO_ENV).unwrap_or_default();
    let log_path = std::env::var(LOG_ENV).unwrap_or_else(|_| "child.log".into());
    let log = |text: &str| {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let _ = writeln!(file, "{text}");
        }
    };
    log(&format!("child scenario={scenario} pid={}", std::process::id()));
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            log(&format!("runtime build failed: {error}"));
            return 1;
        }
    };
    let result = runtime.block_on(async {
        let session_id = std::env::var(SESSION_ENV).map_err(|e| e.to_string())?;
        let workspace = std::env::var(WORKSPACE_ENV).map_err(|e| e.to_string())?;
        let store = std::env::var(STORE_ENV).map_err(|e| e.to_string())?;
        let base_url = std::env::var(URL_ENV).map_err(|e| e.to_string())?;
        let history = std::env::var(HISTORY_ENV)
            .ok()
            .filter(|text| !text.trim().is_empty());
        let session = recovery_session(
            &session_id,
            Path::new(&workspace),
            Path::new(&store),
            &base_url,
            history,
            Arc::new(NoopEventSink),
        )
        .map_err(|error| format!("session create failed: {}", error.message()))?;
        let turn_result = |result: Result<String, EngineError>| {
            result.map(|_| ()).map_err(|error| error.message().to_string())
        };
        match scenario.as_str() {
            "plain-turn" => turn_result(
                session.start_turn("Continue the task".into(), None, None, None),
            ),
            "turn-with-tool" => turn_result(
                session.start_turn("Write the crash note".into(), None, None, None),
            ),
            "checkpoint-crash" => turn_result(
                session.start_turn("Overwrite existing.txt".into(), None, None, None),
            ),
            "background-job" => turn_result(
                session.start_turn("Run the background sleeper".into(), None, None, None),
            ),
            "compact-then-turn" => async {
                session
                    .compact(Some("preserve the API contract".into()))
                    .await
                    .map_err(|error| format!("compact failed: {}", error.message()))?;
                turn_result(session.start_turn("After compaction".into(), None, None, None))
            }
            .await,
            other => Err(format!("unknown scenario {other}")),
        }
    });
    match result {
        Ok(()) => {
            log("turn launched; parking until killed");
            // The sleep future must be constructed inside the runtime
            // context — an async block defers its creation to first poll.
            runtime.block_on(async {
                tokio::time::sleep(Duration::from_secs(120)).await;
            });
            0
        }
        Err(error) => {
            log(&format!("child error: {error}"));
            1
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_child(
    scenario: &str,
    session_id: &str,
    workspace: &Path,
    store: &Path,
    base_url: &str,
    history: Option<&str>,
    log: &Path,
) -> Child {
    let exe = std::env::current_exe().expect("test binary path");
    let stderr_log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .expect("child log file");
    let stdout_log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .expect("child log file");
    Command::new(exe)
        .arg("--exact")
        .arg("child_process_entry")
        .arg("--nocapture")
        .env(CHILD_ENV, "1")
        .env(SCENARIO_ENV, scenario)
        .env(SESSION_ENV, session_id)
        .env(WORKSPACE_ENV, workspace)
        .env(STORE_ENV, store)
        .env(URL_ENV, base_url)
        .env(HISTORY_ENV, history.unwrap_or(""))
        .env(LOG_ENV, log)
        .stdout(Stdio::from(stdout_log))
        .stderr(Stdio::from(stderr_log))
        .spawn()
        .expect("spawn crash child")
}

fn dump_child_log(log: &Path) -> String {
    std::fs::read_to_string(log).unwrap_or_else(|_| "<no child log>".into())
}

async fn wait_for_child_requests(
    server: &StreamingServer,
    count: usize,
    child: &mut Child,
    log: &Path,
) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("crash child exited early ({status}): {}", dump_child_log(log));
        }
        let requests = server.requests();
        if requests.len() >= count {
            return requests;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {count} provider requests (got {}); child log: {}",
            requests.len(),
            dump_child_log(log)
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn kill_child(child: &mut Child) {
    child.kill().expect("SIGKILL crash child");
    child.wait().expect("reap crash child");
}

// ─────────────────── 1. cancel mid-stream ─────────────────────────────────

#[tokio::test]
async fn cancel_mid_stream_finishes_cancelled_and_commits_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-cancel-stream";
    // First delta arrives, then the stream holds open — the turn is live.
    let server = StreamingServer::start(vec![Script::RespondHold(vec![sse(json!({
        "choices": [{"delta": {"content": "partial stream text"}}]
    }))])])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = harness_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        false,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();
    let turn_id = session
        .start_turn("Say something long".into(), None, None, None)
        .unwrap();

    // Wait until the model is genuinely streaming, then cancel.
    let mut events = Vec::new();
    loop {
        let event = recv_event(&mut rx).await;
        let streaming = matches!(
            &event,
            EventMessage::TextDelta { text } if text == "partial stream text"
        );
        events.push(event);
        if streaming {
            break;
        }
    }
    assert!(session.cancel(), "cancel must be accepted while a turn runs");
    loop {
        let event = recv_event(&mut rx).await;
        let done = matches!(event, EventMessage::TurnFinished { .. });
        events.push(event);
        if done {
            break;
        }
    }

    // Terminal state: cancelled.
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { reason, outcome: Some(TurnOutcome::Cancelled) }
            if reason == "cancelled"
    ));
    // The partial stream never became an assistant message.
    assert!(!events
        .iter()
        .any(|event| matches!(event, EventMessage::MessageAssistant { .. })));

    // Journal truth: start → safe point → blocked → finish(cancelled).
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec!["turn.start", "safe_point", "resume.blocked", "turn.finish"]
    );
    let rows = journal_rows(&store, session_id, &turn_id);
    assert_eq!(rows[0]["pid"], json!(std::process::id()));
    assert_eq!(rows[3]["reason"], "cancelled");
    assert_eq!(rows[3]["outcome"], "cancelled");

    // Conversation truth: the interrupted turn committed nothing.
    let history = history_rows(&session.history_json().unwrap());
    assert!(history.is_empty(), "cancelled turn must not commit its messages");

    // No resume: this session is not sandboxed, and even a fresh sandboxed
    // session on the same store must not offer the cancelled turn.
    let error = session.resume_turn(Some(turn_id.clone())).unwrap_err();
    assert_eq!(error.code(), "invalid_state");
    let after = recovery_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        Arc::new(NoopEventSink),
    )
    .unwrap();
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec!["turn.start", "safe_point", "resume.blocked", "turn.finish"],
        "reconcile must not touch a finished journal"
    );
    assert!(after.resumable_turn_id().is_none());
    assert!(after.resume_turn(Some(turn_id)).is_err());
    server.stop();
}

// ─────────────────── 2. cancel mid-tool ───────────────────────────────────

#[tokio::test]
async fn cancel_mid_tool_records_error_result_and_uncommitted_turn() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-cancel-tool";
    let marker = workspace.join("marker.txt");
    let server = StreamingServer::start(vec![Script::Respond(run_shell_call(
        "call_slow",
        json!({"command": "touch marker.txt; sleep 30"}),
    ))])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = harness_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        false,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();
    let turn_id = session
        .start_turn("Run the blocking command".into(), None, None, None)
        .unwrap();

    // Wait until the tool is provably executing (its shell wrote the marker),
    // then cancel — mid-tool, not before it.
    let mut events = Vec::new();
    loop {
        let event = recv_event(&mut rx).await;
        let started = matches!(
            &event,
            EventMessage::ToolStarted { name, .. } if name == "run_shell"
        );
        events.push(event);
        if started {
            break;
        }
    }
    wait_for_file(&marker).await;
    assert!(session.cancel());
    let rest = collect_until_finished(&mut rx).await;
    events.extend(rest);

    // Tool result is an explicit error; the shell child was stopped.
    let tool_result = events
        .iter()
        .find_map(|event| match event {
            EventMessage::ToolResult { invocation, result } if invocation.name == "run_shell" => {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("run_shell tool result");
    assert!(tool_result.is_error);
    assert!(tool_result
        .content
        .contains("Command cancelled and was stopped."));
    assert_eq!(tool_result.shell_exit_code, Some(130));
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { reason, outcome: Some(TurnOutcome::Cancelled) }
            if reason == "cancelled"
    ));

    // Journal boundary: the tool started, the cancel blocked resume BEFORE
    // the tool result was recorded, and the finish row closed the turn.
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec![
            "turn.start",
            "safe_point",
            "tool.start",
            "resume.blocked",
            "tool.result",
            "turn.finish"
        ]
    );
    let rows = journal_rows(&store, session_id, &turn_id);
    assert_eq!(rows[2]["callId"], "call_slow");
    assert_eq!(rows[4]["callId"], "call_slow");
    assert_eq!(rows[4]["isError"], true);
    assert_eq!(rows[5]["reason"], "cancelled");

    // The conversation is uncommitted, but the tool's disk effect is real
    // and stays (checkpoint restore, not cancel, is the rewind mechanism).
    let history = history_rows(&session.history_json().unwrap());
    assert!(history.is_empty());
    assert!(marker.exists());

    // No resume from the cancelled tool turn.
    let after = recovery_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        Arc::new(NoopEventSink),
    )
    .unwrap();
    assert!(after.resumable_turn_id().is_none());
    assert!(after.resume_turn(Some(turn_id)).is_err());
    server.stop();
}

// ─────────────────── 3. cancel mid-approval ───────────────────────────────

#[tokio::test]
async fn cancel_mid_approval_settles_deny_and_cancels_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-cancel-approval";
    let server = StreamingServer::start(vec![Script::Respond(run_shell_call(
        "call_shell",
        json!({"command": "echo hi"}),
    ))])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = harness_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Ask,
        false,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();
    let turn_id = session
        .start_turn("say hi".into(), None, None, None)
        .unwrap();

    // The approval row is pending when the cancel lands.
    let approval_id = loop {
        let event = recv_event(&mut rx).await;
        if let EventMessage::ApprovalRequested { id, tool_name, .. } = event {
            assert_eq!(tool_name, "run_shell");
            break id;
        }
    };
    assert!(session.cancel());
    let events = collect_until_finished(&mut rx).await;

    // The pending approval settles deny and cannot be approved after the fact.
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::ApprovalSettled { id, decision }
            if id == &approval_id && *decision == ApprovalDecision::Deny
    )));
    assert!(!session.resolve_approval(&approval_id, ApprovalDecision::Once));
    // The denied tool surfaces as an error result — the command never ran.
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::ToolResult { invocation, result }
            if invocation.name == "run_shell"
                && result.is_error
                && result.content.contains("Permission denied: User denied")
    )));
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { reason, outcome: Some(TurnOutcome::Cancelled) }
            if reason == "cancelled"
    ));

    // Journal truth. Note the finding: the journal records tool.start /
    // tool.result but no approval.requested / approval.settled rows — the
    // engine never calls TurnJournal::record_approval_requested/settled, so
    // the durable journal cannot show what an interrupted approval did.
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec![
            "turn.start",
            "safe_point",
            "tool.start",
            "resume.blocked",
            "tool.result",
            "turn.finish"
        ]
    );
    let rows = journal_rows(&store, session_id, &turn_id);
    assert_eq!(rows[4]["isError"], true);
    assert_eq!(rows[5]["reason"], "cancelled");

    let history = history_rows(&session.history_json().unwrap());
    assert!(history.is_empty());
    let after = recovery_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        Arc::new(NoopEventSink),
    )
    .unwrap();
    assert!(after.resumable_turn_id().is_none());
    assert!(after.resume_turn(Some(turn_id)).is_err());
    server.stop();
}

// ─────────────── 3b. approval idle timeout (W6) ───────────────────────────

#[tokio::test]
async fn unanswered_approval_expires_fail_closed_with_honest_error() {
    // W6 sibling of cancel-mid-approval: an approval nobody answers must
    // not hang the turn — or a detached background subagent job — forever.
    // The bounded wait settles deny fail-closed, and the model-facing
    // result says the approval TIMED OUT; it must not claim the user
    // denied it.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-approval-timeout";
    let server = StreamingServer::start(vec![Script::Respond(run_shell_call(
        "call_shell",
        json!({"command": "echo hi"}),
    ))])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = harness_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Ask,
        false,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();
    session
        .interaction()
        .set_approval_timeout(Duration::from_millis(150));
    let _turn_id = session
        .start_turn("say hi".into(), None, None, None)
        .unwrap();

    // Nobody answers. The wait must settle on its own — bounded.
    let events = collect_until_finished(&mut rx).await;

    // The row settled deny (fail-closed) and cannot be answered late.
    let approval_id = events
        .iter()
        .find_map(|event| match event {
            EventMessage::ApprovalRequested { id, tool_name, .. } if tool_name == "run_shell" => {
                Some(id.clone())
            }
            _ => None,
        })
        .expect("run_shell approval row");
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::ApprovalSettled { id, decision: ApprovalDecision::Deny }
            if id == &approval_id
    )));
    assert!(!session.resolve_approval(&approval_id, ApprovalDecision::Once));

    // The expiry is reported honestly: an Info event says the approval
    // timed out — not that the user dismissed it.
    assert!(
        events.iter().any(|event| matches!(
            event,
            EventMessage::Info { message } if message.contains("timed out")
        )),
        "a timeout must raise an explicit expiry event: {events:?}"
    );
    // The tool result tells the model the truth: timed out, not user-denied.
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::ToolResult { invocation, result }
            if invocation.name == "run_shell"
                && result.is_error
                && result.content.contains("timed out")
                && !result.content.contains("User denied")
    )));
    // The turn itself finishes (the denial is a tool error, not a cancel).
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { outcome: Some(TurnOutcome::Completed), .. }
    ));
    server.stop();
}

// ─────────────────── 4. cancel mid-question ────────────────────────────────

#[tokio::test]
async fn cancel_mid_question_settles_fail_closed_and_uncommits() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-cancel-question";
    let server = StreamingServer::start(vec![Script::Respond(ask_user_call(
        "call_ask",
        "Red or blue?",
    ))])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = harness_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Ask,
        false,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();
    let turn_id = session
        .start_turn("ask me the question".into(), None, None, None)
        .unwrap();

    let question_id = loop {
        let event = recv_event(&mut rx).await;
        if let EventMessage::QuestionAsked { id, question, .. } = event {
            assert_eq!(question, "Red or blue?");
            break id;
        }
    };
    assert!(session.cancel());
    let events = collect_until_finished(&mut rx).await;

    // T12: cancel settles the question deterministically as "cancelled
    // before the user answered" — the previous empty-string settle ("User
    // dismissed … Proceed with best judgment") was a fail-open race that
    // blamed the user and let the turn continue.
    let tool_result = events
        .iter()
        .find_map(|event| match event {
            EventMessage::ToolResult { invocation, result } if invocation.name == "ask_user" => {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("ask_user tool result");
    assert!(tool_result.is_error);
    assert!(tool_result
        .content
        .contains("ask_user: cancelled before the user answered."));
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { reason, outcome: Some(TurnOutcome::Cancelled) }
            if reason == "cancelled"
    ));
    // The settled question row is gone — no late answer can resurrect it.
    assert!(!session.answer_question(&question_id, "blue".into()));

    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec![
            "turn.start",
            "safe_point",
            "tool.start",
            "resume.blocked",
            "tool.result",
            "turn.finish"
        ]
    );
    let history = history_rows(&session.history_json().unwrap());
    assert!(history.is_empty());
    let after = recovery_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        Arc::new(NoopEventSink),
    )
    .unwrap();
    assert!(after.resumable_turn_id().is_none());
    assert!(after.resume_turn(Some(turn_id)).is_err());
    server.stop();
}

// ─────────────────── 5. process kill mid-turn (the crash path) ─────────────

#[tokio::test]
async fn process_kill_mid_turn_reconciles_journal_and_resumes_without_replay() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-crash-mid-turn";
    let log = temp.path().join("child.log");
    // The child's turn request stalls forever; the recovery session's resume
    // request is answered.
    let server = StreamingServer::start(vec![
        Script::Stall,
        Script::Respond(text_response("Resumed answer")),
    ])
    .await;
    let mut child = spawn_child(
        "plain-turn",
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        &log,
    );
    wait_for_child_requests(&server, 1, &mut child, &log).await;

    // Mid-turn crash state: a live journal with a safe point and NO terminal
    // row, plus an intact snapshot.
    let turn_id = latest_turn_id(&store, session_id);
    assert!(!turn_id.is_empty());
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec!["turn.start", "safe_point"]
    );
    let snapshot_bytes = std::fs::read(snapshot_path(&store, session_id, &turn_id))
        .expect("crash snapshot must survive the process death");
    let rows = journal_rows(&store, session_id, &turn_id);
    assert_eq!(rows[1]["snapshotSha256"], json!(sha256_hex(&snapshot_bytes)));

    // Real process death: SIGKILL, no cleanup handlers, no journal writes.
    kill_child(&mut child);

    // The recovery session reconciles the dead process's journal…
    let (tx, mut rx) = mpsc::unbounded_channel();
    let recovery = recovery_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec!["turn.start", "safe_point", "turn.interrupted"]
    );
    let rows = journal_rows(&store, session_id, &turn_id);
    assert_eq!(rows[2]["reconciledByPid"], json!(std::process::id()));

    // …and offers exactly this safe point for resume.
    assert_eq!(recovery.resumable_turn_id().as_deref(), Some(turn_id.as_str()));
    let resumed_id = recovery.resume_turn(Some(turn_id.clone())).unwrap();
    assert_ne!(resumed_id, turn_id);

    // The resume continues the turn: no user message replayed, one provider
    // request carrying the pre-crash conversation, and a clean completion.
    let events = collect_until_finished(&mut rx).await;
    assert!(events
        .iter()
        .any(|event| matches!(event, EventMessage::TurnStarted { .. })));
    assert!(!events
        .iter()
        .any(|event| matches!(event, EventMessage::MessageUser { .. })));
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::TextDelta { text } if text == "Resumed answer"
    )));
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { outcome: Some(TurnOutcome::Completed), .. }
    ));
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "resume must make exactly one new request");
    let messages = requests[1]["messages"].as_array().unwrap();
    let user_messages: Vec<&Value> = messages
        .iter()
        .filter(|message| message["role"] == "user")
        .collect();
    assert_eq!(user_messages.len(), 1);
    assert_eq!(user_messages[0]["content"], "Continue the task");

    // The recovery point is consumed: turn.resumed recorded, snapshot
    // cleaned up, no second resume possible.
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec!["turn.start", "safe_point", "turn.interrupted", "turn.resumed"]
    );
    assert!(!snapshot_path(&store, session_id, &turn_id).exists());
    let resumed_rows = journal_rows(&store, session_id, &resumed_id);
    assert_eq!(
        resumed_rows
            .iter()
            .map(|row| row["event"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["turn.start", "safe_point", "turn.finish"]
    );
    assert!(recovery.resumable_turn_id().is_none());
    assert!(recovery.resume_turn(Some(turn_id)).is_err());
    server.stop();
}

// ─────────────────── 6. kill after a safe point, before the next ──────────

#[tokio::test]
async fn process_kill_after_safe_point_keeps_snapshot_intact_and_resumes_from_it() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-crash-after-tool";
    let log = temp.path().join("child.log");
    let server = StreamingServer::start(vec![
        // Iteration 1: the model writes a file; the tool really executes.
        Script::Respond(write_file_call(
            "call_write",
            "crash-note.txt",
            "written-by-model",
        )),
        // Iteration 2's request stalls — the kill lands between safe points.
        Script::Stall,
        Script::Respond(text_response("Resumed after tool")),
    ])
    .await;
    let mut child = spawn_child(
        "turn-with-tool",
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        &log,
    );
    wait_for_child_requests(&server, 2, &mut child, &log).await;

    // The tool's effect is on disk and the journal shows both safe points
    // with the tool boundary between them.
    let note = workspace.join("crash-note.txt");
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "written-by-model");
    let turn_id = latest_turn_id(&store, session_id);
    let names = journal_names(&store, session_id, &turn_id);
    assert_eq!(
        names,
        vec![
            "turn.start",
            "safe_point",
            "tool.start",
            "tool.result",
            "safe_point"
        ]
    );
    let rows = journal_rows(&store, session_id, &turn_id);
    assert_eq!(rows[4]["iteration"], 2);
    assert_eq!(rows[3]["isError"], false);
    assert_eq!(rows[3]["mutatedPaths"], json!(["crash-note.txt"]));

    // The second safe point's snapshot is intact and matches its digest.
    let snapshot_bytes = std::fs::read(snapshot_path(&store, session_id, &turn_id)).unwrap();
    assert_eq!(rows[4]["snapshotSha256"], json!(sha256_hex(&snapshot_bytes)));
    let snapshot: Value = serde_json::from_slice(&snapshot_bytes).unwrap();
    assert_eq!(snapshot["iteration"], 2);
    let snapshot_messages = snapshot["messages"].as_array().unwrap();
    assert_eq!(snapshot_messages.len(), 3);
    assert_eq!(snapshot_messages[0]["role"], "user");
    assert_eq!(snapshot_messages[0]["content"], "Write the crash note");
    assert_eq!(snapshot_messages[1]["toolCalls"][0]["name"], "write_file");
    assert_eq!(snapshot_messages[2]["role"], "tool");
    assert!(snapshot_messages[2]["content"]
        .as_str()
        .unwrap()
        .contains("Wrote"));

    kill_child(&mut child);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let recovery = recovery_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();
    assert_eq!(
        journal_names(&store, session_id, &turn_id).last().unwrap(),
        "turn.interrupted"
    );
    assert_eq!(recovery.resumable_turn_id().as_deref(), Some(turn_id.as_str()));

    // Resume from the SECOND safe point: the tool result travels with the
    // conversation, so the model is told the work is done — never asked to
    // redo it.
    recovery.resume_turn(Some(turn_id.clone())).unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(!events
        .iter()
        .any(|event| matches!(event, EventMessage::MessageUser { .. })));
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { outcome: Some(TurnOutcome::Completed), .. }
    ));
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let messages = requests[2]["messages"].as_array().unwrap();
    let tool_results: Vec<&Value> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(tool_results.len(), 1);
    assert!(tool_results[0]["content"]
        .as_str()
        .unwrap()
        .contains("Wrote"));
    assert_eq!(
        std::fs::read_to_string(&note).unwrap(),
        "written-by-model",
        "resume must not re-execute the completed tool"
    );
    assert_eq!(
        journal_names(&store, session_id, &turn_id).last().unwrap(),
        "turn.resumed"
    );
    assert!(recovery.resumable_turn_id().is_none());
    server.stop();
}

// ─────────────────── 7. background job interrupted ───────────────────────

#[tokio::test]
async fn background_job_interrupt_repairs_history_rows_and_documents_the_gap() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-crash-bgjob";
    let log = temp.path().join("child.log");
    let server = StreamingServer::start(vec![
        Script::Respond(run_shell_call(
            "call_bg",
            json!({"command": "sleep 15", "background": true}),
        )),
        Script::Stall,
    ])
    .await;
    let mut child = spawn_child(
        "background-job",
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        &log,
    );
    // Request 1 starts the background job; request 2 stalls with the job
    // still running — the kill lands mid-job.
    wait_for_child_requests(&server, 2, &mut child, &log).await;
    kill_child(&mut child);

    // FINDING (reported, not hidden): the harness only persists TERMINAL job
    // rows at end-of-turn, so a job still running at process death leaves no
    // durable record at all — the Jobs surface shows nothing after restart.
    // The running→failed repair path has no in-harness producer of
    // "running" rows; it exists for desk/sidecar-written history files.
    let jobs_path = workspace
        .join(".vibecoder")
        .join("jobs")
        .join(format!("{session_id}.json"));
    assert!(
        !jobs_path.exists(),
        "the harness must not fabricate a durable record it never wrote"
    );

    // Plant a running row exactly as the desk writes that file format, then
    // verify the session-start repair: running → failed + interrupted note,
    // persisted back to disk.
    let planted = jobhistory::DeskJobRecord {
        id: "job-planted".into(),
        kind: "shell".into(),
        status: "running".into(),
        command: "long job".into(),
        output: "partial output".into(),
        exit_code: None,
        started_at: "2026-01-01T00:00:00Z".into(),
        finished_at: None,
    };
    assert!(jobhistory::save(&[planted], &workspace, session_id));
    let recovery = recovery_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        Arc::new(NoopEventSink),
    )
    .unwrap();
    let jobs = recovery.list_jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["status"], "failed");
    assert!(jobs[0]["output"]
        .as_str()
        .unwrap()
        .contains("[interrupted when VibeCode3 closed]"));
    assert!(!jobs[0]["finishedAt"].is_null());
    let repaired = jobhistory::load(&workspace, session_id);
    assert_eq!(repaired.len(), 1);
    assert_eq!(repaired[0].status, "failed");
    assert!(repaired[0]
        .output
        .contains("[interrupted when VibeCode3 closed]"));

    // The crashed turn itself is still resumable: the background-start tool
    // result precedes the last safe point, so recovery keeps its promise.
    let turn_id = latest_turn_id(&store, session_id);
    assert_eq!(
        journal_names(&store, session_id, &turn_id).last().unwrap(),
        "turn.interrupted"
    );
    assert_eq!(recovery.resumable_turn_id().as_deref(), Some(turn_id.as_str()));
    server.stop();
}

// ─────────────────── 8. steer during an active turn ───────────────────────

#[tokio::test]
async fn steer_during_active_turn_drains_into_the_next_model_request() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-steer";
    let marker = workspace.join("steer-marker.txt");
    let server = StreamingServer::start(vec![
        Script::Respond(run_shell_call(
            "call_slow",
            json!({"command": "touch steer-marker.txt; sleep 5"}),
        )),
        Script::Respond(text_response("Steered onward.")),
    ])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = harness_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        false,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();

    // Steering without an active turn fails closed.
    assert!(session.steer("no turn yet".into()).is_err());

    let turn_id = session
        .start_turn("Run then wait".into(), None, None, None)
        .unwrap();
    loop {
        let event = recv_event(&mut rx).await;
        if matches!(event, EventMessage::ToolStarted { .. }) {
            break;
        }
    }
    wait_for_file(&marker).await;

    // Steer mid-tool; blank steers are rejected.
    session.steer("Use the blue widget instead".into()).unwrap();
    assert!(session.steer("   ".into()).is_err());

    let events = collect_until_finished(&mut rx).await;
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { reason, outcome: Some(TurnOutcome::Completed) }
            if reason == "stop"
    ));
    // The steer drained into the conversation as a user message…
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::MessageUser { content, .. } if content == "Use the blue widget instead"
    )));
    // …the model saw it in the NEXT iteration, after the tool result…
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let first = requests[0]["messages"].as_array().unwrap();
    assert!(!first
        .iter()
        .any(|message| message["content"] == "Use the blue widget instead"));
    let second = requests[1]["messages"].as_array().unwrap();
    let tool_index = second
        .iter()
        .position(|message| message["role"] == "tool")
        .expect("tool result in iteration 2");
    let steer_index = second
        .iter()
        .position(|message| message["content"] == "Use the blue widget instead")
        .expect("steer in iteration 2");
    assert!(steer_index > tool_index, "steer must follow the tool result");
    assert_eq!(
        second[steer_index]["role"], "user",
        "the steer must reach the model as a user message"
    );
    // No reasoning in this turn → no replay row; the steer rides alone.
    assert!(!second.iter().any(|message| message["content"]
        .as_str()
        .unwrap_or_default()
        .starts_with("<system-reminder>")));
    // …and the committed history keeps it.
    let history = history_rows(&session.history_json().unwrap());
    assert!(history
        .iter()
        .any(|message| message["content"] == "Use the blue widget instead"));

    // Steering poisons resume: the journal records resume.blocked before the
    // turn completed, so this turn can never be offered as a safe point.
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec![
            "turn.start",
            "safe_point",
            "tool.start",
            "resume.blocked",
            "tool.result",
            "safe_point",
            "turn.finish"
        ]
    );
    server.stop();
}

// ─────────────────── 9. compaction + interruption ──────────────────────────

// ─────────────── 8b. steer replays the turn's own reasoning ───────────────

#[tokio::test]
async fn steered_turn_replays_this_turns_reasoning_before_the_steer() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-steer-reasoning";
    let marker = workspace.join("steer-reasoning-marker.txt");
    // llama.cpp-family servers strip `reasoning_content` from prior assistant
    // rows (proven live against Unsloth Studio, 2027-01), so a user comment on
    // "what you were just thinking" would land in a context that never
    // contained the thinking. The harness must replay the turn's own reasoning
    // as a wire-only <system-reminder> row BEFORE the steer drains.
    let reasoning_text =
        "The user wants the widget aligned to the LEFT edge, not centered.";
    let shell_args = json!({"command": "touch steer-reasoning-marker.txt; sleep 5"}).to_string();
    let server = StreamingServer::start(vec![
        Script::Respond(vec![
            sse(json!({"choices": [{"delta": {"reasoning_content": reasoning_text}}]})),
            sse(json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_slow", "type": "function", "function": {"name": "run_shell", "arguments": shell_args}}
            ]}}]})),
            sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})),
            "data: [DONE]\n\n".into(),
        ]),
        Script::Respond(text_response("Steered with continuity.")),
    ])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = harness_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        false,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();

    session
        .start_turn("Align the widget".into(), None, None, None)
        .unwrap();
    loop {
        let event = recv_event(&mut rx).await;
        if matches!(event, EventMessage::ToolStarted { .. }) {
            break;
        }
    }
    wait_for_file(&marker).await;
    // The user comments on what the model was just thinking about.
    session
        .steer("Why are you not keeping it left-aligned like you were thinking?".into())
        .unwrap();

    let events = collect_until_finished(&mut rx).await;
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { reason, outcome: Some(TurnOutcome::Completed) }
            if reason == "stop"
    ));

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let first = requests[0]["messages"].as_array().unwrap();
    // The first request predates any reasoning: no replay row.
    assert!(!first.iter().any(|message| message["content"]
        .as_str()
        .unwrap_or_default()
        .starts_with("<system-reminder>")));
    let second = requests[1]["messages"].as_array().unwrap();
    let reminder_index = second
        .iter()
        .position(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("<system-reminder>")
        })
        .expect("the turn's reasoning must be replayed before the steer");
    let reminder = second[reminder_index]["content"].as_str().unwrap();
    assert!(
        reminder.contains(reasoning_text),
        "the replay carries the turn's own thinking verbatim: {reminder}"
    );
    let tool_index = second
        .iter()
        .position(|message| message["role"] == "tool")
        .expect("tool result in iteration 2");
    let steer_index = second
        .iter()
        .position(|message| {
            message["role"] == "user"
                && message["content"] == "Why are you not keeping it left-aligned like you were thinking?"
        })
        .expect("steer in iteration 2");
    assert!(
        reminder_index < steer_index && tool_index < steer_index,
        "replay and tool result must both precede the steer: reminder={reminder_index} tool={tool_index} steer={steer_index}"
    );

    // The replay is wire-only for the UI: no MessageUser event for it, but it
    // stays in the committed history because the model really saw it.
    assert!(!events.iter().any(|event| matches!(
        event,
        EventMessage::MessageUser { content, .. } if content.starts_with("<system-reminder>")
    )));
    let history = history_rows(&session.history_json().unwrap());
    assert!(history.iter().any(|message| message["content"]
        .as_str()
        .unwrap_or_default()
        .starts_with("<system-reminder>")));
    // The reasoning itself is still on the assistant row too (cloud servers
    // that honor reasoning_content get both).
    assert!(history.iter().any(|message| message["role"] == "assistant"
        && message["reasoningContent"] == json!(reasoning_text)));
}

#[tokio::test]
async fn compaction_boundary_survives_process_death_and_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-crash-compact";
    let log = temp.path().join("child.log");
    let history_messages: Vec<ChatMessage> = (0..4)
        .flat_map(|index| {
            [
                ChatMessage::user(format!(
                    "OLD-REQUEST-{index}: do a long multi-step task number {index} with many details"
                )),
                ChatMessage::assistant(format!(
                    "OLD-ANSWER-{index}: completed step {index} and recorded the result"
                )),
            ]
        })
        .collect();
    let history = PortableHistory::encode(&history_messages).unwrap();
    let server = StreamingServer::start(vec![
        Script::Respond(text_response("MODEL SUMMARY")),
        Script::Stall,
        Script::Respond(text_response("Resumed post-compact")),
    ])
    .await;
    let mut child = spawn_child(
        "compact-then-turn",
        session_id,
        &workspace,
        &store,
        &server.base_url,
        Some(&history),
        &log,
    );
    // Request 1 = compaction summarizer, request 2 = the turn that crashes.
    wait_for_child_requests(&server, 2, &mut child, &log).await;
    let turn_id = latest_turn_id(&store, session_id);
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec!["turn.start", "safe_point"]
    );
    kill_child(&mut child);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let recovery = recovery_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();
    assert_eq!(
        journal_names(&store, session_id, &turn_id).last().unwrap(),
        "turn.interrupted"
    );
    assert_eq!(recovery.resumable_turn_id().as_deref(), Some(turn_id.as_str()));
    recovery.resume_turn(Some(turn_id.clone())).unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(!events
        .iter()
        .any(|event| matches!(event, EventMessage::MessageUser { .. })));
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { outcome: Some(TurnOutcome::Completed), .. }
    ));

    // The compacted boundary is exactly what recovery restores: the summary,
    // the preserved-focus note, the kept suffix — and none of the dropped
    // prefix. The crash did not reset compaction.
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let messages = requests[2]["messages"].as_array().unwrap();
    let all_content = messages
        .iter()
        .map(|message| message["content"].as_str().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_content.contains("[Compacted: "),
        "compaction boundary missing from the resumed request"
    );
    assert!(all_content.contains("MODEL SUMMARY"));
    assert!(all_content.contains("User asked to preserve: preserve the API contract"));
    assert!(all_content.contains("OLD-REQUEST-3"));
    assert!(
        !all_content.contains("OLD-REQUEST-0"),
        "the compacted-away prefix must not resurrect through recovery"
    );
    let after_compaction: Vec<&Value> = messages
        .iter()
        .filter(|message| message["role"] == "user" && message["content"] == "After compaction")
        .collect();
    assert_eq!(after_compaction.len(), 1);
    assert_eq!(
        journal_names(&store, session_id, &turn_id).last().unwrap(),
        "turn.resumed"
    );
    server.stop();
}

// ─────────────────── 10. checkpoint restore + journal interplay ────────────

#[tokio::test]
async fn checkpoint_restore_blocks_resume_and_disk_matches_restored_files() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let existing = workspace.join("existing.txt");
    std::fs::write(&existing, "before-crash\n").unwrap();
    let session_id = "s-crash-checkpoint";
    let log = temp.path().join("child.log");
    let server = StreamingServer::start(vec![
        Script::Respond(read_then_write_sse(
            "call_read",
            "call_write",
            "existing.txt",
            "overwritten-by-model",
        )),
        Script::Stall,
        Script::Respond(text_response("Continued after restore")),
    ])
    .await;
    let mut child = spawn_child(
        "checkpoint-crash",
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        &log,
    );
    wait_for_child_requests(&server, 2, &mut child, &log).await;

    // The crash turn really overwrote the file; the journal shows the full
    // read→write boundary and a clean last safe point.
    assert_eq!(
        std::fs::read_to_string(&existing).unwrap(),
        "overwritten-by-model"
    );
    let turn_id = latest_turn_id(&store, session_id);
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec![
            "turn.start",
            "safe_point",
            "tool.start",
            "tool.result",
            "tool.start",
            "tool.result",
            "safe_point"
        ]
    );
    let rows = journal_rows(&store, session_id, &turn_id);
    let call_ids: Vec<&str> = rows
        .iter()
        .filter(|row| row["event"] == "tool.start")
        .map(|row| row["callId"].as_str().unwrap())
        .collect();
    assert_eq!(call_ids, vec!["call_read", "call_write"]);

    kill_child(&mut child);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let recovery = recovery_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        Arc::new(ChannelSink(tx)),
    )
    .unwrap();
    assert_eq!(recovery.resumable_turn_id().as_deref(), Some(turn_id.as_str()));

    // The checkpoint tells the truth about the file: before/after/dirty.
    let checkpoints = recovery.list_checkpoints();
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].files.len(), 1);
    let file = &checkpoints[0].files[0];
    assert!(file.path.ends_with("existing.txt"));
    assert_eq!(file.before, "before-crash\n");
    assert_eq!(file.after, "overwritten-by-model");
    assert!(file.changed);

    // Restoring it: the journal blocks the (now stale) resume path, and the
    // disk shows exactly what was restored — not the checkpoint's claim.
    let (restored_id, rewound) = recovery.restore_checkpoint(None, false).unwrap();
    assert_eq!(restored_id, turn_id);
    assert!(rewound.is_none(), "no rewind requested, no conversation claim");
    assert_eq!(
        std::fs::read_to_string(&existing).unwrap(),
        "before-crash\n",
        "restored files must match the disk"
    );
    let mut saw_restore_info = false;
    while let Ok(event) = rx.try_recv() {
        if let EventMessage::Info { message } = event {
            if message.contains("Restored checkpoint") {
                saw_restore_info = true;
            }
        }
    }
    assert!(saw_restore_info);
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec![
            "turn.start",
            "safe_point",
            "tool.start",
            "tool.result",
            "tool.start",
            "tool.result",
            "safe_point",
            "turn.interrupted",
            "resume.blocked"
        ]
    );
    // Blocked means blocked: no resumable safe point, resume refused, and
    // the stale recovery point can never be offered again.
    assert!(recovery.resumable_turn_id().is_none());
    let error = recovery.resume_turn(Some(turn_id.clone())).unwrap_err();
    assert_eq!(error.code(), "invalid_state");
    assert!(journal::resumable(
        &store,
        session_id,
        &recovery.recovery_scope(),
        Some(&turn_id)
    )
    .is_none());
    assert!(recovery.list_checkpoints()[0].restored);

    // The session is not wedged after the restore: a fresh turn runs.
    recovery
        .start_turn("Continue clean".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(matches!(
        finished(&events),
        EventMessage::TurnFinished { outcome: Some(TurnOutcome::Completed), .. }
    ));
    let requests = server.requests();
    let messages = requests[2]["messages"].as_array().unwrap();
    let user_messages: Vec<&Value> = messages
        .iter()
        .filter(|message| message["role"] == "user")
        .collect();
    assert_eq!(user_messages.len(), 1);
    assert_eq!(user_messages[0]["content"], "Continue clean");
    server.stop();
}

// ─────────────────── 11. in-process drop is not death (fail-closed) ───────

#[tokio::test]
async fn dropping_a_session_in_process_is_not_treated_as_process_death() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-drop";
    let server = StreamingServer::start(vec![Script::Stall]).await;
    let session = harness_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        true,
        None,
        Arc::new(NoopEventSink),
    )
    .unwrap();
    let turn_id = session
        .start_turn("Continue the task".into(), None, None, None)
        .unwrap();
    wait_for_requests(&server, 1).await;

    // Dropping the caller's Arc is not a crash: the spawned turn task holds
    // its own reference and the journal's owner pid is still alive.
    drop(session);
    let after = recovery_session(
        session_id,
        &workspace,
        &store,
        &server.base_url,
        None,
        Arc::new(NoopEventSink),
    )
    .unwrap();
    // No reconcile ran (same pid owns the journal) and no turn.interrupted
    // boundary was fabricated, so no resume is offered — fail-closed.
    assert_eq!(
        journal_names(&store, session_id, &turn_id),
        vec!["turn.start", "safe_point"]
    );
    assert!(after.resumable_turn_id().is_none());
    assert!(after.resume_turn(Some(turn_id)).is_err());
    server.stop();
}

async fn wait_for_requests(server: &StreamingServer, count: usize) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let requests = server.requests();
        if requests.len() >= count {
            return requests;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {count} provider requests"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
