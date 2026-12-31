//! Integration tests for the cua-driver MCP policy layer: the in-process
//! port of the Swift `CuaProxy` (same mock-provider pattern as
//! `tests/session.rs`). Covers the three wiring points the unit tests
//! cannot reach end-to-end:
//!
//! - the harness-prompt `hasCuaDriver` line follows the session's MCP
//!   prefs (Swift `Sidecar.hasCua`),
//! - `settings.update.computerUse` is accepted, validated and reported in
//!   `capabilities.inspect`,
//! - a cua tool call through a real mock stdio server is policy-checked
//!   and audited to `<store>/engine/cua-audit.jsonl`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};
use vibe_harness::engine::{EventSink, HarnessSession, SessionOptions};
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

/// A working mock cua-driver stdio MCP server (the same JSON-RPC loop the
/// mcp.rs unit tests use): lists `apps`/`computer`/`browser`/`fail` and
/// echoes `tools/call` params back as the result text.
const CUA_MOCK_SERVER_PY: &str = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj))
    sys.stdout.write("\n")
    sys.stdout.flush()

TOOLS = [
    {"name": "apps", "description": "Select or launch an app",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "computer", "description": "Act on the selected app",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "browser", "description": "Target a browser",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "fail", "description": "Always fails",
     "inputSchema": {"type": "object", "properties": {}}},
]

for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    mid = msg["id"]
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "serverInfo": {"name": "cua-mock", "version": "1"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}})
    elif method == "tools/call":
        name = msg.get("params", {}).get("name", "")
        if name == "fail":
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"content": [{"type": "text", "text": "cua exploded"}],
                             "isError": True}})
        else:
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"content": [{"type": "text",
                      "text": json.dumps(msg.get("params", {}))}]}})
    else:
        send({"jsonrpc": "2.0", "id": mid,
              "error": {"code": -32601, "message": "Method not found"}})
"#;

/// Writes the mock server to `dir` and returns the `MCPServerSpec` for it
/// with the exact id the policy layer intercepts.
fn cua_server_spec(dir: &std::path::Path, enabled: bool) -> MCPServerSpec {
    let script = dir.join("cua_mock_server.py");
    std::fs::write(&script, CUA_MOCK_SERVER_PY).unwrap();
    MCPServerSpec {
        id: "cua_driver".into(),
        transport: MCPServerTransport::Stdio,
        command: Some("python3".into()),
        args: Some(vec![script.to_string_lossy().to_string()]),
        url: None,
        env: None,
        enabled,
    }
}

fn make_session(
    workspace: &std::path::Path,
    store: &std::path::Path,
    base_url: &str,
    permission: ExecutionMode,
    sink: Arc<dyn EventSink>,
    mcp: Option<Vec<MCPServerSpec>>,
    computer_use: Option<vibe_protocol::ComputerUseSettings>,
) -> Arc<HarnessSession> {
    HarnessSession::new(SessionOptions {
        session_id: "s-cua-test".into(),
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
            mcp,
            memory: None,
            browser: None,
            computer_use,
        },
        history: None,
        store_dir: store.to_path_buf(),
        sandbox: false,
        sink,
        client: None,
    })
    .unwrap()
}

