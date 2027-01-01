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
    BackendConfig, BackendKind, EventMessage, ExecutionMode, MCPServerSpec, MCPServerTransport,
    ModelSpec, TurnOutcome,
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
    make_session_with_engine(
        workspace,
        store,
        base_url,
        permission,
        sink,
        main_checkout,
        None,
    )
}

fn make_session_with_engine(
    workspace: &std::path::Path,
    store: &std::path::Path,
    base_url: &str,
    permission: ExecutionMode,
    sink: Arc<dyn EventSink>,
    main_checkout: Option<PathBuf>,
    browser: Option<vibe_protocol::BrowserSettings>,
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
            browser,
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

fn browser_navigate_sse() -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "call_nav", "type": "function", "function": {"name": "browser_navigate", "arguments": "{\"url\":\"https://example.com/docs\"}"}}
        ]}}]})),
        sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})),
        "data: [DONE]\n\n".into(),
    ]
}

fn plain_stop_sse() -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"content": "No browser."}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 50, "completion_tokens": 2}})),
        "data: [DONE]\n\n".into(),
    ]
}

#[tokio::test]
async fn browser_verbs_offered_when_enabled_fail_closed_without_a_host_driver() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let server = MockServer::start(vec![
        browser_navigate_sse(),
        plain_stop_sse(),
        plain_stop_sse(),
    ])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session_with_engine(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        None,
        Some(vibe_protocol::BrowserSettings {
            enabled: true,
            allowed_hosts: vec!["example.com".to_string()],
        }),
    );

    // Turn 1: browsing is on, so the model is offered browser_navigate…
    session.start_turn("Open the docs".into(), None, None, None).unwrap();
    let events = collect_until_finished(&mut rx).await;
    let offered = |request: &Value| {
        request["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .any(|tool| tool["function"]["name"] == "browser_navigate")
            })
            .unwrap_or(false)
    };
    let requests = server.requests();
    assert!(
        offered(&requests[0]),
        "browser_navigate must be offered while browsing is on"
    );

    // …the model calls it, and the tool fails closed with the explicit
    // no-driver error: no host webview is connected in the harness, so
    // nothing loads and nothing is faked.
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::ToolResult { result, .. }
            if result.is_error
                && result
                    .content
                    .contains("no this-Mac browser host is installed")
    )));

    // Turn 2 after disabling browsing through the settings patch: the
    // verbs vanish from the model's offer.
    session
        .update_settings(&vibe_protocol::EngineSettings {
            tools: None,
            hooks: None,
            skills: None,
            mcp: None,
            memory: None,
            browser: Some(vibe_protocol::BrowserSettings {
                enabled: false,
                allowed_hosts: Vec::new(),
            }),
            computer_use: None,
        })
        .unwrap();
    session.start_turn("Try the browser again".into(), None, None, None).unwrap();
    let _ = collect_until_finished(&mut rx).await;
    let requests = server.requests();
    assert!(
        !offered(&requests[2]),
        "browser verbs must vanish from the offer once browsing is off"
    );
    server.stop();
}

fn approval_sse() -> Vec<String> {    vec![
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

fn make_session_with(
    workspace: &std::path::Path,
    store: &std::path::Path,
    session_id: &str,
    base_url: &str,
    permission: ExecutionMode,
    sink: Arc<dyn EventSink>,
    history: Option<String>,
    sandbox: bool,
) -> Arc<HarnessSession> {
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
    .unwrap()
}

fn text_response(text: &str) -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"content": text}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 20, "completion_tokens": 4}})),
        "data: [DONE]\n\n".into(),
    ]
}

