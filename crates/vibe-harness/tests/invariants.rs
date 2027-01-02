//! P3 engine-invariant integration tests (truth-audit prep, fix-list item 9).
//!
//! Every test here drives a live-path behavior that was implemented and
//! documented but never exercised by a test before the audit:
//!
//!   • the non-streaming JSON fallback (`parse_non_streaming_response`);
//!   • the `reasoning` / `thinking` SSE alias shapes;
//!   • the `usage` event with the model-reported token counts;
//!   • `checkpoint.list` rows carrying real `before`/`after`/`changed` data;
//!   • `restore_checkpoint(None, true)` rewind returning the restored
//!     history (the shell emits it as `session.rewound`);
//!   • the SKILL.md model-invocation toggle persisting on disk;
//!   • proactive compaction firing before the request once the active
//!     context estimate crosses `trigger_tokens`;
//!   • the explicit "Hooks are not yet available" settings rejection.
//!
//! The mocks are raw HTTP over real TCP sockets like `session.rs`, but each
//! canned response is the full HTTP response (status line, headers, body)
//! written verbatim so a test can serve non-SSE JSON bodies.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};
use vibe_harness::conversation::{ChatMessage, PortableHistory};
use vibe_harness::engine::{EventSink, HarnessSession, SessionOptions};
use vibe_harness::NoopEventSink;
use vibe_protocol::{
    BackendConfig, BackendKind, EngineSettings, EventMessage, ExecutionMode, HookEventName,
    HookSpec, ModelSpec, SkillScope, SkillToggle, TurnOutcome,
};

struct ChannelSink(mpsc::UnboundedSender<EventMessage>);
impl EventSink for ChannelSink {
    fn emit(&self, event: EventMessage) {
        let _ = self.0.send(event);
    }
}

struct RawMockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    shutdown: tokio::sync::oneshot::Sender<()>,
}

impl RawMockServer {
    /// Serve `responses` (complete HTTP responses, bytes written verbatim)
    /// one per request, in order. Requests are recorded as parsed JSON.
    /// Past the scripted replies the server answers an empty SSE stream so
    /// an unexpected extra request finishes the turn instead of hanging.
    async fn start(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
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
                let mut buffer = Vec::new();
                let mut temp = [0u8; 8192];
                loop {
                    let read = match socket.read(&mut temp).await {
                        Ok(0) => break,
                        Ok(read) => read,
                        Err(_) => break,
                    };
                    buffer.extend_from_slice(&temp[..read]);
                    if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                    if buffer.len() > 4 * 1024 * 1024 {
                        break;
                    }
                }
                let Some(header_end) = buffer
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|pos| pos + 4)
                else {
                    continue;
                };
                let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                let content_length = header_text
                    .lines()
                    .find_map(|line| {
                        let lower = line.to_ascii_lowercase();
                        lower
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                while buffer.len() < header_end + content_length {
                    let read = match socket.read(&mut temp).await {
                        Ok(0) => break,
                        Ok(read) => read,
                        Err(_) => break,
                    };
                    buffer.extend_from_slice(&temp[..read]);
                }
                let body_bytes = &buffer[header_end..(header_end + content_length).min(buffer.len())];
                if let Ok(value) = serde_json::from_slice::<Value>(body_bytes) {
                    requests_clone.lock().unwrap().push(value);
                }
                let response = responses
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: [DONE]\n\n".into());
                index += 1;
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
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

fn sse_chunk(value: Value) -> String {
    format!("data: {}\n\n", value)
}

/// A `text/event-stream` response carrying the given SSE lines verbatim.
fn sse_response(chunks: &[String]) -> String {
    let mut response =
        String::from("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
    for chunk in chunks {
        response.push_str(chunk);
    }
    response
}

/// A plain `application/json` response (NOT event-stream): the shape that
/// drives the non-streaming fallback in `openai_compatible_completion`.
fn json_response(body: &Value) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}"
    )
}

fn backend(base_url: &str) -> BackendConfig {
    BackendConfig {
        kind: BackendKind::Custom,
        base_url: Some(base_url.to_string()),
        api_key: None,
    }
}

fn model_with_context(context_length: i64) -> ModelSpec {
    ModelSpec {
        id: "mock-model".into(),
        display_name: Some("Mock Model".into()),
        context_length: Some(context_length),
        parameter_count_b: None,
        supports_tools: Some(true),
        supports_thinking: Some(true),
        supports_vision: Some(false),
        family: None,
        quantization: None,
        compatibility: None,
    }
}

fn engine_settings_default() -> EngineSettings {
    EngineSettings {
        tools: None,
        hooks: None,
        skills: None,
        mcp: None,
        memory: None,
        browser: None,
        computer_use: None,
    }
}

fn make_session(
    session_id: &str,
    workspace: &std::path::Path,
    store: &std::path::Path,
    base_url: &str,
    permission: ExecutionMode,
    sink: Arc<dyn EventSink>,
    model: ModelSpec,
    history: Option<String>,
) -> Arc<HarnessSession> {
    HarnessSession::new(SessionOptions {
        session_id: session_id.into(),
        project_root: workspace.to_path_buf(),
        main_checkout: None,
        backend: backend(base_url),
        model,
        permission,
        effort: None,
        rules: Vec::new(),
        engine: engine_settings_default(),
        history,
        store_dir: store.to_path_buf(),
        sandbox: false,
        sink,
        client: None,
    })
    .unwrap()
}

async fn collect_until_finished(
    rx: &mut mpsc::UnboundedReceiver<EventMessage>,
) -> Vec<EventMessage> {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = timeout(remaining, rx.recv())
            .await
            .expect("turn timed out")
            .expect("event channel closed");
        let done = matches!(event, EventMessage::TurnFinished { .. });
        events.push(event);
        if done {
            break;
        }
    }
    events
}

