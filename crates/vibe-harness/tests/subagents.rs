//! Integration tests for the `task` tool and subagent child loops against a
//! real mock provider (MockServer over TCP, same harness pattern as
//! `tests/session.rs`).

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};
use vibe_harness::engine::{EventSink, HarnessSession, SessionOptions};
use vibe_protocol::{
    ApprovalDecision, BackendConfig, BackendKind, EventMessage, ExecutionMode, ModelSpec,
    TurnOutcome,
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
                let body_bytes =
                    &buffer[header_end..(header_end + content_length).min(buffer.len())];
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
) -> Arc<HarnessSession> {
    HarnessSession::new(SessionOptions {
        session_id: "s-subagents".into(),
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

fn text_response(text: &str) -> Vec<String> {
    vec![
        sse(
            json!({"choices": [{"delta": {"content": text}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 20, "completion_tokens": 4}}),
        ),
        "data: [DONE]\n\n".into(),
    ]
}

/// One complete `task` tool call from the model.
fn task_call(arguments: &str) -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "call_task", "type": "function", "function": {"name": "task", "arguments": arguments}}
        ]}}]})),
        sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
        "data: [DONE]\n\n".into(),
    ]
}

/// One complete tool call for any tool name (same wire shape as `task_call`).
fn tool_call_response(name: &str, arguments: &str, id: &str) -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": arguments}}
        ]}}]})),
        sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
        "data: [DONE]\n\n".into(),
    ]
}

/// Collect the turn's events, answering every approval row with the
/// given decision policy. Ask-mode turns (parent and child alike) block
/// on `approval.requested`, so the loop must resolve rows as they arrive.
async fn drive_turn_resolving_approvals(
    session: &Arc<HarnessSession>,
    rx: &mut mpsc::UnboundedReceiver<EventMessage>,
    answer: impl Fn(&str) -> ApprovalDecision,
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
        if let EventMessage::ApprovalRequested { id, tool_name, .. } = &event {
            session.resolve_approval(id, answer(tool_name));
        }
        events.push(event);
        if done {
            break;
        }
    }
    events
}

fn approval_requests_for(events: &[EventMessage], tool_name: &str) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            EventMessage::ApprovalRequested { id, tool_name: name, .. }
                if name == tool_name =>
            {
                Some(id.clone())
            }
            _ => None,
        })
        .collect()
}