#[tokio::test]
async fn manual_compaction_summarizes_older_history_and_preserves_boundary() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let history_messages: Vec<vibe_harness::conversation::ChatMessage> = (0..4)
        .flat_map(|index| {
            [
                vibe_harness::conversation::ChatMessage::user(format!(
                    "OLD-REQUEST-{index}: do a long multi-step task number {index} with many details"
                )),
                vibe_harness::conversation::ChatMessage::assistant(format!(
                    "OLD-ANSWER-{index}: completed step {index} and recorded the result"
                )),
            ]
        })
        .collect();
    let history = vibe_harness::conversation::PortableHistory::encode(&history_messages).unwrap();
    let server = MockServer::start(vec![text_response("MODEL SUMMARY"), text_response("OK")]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session_with(
        &workspace,
        &store,
        "s-compact",
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        Some(history),
        false,
    );
    // Too little active history cannot be compacted.
    let initial_requests = server.requests().len();
    let _ = initial_requests;
    session
        .compact(Some("preserve the API contract".into()))
        .await
        .unwrap();
    let mut saw_compacted = false;
    let mut saw_history = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            EventMessage::ContextCompacted {
                summary_preview,
                dropped_messages,
            } => {
                saw_compacted = true;
                assert!(dropped_messages > 0);
                assert!(summary_preview.contains("preserve the API contract"));
            }
            EventMessage::SessionHistory { messages } => {
                saw_history = true;
                let rows: Vec<Value> = serde_json::from_str(&messages).unwrap();
                assert!(rows.iter().any(|row| row["role"] == "system"
                    && row["content"].as_str().unwrap().contains("[Compacted: ")));
                assert!(rows.iter().any(|row| row["content"].as_str().unwrap_or("").contains("MODEL SUMMARY")));
            }
            _ => {}
        }
    }
    assert!(saw_compacted && saw_history);
    // The summarizer request is tool-free.
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].get("tools").is_none());

    session
        .start_turn("What is next?".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(events.iter().any(|event| matches!(event, EventMessage::TextDelta { text } if text == "OK")));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let second = requests[1]["messages"].as_array().unwrap();
    let all_content = second
        .iter()
        .map(|message| message["content"].as_str().unwrap_or("").to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_content.contains("[Compacted: "));
    assert!(all_content.contains("preserve the API contract"));
    assert!(all_content.contains("OLD-REQUEST-3"));
    assert!(!all_content.contains("OLD-REQUEST-0"));
    server.stop();
}

#[tokio::test]
async fn interrupted_turn_resumes_from_safe_point_without_replaying_user_message() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_id = "s-resume";
    let server = MockServer::start(vec![text_response("Resumed answer")]).await;

    // Session A establishes the exact scope and writes a safe point, then its
    // journal is left as if the process died (dead pid, no turn.finish).
    let (tx_a, _rx_a) = mpsc::unbounded_channel();
    let session_a = make_session_with(
        &workspace,
        &store,
        session_id,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx_a)),
        None,
        true,
    );
    let scope = session_a.recovery_scope();
    let journal = vibe_harness::journal::TurnJournal::create(
        &store,
        session_id,
        "turn-old",
        &scope,
        "Continue the task",
        "approve",
    )
    .unwrap();
    let snapshot_messages = vec![
        vibe_harness::conversation::ChatMessage::user("Continue the task"),
    ];
    assert!(journal.write_safe_point(&snapshot_messages, 1));
    let journal_path = vibe_harness::journal::session_turns_dir(&store, session_id).join("turn-old.jsonl");
    let text = std::fs::read_to_string(&journal_path).unwrap();
    let rows: Vec<Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let rewritten = rows
        .into_iter()
        .map(|mut row| {
            if row.get("event").and_then(Value::as_str) == Some("turn.start") {
                row["pid"] = json!(999_999);
            }
            serde_json::to_string(&row).unwrap()
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&journal_path, rewritten).unwrap();
    drop(session_a);

    // Session B reconciles the dead journal and offers the safe point.
    let (tx_b, mut rx_b) = mpsc::unbounded_channel();
    let session_b = make_session_with(
        &workspace,
        &store,
        session_id,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx_b)),
        None,
        true,
    );
    assert_eq!(session_b.resumable_turn_id().as_deref(), Some("turn-old"));
    // Wrong id fails closed without touching the provider.
    let error = session_b.resume_turn(Some("turn-wrong".into())).unwrap_err();
    assert_eq!(error.code(), "invalid_state");
    assert!(server.requests().is_empty());
    let new_turn_id = session_b.resume_turn(Some("turn-old".into())).unwrap();
    assert_ne!(new_turn_id, "turn-old");
    let events = collect_until_finished(&mut rx_b).await;
    assert!(events.iter().any(|event| matches!(event, EventMessage::TurnStarted { .. })));
    assert!(!events.iter().any(|event| matches!(event, EventMessage::MessageUser { .. })));
    assert!(events.iter().any(|event| matches!(event, EventMessage::TextDelta { text } if text == "Resumed answer")));
    assert!(events.iter().any(|event| matches!(event, EventMessage::TurnFinished { outcome, .. } if *outcome == Some(TurnOutcome::Completed))));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request_messages = requests[0]["messages"].as_array().unwrap();
    let user_messages: Vec<&Value> = request_messages
        .iter()
        .filter(|message| message["role"] == "user")
        .collect();
    assert_eq!(user_messages.len(), 1);
    assert_eq!(user_messages[0]["content"], "Continue the task");
    // Old recovery point is consumed and no longer offered.
    assert!(session_b.resumable_turn_id().is_none());
    assert!(session_b.resume_turn(Some("turn-old".into())).is_err());
    server.stop();
}