fn text_deltas(events: &[EventMessage]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            EventMessage::TextDelta { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn thinking_deltas(events: &[EventMessage]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            EventMessage::ThinkingDelta { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

// ───────────── 1. non-streaming JSON fallback ─────────────

#[tokio::test]
async fn non_streaming_json_fallback_completes_the_turn_with_the_assembled_message() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    // The backend ignores `stream: true` and answers one plain JSON
    // chat.completion — the server-side shape the fallback exists for.
    let completion = json!({
        "id": "chatcmpl-fallback",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "Assembled from a single non-streaming completion.",
                "reasoning": "Planned via the reasoning alias."
            },
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 111, "completion_tokens": 22}
    });
    let server = RawMockServer::start(vec![json_response(&completion)]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-json-fallback",
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        model_with_context(32_768),
        None,
    );

    let turn_id = session
        .start_turn("Say it in one JSON blob".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;

    // The single JSON message became the usual delta stream: reasoning
    // (through the alias), text, and the reported usage.
    assert_eq!(
        thinking_deltas(&events),
        vec!["Planned via the reasoning alias.".to_string()]
    );
    assert_eq!(
        text_deltas(&events),
        vec!["Assembled from a single non-streaming completion.".to_string()]
    );
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::Usage { prompt_tokens: 111, completion_tokens: 22, .. }
    )));
    let assistant = events
        .iter()
        .find_map(|event| match event {
            EventMessage::MessageAssistant {
                content,
                reasoning_content,
                ..
            } => Some((content.clone(), reasoning_content.clone())),
            _ => None,
        })
        .expect("message.assistant event");
    assert_eq!(assistant.0, "Assembled from a single non-streaming completion.");
    assert_eq!(assistant.1.as_deref(), Some("Planned via the reasoning alias."));
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::TurnStarted { turn_id: id } if id == &turn_id
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::TurnFinished {
            reason,
            outcome: Some(TurnOutcome::Completed),
        } if reason == "stop"
    )));

    // The assembled message is committed to the session history.
    let history = events
        .iter()
        .find_map(|event| match event {
            EventMessage::SessionHistory { messages } => Some(messages.clone()),
            _ => None,
        })
        .expect("session.history event");
    assert!(history.contains("Assembled from a single non-streaming completion."));

    assert_eq!(server.requests().len(), 1);
    session.close();
    server.stop();
}