fn tool_names_of(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn task_tool_result(events: &[EventMessage]) -> String {
    events
        .iter()
        .find_map(|event| match event {
            EventMessage::ToolResult { invocation, result } if invocation.name == "task" => {
                Some(result.content.clone())
            }
            _ => None,
        })
        .expect("task tool result event")
}

const EXPLORE_SET: &[&str] = &[
    "read_file",
    "list_directory",
    "glob_files",
    "grep_code",
    "git_status",
    "git_diff",
];

#[tokio::test]
async fn foreground_task_round_trips_child_answer_with_explore_toolset() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(workspace.join("src/main.rs"), "fn main() {}\n").unwrap();

    let tool_args = json!({
        "prompt": "Find the entry point",
        "description": "find entry point",
        "subagent_type": "explore"
    })
    .to_string();
    let responses = vec![
        task_call(&tool_args),
        text_response("The entry point is src/main.rs — a thin wrapper that boots the engine."),
        text_response("Done."),
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
    );
    session
        .start_turn("Find the entry point".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;

    // The task tool result carries the child's final answer plus the meta block.
    let result = task_tool_result(&events);
    assert!(
        result.contains("The entry point is src/main.rs — a thin wrapper that boots the engine."),
        "task result: {result}"
    );
    assert!(result.contains("<subagent_meta>"), "task result: {result}");
    assert!(result.contains("type: explore"), "task result: {result}");
    assert!(
        result.contains("background: false"),
        "task result: {result}"
    );
    assert!(result.contains("iterations: 1"), "task result: {result}");
    assert!(
        result.contains("summary_only: true"),
        "task result: {result}"
    );
    assert!(result.contains("agent_id: agent_"), "task result: {result}");
    // Explore preset scrubbed nothing (all 6 tools exist in the harness).
    assert!(!result.contains("tool_strip:"), "task result: {result}");
    let finished = events.iter().find_map(|event| match event {
        EventMessage::TurnFinished { outcome, .. } => *outcome,
        _ => None,
    });
    assert_eq!(finished, Some(TurnOutcome::Completed));

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    // Request 1: parent sees the `task` tool in its own list.
    assert!(tool_names_of(&requests[0]).contains(&"task".to_string()));

    // Request 2: the child — restricted read-only explore toolset.
    let child = &requests[1];
    let child_tools = tool_names_of(child);
    assert!(!child_tools.is_empty());
    let mut sorted_child = child_tools.clone();
    sorted_child.sort();
    let mut expected: Vec<String> = EXPLORE_SET.iter().map(|name| name.to_string()).collect();
    expected.sort();
    assert_eq!(sorted_child, expected, "child tools: {child_tools:?}");
    assert!(
        !child_tools.contains(&"task".to_string()),
        "child sees the task tool"
    );
    assert!(!child_tools.contains(&"write_file".to_string()));
    assert!(!child_tools.contains(&"run_shell".to_string()));
    // Child sampling: Swift SamplingParams(temperature: 0.2, topP: 0.95, maxTokens: 4096).
    assert_eq!(child["temperature"].as_f64(), Some(0.2));
    assert_eq!(child["max_tokens"].as_u64(), Some(4096));
    // Child messages: harness system prompt + explore prompt + the bare task prompt.
    let messages = child["messages"].as_array().unwrap();
    let system = messages[0]["content"].as_str().unwrap();
    assert!(system.contains("# VibeCode3 harness rules"));
    assert!(system.contains("You are a fast, read-only codebase exploration agent"));
    let user = messages
        .iter()
        .find(|message| message["role"] == "user")
        .expect("child user message");
    assert_eq!(user["content"], "Find the entry point");

    // Request 3: the parent's follow-up carries the child's answer as the tool result.
    let follow_up = requests[2]["messages"].as_array().unwrap();
    assert!(follow_up.iter().any(|message| message["role"] == "tool"
        && message["content"]
            .as_str()
            .unwrap()
            .contains("The entry point is src/main.rs")));
    server.stop();
}

#[tokio::test]
async fn general_purpose_child_gets_the_wider_toolset() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    let tool_args = json!({
        "prompt": "Implement the feature",
        "description": "implement feature",
        "subagent_type": "general-purpose"
    })
    .to_string();
    let responses = vec![
        task_call(&tool_args),
        text_response("Implemented and verified."),
        text_response("Done."),
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
    );
    session
        .start_turn("Implement the feature".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;

    let result = task_tool_result(&events);
    assert!(
        result.contains("Implemented and verified."),
        "task result: {result}"
    );
    assert!(
        result.contains("type: general-purpose"),
        "task result: {result}"
    );

    let requests = server.requests();
    let child_tools = tool_names_of(&requests[1]);
    assert!(
        child_tools.contains(&"write_file".to_string()),
        "child tools: {child_tools:?}"
    );
    assert!(
        child_tools.contains(&"edit_file".to_string()),
        "child tools: {child_tools:?}"
    );
    assert!(
        child_tools.contains(&"apply_patch".to_string()),
        "child tools: {child_tools:?}"
    );
    assert!(
        child_tools.contains(&"run_shell".to_string()),
        "child tools: {child_tools:?}"
    );
    assert!(
        child_tools.contains(&"create_plan".to_string()),
        "child tools: {child_tools:?}"
    );
    assert!(
        !child_tools.contains(&"task".to_string()),
        "child sees the task tool"
    );
    assert!(child_tools.len() > EXPLORE_SET.len());
    // fetch_url / web_search / apple_docs are declared in the Swift
    // SubagentCatalog AND registered in the harness now — the child really
    // gets them (previously they were scrubbed as unimplemented names).
    assert!(child_tools.contains(&"fetch_url".to_string()));
    assert!(child_tools.contains(&"web_search".to_string()));
    assert!(child_tools.contains(&"apple_docs".to_string()));
    // Names still absent from the Rust registry keep being scrubbed before
    // the child ever saw a schema, and the strip is surfaced in the meta
    // block (Swift AgentToolAllowlist parity).
    assert!(!child_tools.contains(&"build_xcode".to_string()));
    assert!(result.contains("tool_strip:"), "task result: {result}");
    assert!(
        result.contains("tool_strip_status: Tool strip (general-purpose):"),
        "task result: {result}"
    );
    // The GP child keeps the harness system prompt plus the GP type prompt.
    let messages = requests[1]["messages"].as_array().unwrap();
    let system = messages[0]["content"].as_str().unwrap();
    assert!(system.contains("Complete the assigned task directly."));
    server.stop();
}

#[tokio::test]
async fn background_task_returns_task_id_immediately_and_completes_with_summary() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    let tool_args = json!({
        "prompt": "Audit the workspace",
        "description": "audit workspace",
        "subagent_type": "explore",
        "run_in_background": true
    })
    .to_string();
    // The background child and the parent's follow-up model call race for
    // the remaining response slots, so both carry the same text.
    let responses = vec![
        task_call(&tool_args),
        text_response("Background report ready."),
        text_response("Background report ready."),
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
    );
    session
        .start_turn("Audit the workspace".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;

    // The tool returned immediately with the task_id (Swift background body).
    let result = task_tool_result(&events);
    assert!(
        result.contains("Background subagent started."),
        "task result: {result}"
    );
    assert!(
        result.contains("Use get_task_output / wait_tasks / kill_task."),
        "task result: {result}"
    );
    assert!(result.contains("background: true"), "task result: {result}");
    assert!(result.contains("status: running"), "task result: {result}");
    let task_id = result
        .lines()
        .find_map(|line| line.strip_prefix("task_id: "))
        .expect("task_id line")
        .trim()
        .to_string();
    assert!(!task_id.is_empty());

    // The job settles with the child's summary as its output.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut settled = None;
    while settled.is_none() {
        for job in session.list_jobs() {
            if job["id"].as_str() == Some(task_id.as_str()) {
                if job["status"].as_str() != Some("running") {
                    settled = Some(job);
                    break;
                }
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "background subagent never settled; result was: {result}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let settled = settled.unwrap();
    assert_eq!(settled["kind"], "subagent");
    assert_eq!(settled["status"], "completed");
    assert!(settled["output"]
        .as_str()
        .unwrap()
        .contains("Background report ready."));

    // The completion wake event fired for the subagent job (possibly
    // before TurnFinished — scan the collected events, then the channel).
    let wake_in = |event: &EventMessage| match event {
        EventMessage::BackgroundJobCompleted {
            task_id: id,
            kind,
            status,
            ..
        } => id == &task_id && kind == "subagent" && status == "completed",
        _ => false,
    };
    if !events.iter().any(wake_in) {
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let event = timeout(remaining, rx.recv())
                .await
                .expect("wake event timeout")
                .expect("event channel closed");
            if wake_in(&event) {
                break;
            }
        }
    }

    // One recorded request is the child with the explore-restricted toolset
    // (whichever slot it raced into) and no `task` tool.
    let requests = server.requests();
    let child_request = requests
        .iter()
        .find(|request| {
            let tools = tool_names_of(request);
            !tools.is_empty()
                && tools
                    .iter()
                    .all(|name| EXPLORE_SET.contains(&name.as_str()))
        })
        .expect("child request with the explore toolset");
    assert!(!tool_names_of(child_request).contains(&"task".to_string()));
    server.stop();
}

#[tokio::test]
async fn child_task_calls_are_refused_at_the_allowlist_seam() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    let parent_args = json!({
        "prompt": "Explore and try to delegate",
        "description": "explore",
        "subagent_type": "explore"
    })
    .to_string();
    let nested_args = json!({
        "prompt": "Nested spawn",
        "description": "nested",
        "subagent_type": "explore"
    })
    .to_string();
    let responses = vec![
        task_call(&parent_args),
        // The child tries to spawn a sub-sub-agent anyway.
        task_call(&nested_args),
        text_response("Gave up on nesting."),
        text_response("Parent done."),
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
    );
    session
        .start_turn("Explore and try to delegate".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;

    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    // The child's continuation carries the refusal: `task` is not in the
    // child allowlist (Swift SubAgentRunner allowlist seam). The depth gate
    // in the tool itself is the second, defensive layer.
    let child_follow_up = requests[2]["messages"].as_array().unwrap();
    assert!(
        child_follow_up
            .iter()
            .any(|message| message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .unwrap()
                    .contains("Tool 'task' is not available to this sub-agent.")),
        "child follow-up: {child_follow_up:?}"
    );
    // The child still finished and its summary reached the parent.
    let result = task_tool_result(&events);
    assert!(
        result.contains("Gave up on nesting."),
        "task result: {result}"
    );
    server.stop();
}

#[tokio::test]
async fn unknown_subagent_type_falls_back_to_general_purpose_like_swift() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    // Swift SubagentType.parse maps unknown names to general-purpose; there
    // is no unknown-type error (ToolAuthorization notes "omitted/unknown
    // types default to general-purpose"). The port must match.
    let tool_args = json!({
        "prompt": "Research the banana module",
        "description": "banana research",
        "subagent_type": "banana-researcher"
    })
    .to_string();
    let responses = vec![
        task_call(&tool_args),
        text_response("No banana module exists."),
        text_response("Done."),
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Approve,
        Arc::new(ChannelSink(tx)),
    );
    session
        .start_turn("Research the banana module".into(), None, None, None)
        .unwrap();
    let events = collect_until_finished(&mut rx).await;

    let result = task_tool_result(&events);
    assert!(
        result.contains("No banana module exists."),
        "task result: {result}"
    );
    assert!(
        result.contains("type: general-purpose"),
        "task result: {result}"
    );

    // The child ran with the general-purpose (write-capable) toolset.
    let requests = server.requests();
    let child_tools = tool_names_of(&requests[1]);
    assert!(
        child_tools.contains(&"write_file".to_string()),
        "child tools: {child_tools:?}"
    );
    assert!(!child_tools.contains(&"task".to_string()));
    server.stop();
}

// ─────────────────── W3: subagent Always/Never grants ──────────────────────

#[tokio::test]
async fn subagent_always_grant_is_remembered_across_identical_child_calls() {
    // W3: the approval sheet offers "Always" on a subagent's tool call
    // too. That answer must persist for the session exactly like the
    // parent engine's does (Swift `RememberedGrants.shared` is process
    // state — a child's grant and the parent's are the same store), so
    // the child's next identical call runs without asking again.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    let task_args = json!({
        "prompt": "Run the command twice",
        "description": "run twice",
        "subagent_type": "general-purpose"
    })
    .to_string();
    let shell_args = json!({"command": "echo marker"}).to_string();
    let responses = vec![
        task_call(&task_args),
        tool_call_response("run_shell", &shell_args, "call_child_shell"),
        tool_call_response("run_shell", &shell_args, "call_child_shell"),
        text_response("Ran it twice."),
        text_response("Parent done."),
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Ask,
        Arc::new(ChannelSink(tx)),
    );
    session
        .start_turn("Run the command twice".into(), None, None, None)
        .unwrap();
    let events = drive_turn_resolving_approvals(&session, &mut rx, |tool| {
        if tool == "task" {
            ApprovalDecision::Once
        } else {
            ApprovalDecision::Always
        }
    })
    .await;

    // Exactly ONE approval row for run_shell: the second identical call
    // must ride the Always grant instead of evaporating it.
    let shell_approvals = approval_requests_for(&events, "run_shell");
    assert_eq!(
        shell_approvals.len(),
        1,
        "an Always answer on a subagent call must persist for the session (W3); rows: {shell_approvals:?}"
    );

    // Both child calls really ran. Child tool results raise no parent-sink
    // events (the task result is the only child-visible row), so the
    // proof is the child conversation the mock provider recorded.
    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let tool_marker_count = |request: &Value| {
        request["messages"]
            .as_array()
            .map(|messages| {
                messages
                    .iter()
                    .filter(|message| message["role"] == "tool")
                    .filter(|message| {
                        message["content"].as_str().map(|content| content.contains("marker")).unwrap_or(false)
                    })
                    .count()
            })
            .unwrap_or(0)
    };
    // The child's second request carries the first run_shell result; its
    // third carries both — neither may be a permission error.
    assert_eq!(tool_marker_count(&requests[2]), 1);
    assert_eq!(tool_marker_count(&requests[3]), 2);
    for request in [&requests[2], &requests[3]] {
        assert!(
            serde_json::to_string(request)
                .unwrap()
                .contains("Permission denied")
                == false,
            "the granted child calls must not be denied: {request:?}"
        );
    }

    let finished = events.iter().find_map(|event| match event {
        EventMessage::TurnFinished { outcome, .. } => *outcome,
        _ => None,
    });
    assert_eq!(finished, Some(TurnOutcome::Completed));
    server.stop();
}