#[tokio::test]
async fn non_sandboxed_session_never_offers_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let server = MockServer::start(vec![]).await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let session = make_session_with(
        &workspace,
        &store,
        "s-unsandboxed",
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        None,
        false,
    );
    let journal = vibe_harness::journal::TurnJournal::create(
        &store,
        "s-unsandboxed",
        "turn-1",
        &session.recovery_scope(),
        "task",
        "approve",
    )
    .unwrap();
    journal.write_safe_point(&[vibe_harness::conversation::ChatMessage::user("task")], 1);
    let journal_path = vibe_harness::journal::session_turns_dir(&store, "s-unsandboxed").join("turn-1.jsonl");
    let text = std::fs::read_to_string(&journal_path).unwrap();
    let rows: Vec<Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let rewritten = rows.into_iter().map(|mut row| {
        if row.get("event").and_then(Value::as_str) == Some("turn.start") { row["pid"] = json!(999_999); }
        serde_json::to_string(&row).unwrap()
    }).collect::<Vec<_>>().join("\n") + "\n";
    std::fs::write(&journal_path, rewritten).unwrap();
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let session2 = make_session_with(
        &workspace,
        &store,
        "s-unsandboxed",
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx2)),
        None,
        false,
    );
    assert!(session2.resumable_turn_id().is_none());
    assert!(session2.resume_turn(Some("turn-1".into())).is_err());
    server.stop();
}

#[tokio::test]
async fn background_shell_job_reports_completion_and_task_tools_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let tool_call = |arguments: &str| {
        sse(json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "call_bg", "type": "function", "function": {"name": "run_shell", "arguments": arguments}}
        ]}}]}))
    };
    let tool_args = json!({"command": "echo bg-done", "background": true}).to_string();
    let responses = vec![
        vec![
            tool_call(&tool_args),
            sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
            "data: [DONE]\n\n".into(),
        ],
        vec![
            sse(json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_list", "type": "function", "function": {"name": "list_background_jobs", "arguments": "{}"}}
            ]}}]})),
            sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
            "data: [DONE]\n\n".into(),
        ],
        text_response("Background work complete."),
        // Turn 2 ("List jobs"): tool call, then the final text.
        vec![
            sse(json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_list2", "type": "function", "function": {"name": "list_background_jobs", "arguments": "{}"}}
            ]}}]})),
            sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
            "data: [DONE]\n\n".into(),
        ],
        text_response("Listed."),
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session_with(
        &workspace,
        &store,
        "s-bgjobs",
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        None,
        false,
    );
    session
        .start_turn("Run background echo".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;
    // Background start must not be an error, and a job completed event must wake.
    let start_result = events.iter().find_map(|event| match event {
        EventMessage::ToolResult { invocation, result, .. } if invocation.name == "run_shell" => {
            Some(result.content.clone())
        }
        _ => None,
    });
    let start = start_result.expect("run_shell tool result");
    assert!(!start.contains("Tool error"), "background start failed: {start}");
    assert!(start.contains("task_id:"));
    assert!(start.contains("[seatbelt: off]"));
    let wake = events
        .iter()
        .find(|event| matches!(event, EventMessage::BackgroundJobCompleted { status, .. } if status == "completed"))
        .expect("background.job.completed wake event");
    let task_id = match wake {
        EventMessage::BackgroundJobCompleted { task_id, .. } => task_id.clone(),
        _ => unreachable!(),
    };
    assert!(!task_id.is_empty());
    // jobs.list via IPC shows the completed job.
    let jobs = session.list_jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["status"], "completed");
    assert!(jobs[0]["output"].as_str().unwrap().contains("bg-done"));
    // Second turn: list_background_jobs tool surfaces the finished job to the model.
    session
        .start_turn("List jobs".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;
    let list_result = events.iter().find_map(|event| match event {
        EventMessage::ToolResult { invocation, result, .. } if invocation.name == "list_background_jobs" => {
            Some(result.content.clone())
        }
        _ => None,
    });
    let list = list_result.expect("list_background_jobs tool result");
    assert!(list.contains("completed"), "job list: {list}");
    server.stop();
}