// ───────────── 2. reasoning-alias SSE shapes ─────────────

#[tokio::test]
async fn reasoning_alias_sse_deltas_map_to_thinking_delta_events() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    // Three different providers spell the reasoning field three ways; the
    // canonical key plus the `reasoning` and `thinking` aliases must all
    // stream as thinking deltas, in arrival order.
    let chunks = [
        sse_chunk(json!({"choices": [{"delta": {"reasoning": "Weighing options. "}}]})),
        sse_chunk(json!({"choices": [{"delta": {"thinking": "Choosing tools. "}}]})),
        sse_chunk(json!({"choices": [{"delta": {"reasoning_content": "Canonical key. "}}]})),
        sse_chunk(json!({"choices": [{"delta": {"content": "Answer."}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".into(),
    ];
    let server = RawMockServer::start(vec![sse_response(&chunks)]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-reasoning-alias",
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        model_with_context(32_768),
        None,
    );

    session
        .start_turn("Think then answer".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;

    assert_eq!(
        thinking_deltas(&events),
        vec![
            "Weighing options. ".to_string(),
            "Choosing tools. ".to_string(),
            "Canonical key. ".to_string(),
        ]
    );
    assert_eq!(text_deltas(&events), vec!["Answer.".to_string()]);
    let reasoning = events
        .iter()
        .find_map(|event| match event {
            EventMessage::MessageAssistant {
                reasoning_content, ..
            } => reasoning_content.clone(),
            _ => None,
        })
        .expect("message.assistant event");
    assert_eq!(reasoning, "Weighing options. Choosing tools. Canonical key. ");
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::TurnFinished {
            outcome: Some(TurnOutcome::Completed),
            ..
        }
    )));
    session.close();
    server.stop();
}

// ───────────── 3. usage event ─────────────

#[tokio::test]
async fn model_reported_usage_is_emitted_as_a_usage_event() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    // The common streaming shape: usage arrives on the final chunk with an
    // empty choices array (the `stream_options.include_usage` shape).
    let chunks = [
        sse_chunk(json!({"choices": [{"delta": {"content": "Counted."}}]})),
        sse_chunk(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})),
        sse_chunk(json!({"choices": [], "usage": {"prompt_tokens": 1234, "completion_tokens": 57}})),
        "data: [DONE]\n\n".into(),
    ];
    let server = RawMockServer::start(vec![sse_response(&chunks)]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-usage",
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        model_with_context(32_768),
        None,
    );

    session
        .start_turn("Report your usage".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;

    let usage: Vec<(i64, i64)> = events
        .iter()
        .filter_map(|event| match event {
            EventMessage::Usage {
                prompt_tokens,
                completion_tokens,
                ..
            } => Some((*prompt_tokens, *completion_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(usage, vec![(1234, 57)], "one usage event per request, exact counts");
    assert_eq!(text_deltas(&events), vec!["Counted.".to_string()]);
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::TurnFinished {
            outcome: Some(TurnOutcome::Completed),
            ..
        }
    )));
    session.close();
    server.stop();
}

// ───────────── 4. checkpoint.list carries real diff data ─────────────

#[tokio::test]
async fn checkpoint_list_rows_carry_real_before_after_and_changed_data() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    // A file that exists before the turn: its `before` is real content.
    std::fs::write(workspace.join("existing.txt"), "before\n").unwrap();

    // One assistant message, three tool calls: read the existing file first
    // (write_file enforces read-before-edit), then edit it and create a
    // new one — all in the same turn, so one checkpoint holds both rows.
    let tool_calls = sse_chunk(json!({"choices": [{"delta": {"role": "assistant", "tool_calls": [
        {"index": 0, "id": "call_r", "type": "function",
         "function": {"name": "read_file",
                      "arguments": "{\"path\":\"existing.txt\"}"}},
        {"index": 1, "id": "call_a", "type": "function",
         "function": {"name": "write_file",
                      "arguments": "{\"path\":\"existing.txt\",\"content\":\"written by the model\\n\"}"}},
        {"index": 2, "id": "call_b", "type": "function",
         "function": {"name": "write_file",
                      "arguments": "{\"path\":\"created.txt\",\"content\":\"brand new\\n\"}"}}
    ]}}]}));
    let finish = sse_chunk(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}));
    let done = "data: [DONE]\n\n".to_string();
    let final_text = vec![
        sse_chunk(json!({"choices": [{"delta": {"content": "Done."}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".into(),
    ];
    let server = RawMockServer::start(vec![
        sse_response(&[tool_calls, finish, done]),
        sse_response(&final_text),
    ])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-checkpoint-diff",
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        model_with_context(32_768),
        None,
    );

    session
        .start_turn("Edit existing and create new".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(
        events.iter().all(|event| !matches!(
            event,
            EventMessage::ToolResult { result, .. } if result.is_error
        )),
        "all three tool calls must succeed: {events:?}"
    );

    let checkpoints = session.list_checkpoints();
    assert_eq!(checkpoints.len(), 1, "one checkpoint for the one mutating turn");
    assert!(!checkpoints[0].restored);
    let files = &checkpoints[0].files;
    assert_eq!(files.len(), 2, "files: {files:?}");

    let existing = files
        .iter()
        .find(|file| file.path.ends_with("existing.txt"))
        .expect("existing.txt row");
    assert!(existing.existed);
    assert!(!existing.skipped);
    assert!(existing.changed, "changed must be true after a real edit");
    assert_eq!(existing.before, "before\n");
    assert_eq!(existing.after, "written by the model\n");

    let created = files
        .iter()
        .find(|file| file.path.ends_with("created.txt"))
        .expect("created.txt row");
    assert!(!created.existed);
    assert!(created.changed, "a created file counts as changed");
    assert_eq!(created.before, "");
    assert_eq!(created.after, "brand new\n");

    // `after` is live on-disk content, not a stored echo: edit the file
    // after the turn and the listed diff follows.
    std::fs::write(workspace.join("existing.txt"), "edited after the turn\n").unwrap();
    let checkpoints = session.list_checkpoints();
    let existing = checkpoints[0]
        .files
        .iter()
        .find(|file| file.path.ends_with("existing.txt"))
        .unwrap();
    assert_eq!(existing.after, "edited after the turn\n");
    assert_eq!(existing.before, "before\n");

    // `changed` is computed: restore the original bytes and it flips off.
    std::fs::write(workspace.join("existing.txt"), "before\n").unwrap();
    let checkpoints = session.list_checkpoints();
    let existing = checkpoints[0]
        .files
        .iter()
        .find(|file| file.path.ends_with("existing.txt"))
        .unwrap();
    assert!(!existing.changed, "identical before/after must read as unchanged");
    session.close();
    server.stop();
}

// ───────────── 5. rewind returns the restored history ─────────────

#[tokio::test]
async fn rewind_restore_returns_the_restored_history_and_rewinds_session_state() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    let first = vec![
        sse_chunk(json!({"choices": [{"delta": {"content": "First answer."}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".into(),
    ];
    let tool_call = sse_chunk(json!({"choices": [{"delta": {"role": "assistant", "tool_calls": [
        {"index": 0, "id": "call_w", "type": "function",
         "function": {"name": "write_file",
                      "arguments": "{\"path\":\"notes/rewind-me.txt\",\"content\":\"from the turn\\n\"}"}}
    ]}}]}));
    let finish = sse_chunk(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}));
    let second = vec![
        sse_chunk(json!({"choices": [{"delta": {"content": "Wrote it."}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".into(),
    ];
    let server = RawMockServer::start(vec![
        sse_response(&first),
        sse_response(&[tool_call, finish, "data: [DONE]\n\n".into()]),
        sse_response(&second),
    ])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-rewind",
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        model_with_context(32_768),
        None,
    );

    session
        .start_turn("Say hi".into(), None, None, None)
        .unwrap();
    let _ = collect_until_finished(&mut rx).await;
    session
        .start_turn("Write notes/rewind-me.txt".into(), None, None, None)
        .unwrap();
    let _ = collect_until_finished(&mut rx).await;
    let target = workspace.join("notes/rewind-me.txt");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "from the turn\n");

    // Rewind: restore the latest checkpoint AND hand back the conversation
    // as it was before that turn (the shell relays it as `session.rewound`).
    let (restored_turn, rewound) = session.restore_checkpoint(None, true).unwrap();
    assert!(!restored_turn.is_empty());
    let rewound = rewound.expect("rewind=true must return the restored history JSON");
    let rows: Vec<Value> = serde_json::from_str(&rewound).unwrap();
    assert_eq!(rows.len(), 2, "the pre-turn history only: {rows:?}");
    assert_eq!(rows[0]["role"], "user");
    assert!(rows[0]["content"].as_str().unwrap().contains("Say hi"));
    assert_eq!(rows[1]["role"], "assistant");
    assert_eq!(rows[1]["content"], "First answer.");
    assert!(
        !rewound.contains("Write notes/rewind-me.txt"),
        "the rewound turn's own messages must not be in the restored history"
    );

    // The live session state is rewound to exactly that history.
    let live = session.history_json().expect("history after rewind");
    let live_rows: Vec<Value> = serde_json::from_str(&live).unwrap();
    assert_eq!(live_rows.len(), 2);
    assert!(live.contains("First answer."));

    // Files went back to the pre-turn world.
    assert!(!target.exists());

    // The restore was announced on the event sink.
    let mut saw_info = false;
    while let Ok(event) = rx.try_recv() {
        if let EventMessage::Info { message } = event {
            if message.contains("Restored checkpoint") {
                saw_info = true;
            }
        }
    }
    assert!(saw_info, "restore_checkpoint must announce itself via info");
    session.close();
    server.stop();
}

// ───────────── 5b. checkpoint.restore validates the host seam turnId (T6) ─────────────

#[tokio::test]
async fn restore_checkpoint_refuses_non_uuid_turn_ids_from_the_host_seam() {
    // The Tauri `checkpoint.restore` handler passes the renderer's `turnId`
    // verbatim into the harness; the harness embeds it in a store file path.
    // A traversal payload must be rejected as a UUID before it can reach
    // any path — not just at the model-facing tool.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    // A crafted StoredCheckpoint outside the store that the traversal id
    // would resolve to without the guard.
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(
        store.join("outside.json"),
        serde_json::to_string(&json!({
            "id": "../../../outside",
            "created_at": "2026-01-01T00:00:00Z",
            "restored": false,
            "files": [{
                "path": workspace.join("pwned.txt").to_string_lossy(),
                "existed": true,
                "is_directory": false,
                "skipped": false,
                "before": "pwned\n"
            }],
            "conversation_before": null
        }))
        .unwrap(),
    )
    .unwrap();

    let session = make_session(
        "s-checkpoint-id",
        &workspace,
        &store,
        "http://127.0.0.1:9/v1",
        ExecutionMode::Approve,
        Arc::new(NoopEventSink),
        model_with_context(32_768),
        None,
    );
    for bad in [
        "../../../outside",
        "..\\..\\evil",
        "turn-1",
        "",
        "550e8400-e29b-41d4-a716-44665544000X",
    ] {
        let error = session
            .restore_checkpoint(Some(bad.into()), false)
            .unwrap_err();
        assert_eq!(
            error.message(),
            format!("invalid turn_id UUID '{bad}'."),
            "the host seam must reject non-UUID turn ids before any path use"
        );
    }
    // The crafted checkpoint was never applied.
    assert!(!workspace.join("pwned.txt").exists());
    // `None` (latest checkpoint) still takes the normal path.
    let error = session.restore_checkpoint(None, false).unwrap_err();
    assert!(error.message().contains("No file checkpoints exist"));
    session.close();
}

// ───────────── 6. SKILL.md toggle persistence ─────────────

#[test]
fn skill_toggle_persists_in_skill_md_and_survives_rediscovery() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let store = temp.path().join("store");
    let skill_md = project.join(".vibecoder/skills/invariants-demo/SKILL.md");
    std::fs::create_dir_all(skill_md.parent().unwrap()).unwrap();
    std::fs::write(
        &skill_md,
        "---\nname: invariants-demo\ndescription: Toggle persistence demo\n---\nDemo body kept verbatim.\n",
    )
    .unwrap();

    let session = make_session(
        "s-skills",
        &project,
        &store,
        "http://127.0.0.1:9/v1",
        ExecutionMode::Approve,
        Arc::new(NoopEventSink),
        model_with_context(32_768),
        None,
    );
    let report = session.inspect_capabilities();
    let skill = report
        .skills
        .iter()
        .find(|skill| skill.id == "invariants-demo")
        .expect("the planted skill is discovered");
    assert_eq!(skill.scope, SkillScope::Project);
    assert!(skill.managed, "a .vibecoder/skills skill is toggle-managed");
    assert!(skill.model_invocable);

    // Disabling through the settings patch rewrites the SKILL.md frontmatter.
    let disable = EngineSettings {
        skills: Some(vec![SkillToggle {
            id: "invariants-demo".into(),
            enabled: false,
        }]),
        ..engine_settings_default()
    };
    let report = session.update_settings(&disable).unwrap();
    assert!(
        !report
            .skills
            .iter()
            .find(|skill| skill.id == "invariants-demo")
            .unwrap()
            .model_invocable
    );
    let text = std::fs::read_to_string(&skill_md).unwrap();
    assert!(
        text.contains("disable-model-invocation: true"),
        "the toggle must persist in SKILL.md: {text}"
    );
    assert!(text.contains("name: invariants-demo"));
    assert!(text.contains("Demo body kept verbatim."), "body survives the rewrite");

    // Persistence is disk truth: a brand-new session (fresh discovery)
    // still sees the skill as non-invocable.
    let session_b = make_session(
        "s-skills-b",
        &project,
        &store,
        "http://127.0.0.1:9/v1",
        ExecutionMode::Approve,
        Arc::new(NoopEventSink),
        model_with_context(32_768),
        None,
    );
    let report_b = session_b.inspect_capabilities();
    assert!(
        !report_b
            .skills
            .iter()
            .find(|skill| skill.id == "invariants-demo")
            .unwrap()
            .model_invocable,
        "the disable flag must survive re-discovery from disk"
    );

    // Re-enabling removes the key and restores invocability.
    let enable = EngineSettings {
        skills: Some(vec![SkillToggle {
            id: "invariants-demo".into(),
            enabled: true,
        }]),
        ..engine_settings_default()
    };
    let report = session_b.update_settings(&enable).unwrap();
    assert!(
        report
            .skills
            .iter()
            .find(|skill| skill.id == "invariants-demo")
            .unwrap()
            .model_invocable
    );
    let text = std::fs::read_to_string(&skill_md).unwrap();
    assert!(
        !text.contains("disable-model-invocation"),
        "re-enabling must remove the disable key: {text}"
    );
    assert!(text.contains("Demo body kept verbatim."));
    session.close();
    session_b.close();
}

// ───────────── 7. proactive compaction ─────────────

#[tokio::test]
async fn proactive_compaction_compacts_before_the_request_once_estimate_crosses_the_trigger() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    // Seed a persisted history big enough that the active-context estimate
    // crosses trigger_tokens(65536) = 80% of the window BEFORE the first
    // request of the turn. 20 messages of ~14k chars ≈ 72k estimated tokens.
    let filler = || format!("payload {}", "lorem ipsum dolor sit amet ".repeat(560));
    let history_messages: Vec<ChatMessage> = (0..10)
        .flat_map(|index| {
            vec![
                ChatMessage::user(format!("OLD-U-{index}: {}", filler())),
                ChatMessage::assistant(format!("OLD-A-{index}: {}", filler())),
            ]
        })
        .collect();
    let history = PortableHistory::encode(&history_messages).unwrap();
    assert!(
        vibe_harness::compaction::estimate_tokens(&history_messages)
            >= vibe_harness::compaction::trigger_tokens(65_536),
        "the seeded history must cross the trigger before the turn starts"
    );

    // Request 1 is the compaction summarizer (tool-free); request 2 is the
    // actual turn, which must carry the compaction boundary.
    let summary = vec![
        sse_chunk(json!({"choices": [{"delta": {"content": "MODEL SUMMARY"}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".into(),
    ];
    let answer = vec![
        sse_chunk(json!({"choices": [{"delta": {"content": "OK"}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".into(),
    ];
    let server = RawMockServer::start(vec![sse_response(&summary), sse_response(&answer)]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-proactive-compaction",
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        model_with_context(65_536),
        Some(history),
    );

    session
        .start_turn("Continue after the old work".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;

    // The compaction fired before the turn's first request.
    let compacted_at = events
        .iter()
        .position(|event| matches!(event, EventMessage::ContextCompacted { .. }))
        .expect("context.compacted must be emitted");
    let first_iteration = events
        .iter()
        .position(|event| matches!(event, EventMessage::IterationStarted { .. }))
        .expect("iteration.started must be emitted");
    assert!(
        compacted_at < first_iteration,
        "compaction must happen before the request, not after it"
    );
    let (preview, dropped) = events
        .iter()
        .find_map(|event| match event {
            EventMessage::ContextCompacted {
                summary_preview,
                dropped_messages,
            } => Some((summary_preview.clone(), *dropped_messages)),
            _ => None,
        })
        .unwrap();
    assert_eq!(preview, "MODEL SUMMARY");
    assert_eq!(dropped, 14, "seven user/assistant pairs summarized away");

    // Request 1: the summarizer call — no tools, old messages rendered.
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "summarizer + one turn request");
    assert!(
        requests[0].get("tools").is_none(),
        "the summarizer request must be tool-free"
    );
    let summarizer_prompt = requests[0]["messages"][1]["content"].as_str().unwrap();
    assert!(summarizer_prompt.contains("Summarize the following earlier conversation"));
    assert!(summarizer_prompt.contains("OLD-U-0"));

    // Request 2: the real request must open with the compaction boundary
    // and keep only the recent suffix.
    let turn_messages = requests[1]["messages"].as_array().unwrap();
    let boundary = turn_messages
        .iter()
        .find(|message| message["role"] == "system"
            && message["content"]
                .as_str()
                .map(|content| content.starts_with("[Compacted: "))
                .unwrap_or(false))
        .expect("the boundary marker must ride the request");
    assert_eq!(boundary["content"], "[Compacted: MODEL SUMMARY]");
    let all_content = turn_messages
        .iter()
        .map(|message| message["content"].to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_content.contains("OLD-U-7"), "the kept suffix must survive");
    assert!(
        !all_content.contains("OLD-U-0"),
        "the summarized prefix must not be sent anymore"
    );

    // And the turn still completes normally after the proactive compaction.
    assert_eq!(text_deltas(&events), vec!["OK".to_string()]);
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::TurnFinished {
            outcome: Some(TurnOutcome::Completed),
            ..
        }
    )));
    session.close();
    server.stop();
}

// ───────────── 8. hooks-in-settings rejection ─────────────

#[test]
fn settings_update_with_hooks_fails_with_the_explicit_not_yet_available_error() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session = make_session(
        "s-hooks-reject",
        &workspace,
        &store,
        "http://127.0.0.1:9/v1",
        ExecutionMode::Approve,
        Arc::new(NoopEventSink),
        model_with_context(32_768),
        None,
    );

    let with_hooks = EngineSettings {
        hooks: Some(vec![HookSpec {
            id: "hook-1".into(),
            name: "Run a linter".into(),
            event: HookEventName::PreToolUse,
            command: "echo hi".into(),
            matcher: Some("write_file".into()),
            timeout_seconds: Some(5),
            enabled: true,
        }]),
        ..engine_settings_default()
    };
    let error = session.update_settings(&with_hooks).unwrap_err();
    assert_eq!(error.code(), "bad_request");
    assert_eq!(
        error.message(),
        "Hooks in settings updates are not yet supported in this port; file-based hooks (<store>/engine/hooks.json) work. Disable the settings hooks to continue."
    );
    // The rejected patch left no hooks behind.
    assert!(session.inspect_capabilities().hooks.is_empty());

    // The error message's escape hatch is real: an empty hooks list (the
    // desk's way of clearing them) is accepted.
    let cleared = EngineSettings {
        hooks: Some(Vec::new()),
        ..engine_settings_default()
    };
    assert!(session.update_settings(&cleared).is_ok());
    assert!(session.inspect_capabilities().hooks.is_empty());
    session.close();
}

// ───────────── 10. W2: rewind is atomic — audit fix ─────────────

#[tokio::test]
async fn restore_checkpoint_rewind_fails_whole_when_the_conversation_snapshot_is_missing() {
    // A checkpoint can exist (real capture) while its conversation
    // snapshot is missing — e.g. the snapshot save failed at turn start.
    // Rewind must then fail the WHOLE restore with an explicit error, not
    // restore the files and silently skip the conversation (audit W2).
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let victim = workspace.join("victim.txt");
    std::fs::write(&victim, "before\n").unwrap();
    let turn_id = "550e8400-e29b-41d4-a716-446655440000";

    // Capture through a real store so the on-disk checkpoint is exactly
    // what the session's own store would have written — minus any
    // conversation snapshot.
    let checkpoints = vibe_harness::checkpoints::CheckpointStore::new(&store, &workspace);
    assert!(checkpoints.capture_before(turn_id, &victim));
    std::fs::write(&victim, "after\n").unwrap();

    let (tx, _rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-rewind-atomic",
        &workspace,
        &store,
        "http://127.0.0.1:9/v1",
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        model_with_context(32_768),
        None,
    );

    // rewind=true: the whole restore fails and no file is touched.
    let error = session
        .restore_checkpoint(Some(turn_id.into()), true)
        .unwrap_err();
    assert!(
        error.message().contains("conversation"),
        "the error must say what is missing: {}",
        error.message()
    );
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        "after\n",
        "the files must not be restored when the rewind is refused"
    );

    // rewind=false: the same checkpoint restores files without any
    // conversation claim, and reports success only for what it did.
    let (restored_turn, rewound) = session
        .restore_checkpoint(Some(turn_id.into()), false)
        .unwrap();
    assert_eq!(restored_turn, turn_id);
    assert!(rewound.is_none());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "before\n");
    session.close();
}

#[cfg(unix)]
#[tokio::test]
async fn turn_start_surfaces_a_failed_conversation_snapshot_save() {
    // W2: "surface both save failures" — when the conversation snapshot
    // cannot be persisted at turn start, the session must say so; the
    // alternative is discovering the missing rewind silently at restore
    // time (where it now fails atomically).
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let first = vec![
        sse_chunk(json!({"choices": [{"delta": {"content": "Answer."}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".into(),
    ];
    let server = RawMockServer::start(vec![sse_response(&first)]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-rewind-warn",
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        model_with_context(32_768),
        None,
    );

    // Make the checkpoint store directory unwritable AFTER the session (and
    // its store, with the lock file already open) is constructed, so the
    // turn's conversation-snapshot save fails.
    let checkpoint_dir = vibe_harness::checkpoints::CheckpointStore::new(&store, &workspace)
        .directory()
        .to_path_buf();
    std::fs::set_permissions(&checkpoint_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

    session
        .start_turn("Say hi".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;
    std::fs::set_permissions(&checkpoint_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let saw_snapshot_warning = events.iter().any(|event| {
        matches!(event, EventMessage::Info { message }
            if message.contains("conversation snapshot") && message.contains("rewind"))
    });
    assert!(
        saw_snapshot_warning,
        "a failed conversation-snapshot save must be surfaced at turn start: {events:?}"
    );
    session.close();
    server.stop();
}