#[tokio::test]
async fn parent_session_grants_authorize_identical_child_calls() {
    // W3's other half: the session's existing Always grants — earned on
    // the parent's own call — are honored in child dispatch, so a child
    // making the identical call produces no second approval row.
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    let task_args = json!({
        "prompt": "Run the shared command",
        "description": "run shared",
        "subagent_type": "general-purpose"
    })
    .to_string();
    let shell_args = json!({"command": "echo shared"}).to_string();
    let responses = vec![
        tool_call_response("run_shell", &shell_args, "call_parent_shell"),
        task_call(&task_args),
        tool_call_response("run_shell", &shell_args, "call_child_shell"),
        text_response("Child used the grant."),
        text_response("Parent done."),
    ];
    let server = MockServer::start(responses).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Ask,
        Arc::new(ChannelSink(tx)),
    );
    session
        .start_turn("Run the shared command".into(), None, None, None)
        .unwrap();
    let events = drive_turn_resolving_approvals(&session, &mut rx, |tool| {
        if tool == "task" {
            ApprovalDecision::Once
        } else {
            ApprovalDecision::Always
        }
    })
    .await;

    // The child's call succeeded — the parent's grant covered it. Child
    // tool results raise no parent-sink events, so the proof is the child
    // conversation the mock provider recorded: exactly one run_shell
    // result, and it is the command's output, not a permission error.
    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let child_final = &requests[3];
    let child_tool_messages: Vec<&Value> = child_final["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| message["role"] == "tool")
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(child_tool_messages.len(), 1, "{child_final:?}");
    let content = child_tool_messages[0]["content"].as_str().unwrap();
    assert!(content.contains("shared"), "child result: {content}");
    assert!(
        !content.contains("Permission denied"),
        "the child's call must ride the session grant, not be denied: {content}"
    );

    // Only the parent's own run_shell asked; the child's identical call
    // consulted the session grant instead of raising a new row.
    let shell_approvals = approval_requests_for(&events, "run_shell");
    assert_eq!(
        shell_approvals.len(),
        1,
        "a child's call must honor the session's Always grant (W3); rows: {shell_approvals:?}"
    );
    server.stop();
}