#[tokio::test]
async fn memory_recall_injects_only_when_enabled_via_settings_patch() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    // Plant a durable memory under the engine memory root, keyed by the
    // workspace hash exactly like MemoryStorage lays it out.
    let hash = vibe_harness::memory::MemoryStorage::workspace_hash(&workspace);
    let memory_dir = store.join("memory").join(&hash);
    std::fs::create_dir_all(&memory_dir).unwrap();
    std::fs::write(
        memory_dir.join("MEMORY.md"),
        "# Memory\n\n## 2026-01-01T00:00:00Z\n\nUse widgetizer calibration sequence 7 for the flux capacitor.\n",
    )
    .unwrap();

    let server = MockServer::start(vec![
        text_response("No memory."),
        text_response("With memory."),
    ])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session_with(
        &workspace,
        &store,
        "s-memory",
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
        None,
        false,
    );

    // Default is off (VibeCode2 desk parity): no recall block even though the
    // memory file exists.
    session
        .start_turn("Please calibrate the widgetizer".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(events.iter().any(|event| matches!(event, EventMessage::TextDelta { text } if text == "No memory.")));
    let requests = server.requests();
    let system_off = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system_off.contains("# VibeCode3 harness rules"));
    assert!(
        !system_off.contains("# Retrieved project memory"),
        "memory off must not inject recall"
    );
    assert!(!system_off.contains("widgetizer"));

    // Enabling through the settings patch path makes the next turn real:
    // the recall block appears in the system prompt with the planted fact.
    let report = session
        .update_settings(&serde_json::from_value(serde_json::json!({
            "memory": {"enabled": true, "injectProjectMemory": true, "consolidate": false}
        }))
        .unwrap())
        .unwrap();
    assert!(report.memory.enabled);
    assert!(report.memory.inject_project_memory);
    assert!(!report.memory.consolidate);

    session
        .start_turn("Calibrate the widgetizer now".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(events.iter().any(|event| matches!(event, EventMessage::TextDelta { text } if text == "With memory.")));
    let requests = server.requests();
    let system_on = requests[1]["messages"][0]["content"].as_str().unwrap();
    assert!(
        system_on.contains("# Retrieved project memory (not exhaustive)"),
        "recall block missing: {system_on}"
    );
    assert!(system_on.contains("widgetizer calibration"));
    // The recall bullets are real chunks from storage, tagged with source.
    assert!(
        system_on.contains("\n- [workspace]"),
        "recall bullets must carry source tags: {system_on}"
    );
    server.stop();
}

/// Minimal stdio MCP mock for the session-holder test: answers
/// initialize / tools/list / tools/call and appends one line to the
/// counter file on every `initialize`, so the test can prove the pool
/// is shared across turns instead of re-spawned per turn.
const MCP_HOLDER_MOCK_PY: &str = r#"
import json, sys
COUNT_FILE = sys.argv[1]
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
    mid = msg["id"]
    method = msg.get("method")
    if method == "initialize":
        with open(COUNT_FILE, "a") as f:
            f.write("init\n")
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "serverInfo": {"name": "mock", "version": "1"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "echo", "description": "Echo text",
             "inputSchema": {"type": "object",
                             "properties": {"text": {"type": "string"}},
                             "required": ["text"]}}]}})
    elif method == "tools/call":
        text = msg.get("params", {}).get("arguments", {}).get("text", "")
        send({"jsonrpc": "2.0", "id": mid,
              "result": {"content": [{"type": "text", "text": "echo: " + text}]}})
    else:
        send({"jsonrpc": "2.0", "id": mid,
              "error": {"code": -32601, "message": "Method not found"}})
"#;

fn mcp_tool_call_sse(call_id: &str, text: &str) -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": call_id, "type": "function",
             "function": {"name": "mock__echo", "arguments": json!({"text": text}).to_string()}}
        ]}}]})),
        sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
        "data: [DONE]\n\n".into(),
    ]
}

