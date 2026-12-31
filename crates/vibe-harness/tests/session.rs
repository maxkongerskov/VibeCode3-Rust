use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};
use vibe_harness::engine::{EngineError, EventSink, HarnessSession, SessionOptions};
use vibe_harness::NoopEventSink;
use vibe_protocol::{
    BackendConfig, BackendKind, EventMessage, ExecutionMode, ModelSpec, TurnOutcome,
};

struct ChannelSink(mpsc::UnboundedSender<EventMessage>);
impl EventSink for ChannelSink {
    fn emit(&self, event: EventMessage) {
        let _ = self.0.send(event);
    }
}

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    shutdown: tokio::sync::oneshot::Sender<()>,
}

impl MockServer {
    async fn start(responses: Vec<Vec<String>>) -> Self {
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
                let mut temp = [0u8; 4096];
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
                    if buffer.len() > 200_000 {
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
                let chunks = responses
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| vec!["data: [DONE]\n\n".into()]);
                index += 1;
                let mut response = String::from(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                );
                for chunk in chunks {
                    response.push_str(&chunk);
                }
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

fn make_session(
    workspace: &std::path::Path,
    store: &std::path::Path,
    base_url: &str,
    permission: ExecutionMode,
    sink: Arc<dyn EventSink>,
    main_checkout: Option<PathBuf>,
) -> Arc<HarnessSession> {
    HarnessSession::new(SessionOptions {
        session_id: "s-test".into(),
        project_root: workspace.to_path_buf(),
        main_checkout,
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
        history: None,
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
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

#[tokio::test]
async fn streams_text_and_executes_tools_with_checkpoint_and_history() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let responses = vec![
        vec![
            sse(json!({"choices": [{"delta": {"role": "assistant", "tool_calls": [
                {"index": 0, "id": "call_1", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"notes/hello.txt\","}}
            ]}}]})),
            sse(json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": "\"content\":\"hello\\n\"}"}}
            ]}}]})),
            sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})),
            "data: [DONE]\n\n".into(),
        ],
        vec![
            sse(json!({"choices": [{"delta": {"content": "Do"}}]})),
            sse(json!({"choices": [{"delta": {"content": "ne."}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 80, "completion_tokens": 2}})),
            "data: [DONE]\n\n".into(),
        ],
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        None,
    );
    let turn_id = session.start_turn("Write notes/hello.txt".into(), None, None, None).unwrap();
    let events = collect_until_finished(&mut rx).await;
    let file = workspace.join("notes/hello.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello\n");
    assert!(events.iter().any(|event| matches!(event, EventMessage::TurnStarted { turn_id: id } if id == &turn_id)));
    assert!(events.iter().any(|event| matches!(event, EventMessage::ToolStarted { name, .. } if name == "write_file")));
    assert!(events.iter().any(|event| matches!(event, EventMessage::ToolResult { result, .. } if !result.is_error && result.mutated_paths == vec!["notes/hello.txt".to_string()])));
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            EventMessage::TextDelta { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, vec!["Do".to_string(), "ne.".to_string()]);
    assert!(events.iter().any(|event| matches!(event, EventMessage::SessionHistory { messages } if messages.contains("notes/hello.txt"))));
    let finished = events.iter().find_map(|event| match event {
        EventMessage::TurnFinished { outcome, reason } => Some((reason.clone(), *outcome)),
        _ => None,
    });
    assert_eq!(finished, Some(("stop".to_string(), Some(TurnOutcome::Completed))));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let second_messages = requests[1]["messages"].as_array().unwrap();
    assert!(second_messages.iter().any(|message| message["role"] == "tool" && message["content"].as_str().unwrap().contains("Wrote")));
    let system = second_messages[0]["content"].as_str().unwrap();
    assert!(system.contains("# VibeCode3 harness rules"));
    assert!(!system.contains("# Workspace context"));

    let checkpoints = session.list_checkpoints();
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].files.len(), 1);
    assert!(checkpoints[0].files[0].changed);
    let (_, rewound) = session.restore_checkpoint(None, false).unwrap();
    assert!(rewound.is_none());
    assert!(!file.exists());
    server.stop();
}

fn approval_sse() -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "call_shell", "type": "function", "function": {"name": "run_shell", "arguments": "{\"command\":\"echo hi\"}"}}
        ]}}]})),
        sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
        "data: [DONE]\n\n".into(),
    ]
}