async fn collect_until_finished(rx: &mut mpsc::UnboundedReceiver<EventMessage>) -> Vec<EventMessage> {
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

fn plain_completion(text: &str) -> Vec<String> {
    vec![
        sse(json!({"choices": [{"delta": {"content": text}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".into(),
    ]
}

#[tokio::test]
async fn prompt_cua_line_follows_the_enabled_cua_server() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let server = MockServer::start(vec![plain_completion("hi")]).await;

    // Session WITH an enabled cua_driver server: the harness prompt says
    // to use only the cua_driver tools (Swift Sidecar.hasCua → true).
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Full,
        Arc::new(ChannelSink(tx)),
        Some(vec![cua_server_spec(temp.path(), true)]),
        None,
    );
    session.start_turn("hello".into(), None, None, None).unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(events
        .iter()
        .any(|event| matches!(event, EventMessage::TurnFinished { outcome: Some(TurnOutcome::Completed), .. })));
    let requests = server.requests();
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains("Computer use: use ONLY the `cua_driver__*` tools. Follow the loaded `cua-driver` skill."),
        "cua-enabled prompt must carry the cua line"
    );
    // The packed cua-driver skill is discovered for this session (scope
    // bundled, no disk file — Swift reports the nil fileURL the same way).
    let report = session.inspect_capabilities();
    let packed = report
        .skills
        .iter()
        .find(|skill| skill.id == "cua-driver")
        .expect("packed cua-driver skill in capabilities");
    assert_eq!(packed.scope, vibe_protocol::SkillScope::Bundled);
    assert_eq!(packed.path, "");

    // Session WITHOUT cua: the prompt carries the disabled line instead.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let plain_store = temp.path().join("store-plain");
    let session = make_session(
        &workspace,
        &plain_store,
        &server.base_url,
        ExecutionMode::Full,
        Arc::new(ChannelSink(tx)),
        Some(vec![cua_server_spec(temp.path(), false)]),
        None,
    );
    session.start_turn("hello".into(), None, None, None).unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(events
        .iter()
        .any(|event| matches!(event, EventMessage::TurnFinished { outcome: Some(TurnOutcome::Completed), .. })));
    let requests = server.requests();
    let system = requests.last().unwrap()["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains(
            "Computer use is not enabled in this chat unless `cua_driver__*` tools appear in your tool list."
        ),
        "cua-disabled prompt must carry the disabled line"
    );
    server.stop();
}

#[tokio::test]
async fn computer_use_settings_accepted_reported_and_a_cua_call_is_audited() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let server = MockServer::start(vec![
        // First model response: call the cua apps tool with a launch that
        // the session's default-deny policy refuses.
        vec![
            sse(json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_cua", "type": "function", "function": {
                    "name": "cua_driver__apps",
                    "arguments": "{\"launch\":\"Safari\"}"}}
            ]}}]})),
            sse(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})),
            "data: [DONE]\n\n".into(),
        ],
        plain_completion("Blocked by policy."),
    ])
    .await;

    let computer_use = vibe_protocol::ComputerUseSettings {
        default_app_access: vibe_protocol::ComputerUseAccess::Deny,
        apps: vec![vibe_protocol::ComputerUseAppRule {
            app: "Calculator".into(),
            access: vibe_protocol::ComputerUseAccess::Allow,
        }],
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &store,
        &server.base_url,
        ExecutionMode::Full,
        Arc::new(ChannelSink(tx)),
        Some(vec![cua_server_spec(temp.path(), true)]),
        Some(computer_use),
    );

    // Settings applied at session start are reported in capabilities.
    let report = session.inspect_capabilities();
    assert_eq!(
        report.computer_use.default_app_access,
        vibe_protocol::ComputerUseAccess::Deny
    );
    assert_eq!(report.computer_use.apps.len(), 1);
    assert_eq!(report.computer_use.apps[0].app, "Calculator");

    session.start_turn("open Safari".into(), None, None, None).unwrap();
    let events = collect_until_finished(&mut rx).await;

    // The tool result surfaces the local policy denial as a tool error.
    let tool_result = events
        .iter()
        .find_map(|event| match event {
            EventMessage::ToolResult { result, .. } => Some(result.clone()),
            _ => None,
        })
        .expect("cua tool result event");
    assert!(tool_result.is_error, "{:?}", tool_result.content);
    assert!(
        tool_result.content.contains(
            "Denied by VibeCode2 computer-use policy: Safari is not on the allow-list (default app access is deny)."
        ),
        "{}",
        tool_result.content
    );

    // The audit trail landed at <store>/engine/cua-audit.jsonl with the
    // proxy start record plus the deny decision.
    let audit_path: PathBuf = store.join("engine").join("cua-audit.jsonl");
    let text = std::fs::read_to_string(&audit_path).unwrap();
    let records: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2, "{text}");
    assert_eq!(records[0]["tool"], "_proxy");
    assert_eq!(records[0]["decision"], "start");
    assert_eq!(records[0]["app"], "python3");
    assert_eq!(records[1]["tool"], "apps");
    assert_eq!(records[1]["app"], "Safari");
    assert_eq!(records[1]["decision"], "deny");

    // settings.update after start also works and reports back.
    let patch: vibe_protocol::EngineSettings = serde_json::from_value(json!({
        "computerUse": {"defaultAppAccess": "allow", "apps": []}
    }))
    .unwrap();
    let report = session.update_settings(&patch).unwrap();
    assert_eq!(
        report.computer_use.default_app_access,
        vibe_protocol::ComputerUseAccess::Allow
    );
    assert!(report.computer_use.apps.is_empty());

    // Over the 60-app budget is rejected with the Swift message.
    let apps: Vec<Value> = (0..61)
        .map(|index| json!({"app": format!("App{index}"), "access": "allow"}))
        .collect();
    let too_many: vibe_protocol::EngineSettings = serde_json::from_value(json!({
        "computerUse": {"defaultAppAccess": "allow", "apps": apps}
    }))
    .unwrap();
    let error = session.update_settings(&too_many).unwrap_err();
    assert!(matches!(error, vibe_harness::engine::EngineError::BadRequest(ref message) if message == "at most 60 computer-use app rules"));
    server.stop();
}