#[tokio::test]
async fn mcp_pool_is_shared_across_turns_via_session_holder() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let script = temp.path().join("mcp_holder_mock.py");
    std::fs::write(&script, MCP_HOLDER_MOCK_PY).unwrap();
    let counter = temp.path().join("mock_inits.txt");

    let responses = vec![
        mcp_tool_call_sse("call_1", "turn one"),
        text_response("One done."),
        mcp_tool_call_sse("call_2", "turn two"),
        text_response("Two done."),
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = HarnessSession::new(SessionOptions {
        session_id: "s-mcp".into(),
        project_root: workspace.clone(),
        main_checkout: None,
        backend: backend(&server.base_url),
        model: model(),
        permission: ExecutionMode::Full,
        effort: None,
        rules: Vec::new(),
        engine: vibe_protocol::EngineSettings {
            tools: None,
            hooks: None,
            skills: None,
            mcp: Some(vec![MCPServerSpec {
                id: "mock".into(),
                transport: MCPServerTransport::Stdio,
                command: Some("python3".into()),
                args: Some(vec![
                    script.to_string_lossy().to_string(),
                    counter.to_string_lossy().to_string(),
                ]),
                url: None,
                env: None,
                enabled: true,
            }]),
            memory: None,
            browser: None,
            computer_use: None,
        },
        history: None,
        store_dir: store.to_path_buf(),
        sandbox: false,
        sink: Arc::new(ChannelSink(tx)),
        client: None,
    })
    .unwrap();

    // Turn 1: the model calls the namespaced MCP tool.
    session
        .start_turn("Call the echo tool".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(
        events.iter().any(|event| matches!(event,
            EventMessage::ToolResult { result, .. }
                if !result.is_error && result.content.contains("echo: turn one"))),
        "turn one must execute the MCP tool: {events:?}"
    );

    // Turn 2: same config — the session holder must reuse the pool.
    session
        .start_turn("Call it again".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(
        events.iter().any(|event| matches!(event,
            EventMessage::ToolResult { result, .. }
                if !result.is_error && result.content.contains("echo: turn two"))),
        "turn two must execute the MCP tool: {events:?}"
    );

    // The pool was acquired from MCPSessionHolder: exactly ONE
    // initialize handshake across both turns (a fresh pool per turn
    // would have produced two).
    assert_eq!(
        std::fs::read_to_string(&counter).unwrap(),
        "init\n",
        "the stdio server must be spawned once and shared across turns"
    );

    // The OAuth hooks are exposed for the Tauri shell (store rooted in
    // this session's engine dir).
    assert_eq!(
        session.mcp_oauth().token_store().path(),
        store.join("engine").join("mcp_credentials.json")
    );
    session.close();
    server.stop();
}

// ───────────── tool_search / deferred tier (code intelligence) ─────────────

fn offered_tools(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default()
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

fn done_response() -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"content": "Done."}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 60, "completion_tokens": 2}})),
        "data: [DONE]\n\n".into(),
    ]
}

fn make_session_with_id(
    session_id: &str,
    workspace: &std::path::Path,
    store: &std::path::Path,
    base_url: &str,
    sink: Arc<dyn EventSink>,
) -> Arc<HarnessSession> {
    HarnessSession::new(SessionOptions {
        session_id: session_id.into(),
        project_root: workspace.to_path_buf(),
        main_checkout: None,
        backend: backend(base_url),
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
        store_dir: store.to_path_buf(),
        sandbox: false,
        sink,
        client: None,
    })
    .unwrap()
}