#[tokio::test]
async fn ask_mode_waits_for_approval_and_can_cancel_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let server = MockServer::start(vec![approval_sse()]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Ask,
        Arc::new(ChannelSink(tx)),
        None,
    );
    session.start_turn("say hi".into(), None, None, None).unwrap();
    // Wait for approval.requested, then resolve allow.
    let approval_id = loop {
        let event = timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        if let EventMessage::ApprovalRequested { id, tool_name, .. } = event {
            assert_eq!(tool_name, "run_shell");
            break id;
        }
    };
    assert!(session.resolve_approval(&approval_id, vibe_protocol::ApprovalDecision::Once));
    // The mock only has one queued response: the tool executes, then the next
    // model call gets an empty [DONE] stream, which still completes the turn.
    let events = collect_until_finished(&mut rx).await;
    assert!(events.iter().any(|event| matches!(event, EventMessage::ApprovalSettled { id, decision } if id == &approval_id && *decision == vibe_protocol::ApprovalDecision::Once)));
    assert!(events.iter().any(|event| matches!(event, EventMessage::ToolResult { result, .. } if !result.is_error && result.content.contains("hi"))));

    server.stop();

    // Cancellation while awaiting an approval settles deny and cancels the turn.
    let server2 = MockServer::start(vec![approval_sse()]).await;
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    let session2 = make_session(
        &workspace,
        &store,
        &server2.base_url,
        ExecutionMode::Ask,
        Arc::new(ChannelSink(tx2)),
        None,
    );
    session2.start_turn("say hi".into(), None, None, None).unwrap();
    loop {
        let event = timeout(Duration::from_secs(5), rx2.recv()).await.unwrap().unwrap();
        if matches!(event, EventMessage::ApprovalRequested { .. }) {
            break;
        }
    }
    assert!(session2.cancel());
    let events = collect_until_finished(&mut rx2).await;
    assert!(events.iter().any(|event| matches!(event, EventMessage::ApprovalSettled { decision, .. } if *decision == vibe_protocol::ApprovalDecision::Deny)));
    assert!(events.iter().any(|event| matches!(event, EventMessage::TurnFinished { reason, outcome } if reason == "cancelled" && *outcome == Some(TurnOutcome::Cancelled))));
    server2.stop();
}

#[tokio::test]
async fn worktree_session_gets_main_checkout_context_and_read_only_audit_access() {
    let temp = tempfile::tempdir().unwrap();
    let main = temp.path().join("main");
    let worktree = temp.path().join("worktree");
    let store = temp.path().join("store");
    std::fs::create_dir_all(main.join("node_modules/pkg")).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(main.join("node_modules/pkg/index.js"), "module.exports = 1\n").unwrap();
    std::fs::write(main.join("TARGET.txt"), "main checkout truth\n").unwrap();
    std::os::unix::fs::symlink(main.join("node_modules"), worktree.join("node_modules")).unwrap();

    let target = main.join("TARGET.txt");
    let read_args = json!({"path": target.to_string_lossy()}).to_string();
    let responses = vec![
        vec![
            sse(json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_read", "type": "function", "function": {"name": "read_file", "arguments": read_args}}
            ]}}]})),
            sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
            "data: [DONE]\n\n".into(),
        ],
        vec![
            sse(json!({"choices": [{"delta": {"content": "Read it."}, "finish_reason": "stop"}]})),
            "data: [DONE]\n\n".into(),
        ],
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &worktree,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        Some(main.clone()),
    );
    session.start_turn("Read TARGET.txt".into(), None, None, None).unwrap();
    // The read tool denies nothing because the main checkout is readable.
    let events = collect_until_finished(&mut rx).await;
    assert!(events.iter().any(|event| matches!(event, EventMessage::ToolResult { result, .. } if !result.is_error && result.content.contains("main checkout truth"))));
    let requests = server.requests();
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("# Workspace context"));
    assert!(system.contains(&main.to_string_lossy().to_string()));
    assert!(system.contains("node_modules"));
    server.stop();
}

#[tokio::test]
async fn write_outside_workspace_is_denied_even_when_approved() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let responses = vec![
        vec![
            sse(json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_write", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"../escape.txt\",\"content\":\"nope\"}"}}
            ]}}]})),
            sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
            "data: [DONE]\n\n".into(),
        ],
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        None,
    );
    session.start_turn("escape".into(), None, None, None).unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(events.iter().any(|event| matches!(event, EventMessage::ToolResult { result, .. } if result.is_error && result.content.contains("outside the project"))));
    assert!(!temp.path().join("escape.txt").exists());
    server.stop();
}

#[tokio::test]
async fn invalid_requests_fail_before_any_network_call() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session = HarnessSession::new(SessionOptions {
        session_id: "s-test".into(),
        project_root: workspace.clone(),
        main_checkout: None,
        backend: BackendConfig {
            kind: BackendKind::Custom,
            base_url: Some("https://api.openai.com/v1".into()),
            api_key: None,
        },
        model: model(),
        permission: ExecutionMode::Approve,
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
        history: None,
        store_dir: store,
        sandbox: false,
        sink: Arc::new(NoopEventSink),
        client: None,
    });
    match session {
        Err(EngineError::BadRequest(message)) => assert!(message.contains("cloud")),
        other => panic!("expected a validation error, got {:?}", other.err().map(|e| e.message().to_string())),
    }
    let _ = HashSet::<String>::new();
}