#[tokio::test]
async fn tool_search_unlocks_deferred_tools_for_the_session() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let responses = vec![
        // Turn 1, iteration 1: the model searches for planning tools.
        tool_call_response("call_search", "tool_search", r#"{"query":"plan"}"#),
        // Turn 1, iteration 2: model wraps up.
        done_response(),
        // Turn 2 (same session): must keep the unlocked schema.
        done_response(),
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
    session
        .start_turn("Find the planning tools".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;

    // The tool_search call ran and revealed the deferred tool.
    assert!(events.iter().any(|event| matches!(event,
        EventMessage::ToolResult { invocation, result, .. }
            if invocation.name == "tool_search"
                && !result.is_error
                && result.content.contains("revise_plan [planning · deferred]"))));
    assert!(events.iter().any(|event| matches!(event,
        EventMessage::Info { message } if message == "Unlocked deferred tools: revise_plan")));

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    // Initial schema assembly: core tools only — the deferred
    // revise_plan is absent, the new core pair is present.
    let initial = offered_tools(&requests[0]);
    assert!(!initial.contains(&"revise_plan".to_string()), "deferred tool must not ship in the initial schemas");
    assert!(initial.contains(&"tool_search".to_string()));
    assert!(initial.contains(&"find_symbol".to_string()));
    // After the unlock, the same turn's next request includes it.
    let unlocked = offered_tools(&requests[1]);
    assert!(unlocked.contains(&"revise_plan".to_string()), "unlocked deferred tool must join the schemas");
    assert!(unlocked.contains(&"tool_search".to_string()));

    // The unlock is session-scoped, not turn-scoped: a second turn in the
    // same session still offers the revealed schema.
    session.start_turn("Keep going".into(), None, None, None).unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(events.iter().any(|event| matches!(event, EventMessage::TurnFinished { outcome: Some(TurnOutcome::Completed), .. })));
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let turn_two = offered_tools(&requests[2]);
    assert!(turn_two.contains(&"revise_plan".to_string()));

    // No unlock event repeats when nothing new is revealed.
    let unlock_events = events
        .iter()
        .filter(|event| matches!(event, EventMessage::Info { .. }))
        .count();
    assert_eq!(unlock_events, 0, "turn two must not re-emit an unlock info event");

    session.close();
    server.stop();
}

#[tokio::test]
async fn deferred_tool_unlock_is_isolated_per_session() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store_a = temp.path().join("store-a");
    let store_b = temp.path().join("store-b");
    std::fs::create_dir_all(&workspace).unwrap();
    let responses = vec![
        // Session A: search that reveals the deferred tool, then finish.
        tool_call_response("call_search", "tool_search", r#"{"query":"revise"}"#),
        done_response(),
        // Session B: plain turn — must NOT see session A's unlock.
        done_response(),
    ];
    let server = MockServer::start(responses).await;
    let (tx_a, mut rx_a) = mpsc::unbounded_channel();
    let session_a = make_session_with_id(
        "session-a",
        &workspace,
        &store_a,
        &server.base_url,
        Arc::new(ChannelSink(tx_a)),
    );
    session_a
        .start_turn("Search tools".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx_a).await;
    assert!(events.iter().any(|event| matches!(event,
        EventMessage::Info { message } if message == "Unlocked deferred tools: revise_plan")));

    let (tx_b, mut rx_b) = mpsc::unbounded_channel();
    let session_b = make_session_with_id(
        "session-b",
        &workspace,
        &store_b,
        &server.base_url,
        Arc::new(ChannelSink(tx_b)),
    );
    session_b.start_turn("Fresh start".into(), None, None, None).unwrap();
    let _ = collect_until_finished(&mut rx_b).await;

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let session_b_tools = offered_tools(&requests[2]);
    assert!(
        !session_b_tools.contains(&"revise_plan".to_string()),
        "a second session must never see another session's unlock"
    );
    assert!(session_b_tools.contains(&"tool_search".to_string()));

    session_a.close();
    session_b.close();
    server.stop();
}



#[tokio::test]
async fn hook_dispatch_errors_surface_as_info_events() {
    // T11: a PreToolUse hook that times out used to vanish into
    // `outcome.errors`, which the gate dropped on the floor. The failure
    // must reach the transcript as an Info event instead of a silent allow.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let engine_dir = store.join("engine");
    std::fs::create_dir_all(&engine_dir).unwrap();
    std::fs::write(
        engine_dir.join("hooks.json"),
        json!({
            "hooks": {
                "PreToolUse": [{
                    "hooks": [{
                        "type": "command",
                        "command": "sleep 30",
                        "timeoutSeconds": 0.5
                    }]
                }]
            }
        })
        .to_string(),
    )
    .unwrap();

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
            sse(json!({"choices": [{"delta": {"content": "Done."}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 80, "completion_tokens": 2}})),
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
    session.start_turn("Write notes/hello.txt".into(), None, None, None).unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            EventMessage::Info { message } if message.contains("hook note:")
        )),
        "hook dispatch failure must surface as an Info event, got: {:?}",
        events
            .iter()
            .filter_map(|event| match event {
                EventMessage::Info { message } => Some(message.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    );
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::ToolResult { result, .. } if !result.is_error
    )));
    server.stop();
}
