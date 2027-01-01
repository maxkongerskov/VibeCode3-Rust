//! T15/T16/W10 regression tests: memory and skills degradation must be
//! visible, never silent.
//!
//! - T16 — `end_turn_capture` failures (the turn's session log is dream's
//!   fuel) must surface as a visible Info event, like the Swift
//!   `captureEndOfTurnMemory` warning the code cites.
//! - W10 — a corrupt `index.jsonl` or an unreadable SKILL.md must leave a
//!   trace instead of silently vanishing from memory/discovery.
//! - W10 — skill toggles for undiscovered or non-managed skills must fail
//!   loudly instead of returning Ok while persisting nothing.
//!
//! The mocks are raw HTTP over real TCP sockets like `invariants.rs` /
//! `session.rs`: each canned response is a complete HTTP exchange written
//! verbatim.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};
use vibe_harness::engine::{EventSink, HarnessSession, SessionOptions};
use vibe_harness::memory::{engine_memory_root, MemoryStorage};
use vibe_harness::NoopEventSink;
use vibe_protocol::{
    BackendConfig, BackendKind, EngineSettings, EventMessage, ExecutionMode, MCPServerSpec,
    MCPServerTransport, MemorySettings, ModelSpec, SkillToggle, TurnOutcome,
};

struct ChannelSink(mpsc::UnboundedSender<EventMessage>);
impl EventSink for ChannelSink {
    fn emit(&self, event: EventMessage) {
        let _ = self.0.send(event);
    }
}

struct RawMockServer {
    base_url: String,
    shutdown: tokio::sync::oneshot::Sender<()>,
}

impl RawMockServer {
    /// Serve `responses` (complete HTTP responses, bytes written
    /// verbatim) one per request, in order. Past the scripted replies the
    /// server answers an empty SSE stream so an unexpected extra request
    /// finishes the turn instead of hanging.
    async fn start(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown, mut shutdown_rx) = tokio::sync::oneshot::channel();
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
                // Drain the request body before replying (like
                // invariants.rs): answering before the client finished
                // writing makes hyper see a truncated exchange.
                let header_end = buffer
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|pos| pos + 4)
                    .unwrap_or(buffer.len());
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
                let response = responses
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: [DONE]\n\n".into()
                    });
                index += 1;
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            shutdown,
        }
    }

    fn stop(self) {
        let _ = self.shutdown.send(());
    }
}

/// A plain `application/json` completion — the non-streaming shape the
/// backend falls back to.
fn json_response(body: &Value) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}"
    )
}

fn completion_response(text: &str) -> String {
    json_response(&json!({
        "id": "chatcmpl-mem",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": text},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
    }))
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
        supports_thinking: Some(true),
        supports_vision: Some(false),
        family: None,
        quantization: None,
        compatibility: None,
    }
}

fn engine_settings(memory: MemorySettings) -> EngineSettings {
    EngineSettings {
        tools: None,
        hooks: None,
        skills: None,
        mcp: None,
        memory: Some(memory),
        browser: None,
        computer_use: None,
    }
}

fn make_session(
    session_id: &str,
    workspace: &Path,
    store: &Path,
    base_url: &str,
    engine: EngineSettings,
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
        engine,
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

fn info_messages(events: &[EventMessage]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            EventMessage::Info { message } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// Where the engine roots this workspace's memory store:
/// `<store>/memory/<slug>-<hash8>`, keyed by the project root exactly like
/// `MemoryBackend::new` does at turn start.
fn memory_workspace_dir(store: &Path, project_root: &Path) -> PathBuf {
    engine_memory_root(store).join(MemoryStorage::workspace_hash(project_root))
}

fn run_simple_turn(
    session: &Arc<HarnessSession>,
) -> Result<String, vibe_harness::engine::EngineError> {
    session.start_turn(
        "Should we isolate agent edits with git worktrees?".into(),
        None,
        None,
        None,
    )
}

// ───────────── T16: end_turn_capture failures are visible ─────────────

#[tokio::test]
async fn end_turn_capture_failure_emits_visible_info_event() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    // Break exactly the end-of-turn capture: the memory store root becomes
    // a *file*, so `ensure_dirs` — the first thing every capture path
    // touches — fails for every workspace. The turn itself completes
    // normally; the failure is in the memory layer only. (A break inside
    // the workspace's own memory dir cannot fire here: workspaces under
    // the OS temp dir are flagged ephemeral, and an ephemeral storage
    // skips session-log writes with Ok before touching that path.)
    let memory_root = engine_memory_root(&store);
    std::fs::create_dir_all(memory_root.parent().unwrap()).unwrap();
    std::fs::write(&memory_root, b"not a directory").unwrap();

    let server = RawMockServer::start(vec![completion_response(
        "Decision: always use git worktrees for agent edits.",
    )])
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-t16",
        &workspace,
        &store,
        &server.base_url,
        engine_settings(MemorySettings {
            enabled: true,
            inject_project_memory: true,
            consolidate: false,
            dream_llm: None,
        }),
        Arc::new(ChannelSink(tx)),
    );

    run_simple_turn(&session).unwrap();
    let events = collect_until_finished(&mut rx).await;
    assert!(events.iter().any(|event| matches!(
        event,
        EventMessage::TurnFinished {
            outcome: Some(TurnOutcome::Completed),
            ..
        }
    )));

    // T16: the discarded Err used to lose the turn's memory with no trace.
    let infos = info_messages(&events);
    assert!(
        infos
            .iter()
            .any(|message| message.to_ascii_lowercase().contains("memory capture failed")),
        "end_turn_capture failure must be visible: {infos:?}"
    );
    assert!(
        infos
            .iter()
            .any(|message| message.contains(memory_root.display().to_string().as_str())),
        "the failure must name the broken store: {infos:?}"
    );
    session.close();
    server.stop();
}

// ───────────── W10: corrupt index.jsonl is reported, not empty ─────────────

#[tokio::test]
async fn corrupt_memory_index_is_reported_not_silently_treated_as_empty() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    let memory_dir = memory_workspace_dir(&store, &workspace);
    std::fs::create_dir_all(&memory_dir).unwrap();
    std::fs::write(
        memory_dir.join("index.jsonl"),
        "this is not json\nalso not json\n",
    )
    .unwrap();

    let server = RawMockServer::start(vec![completion_response("Fine.")]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-corrupt-index",
        &workspace,
        &store,
        &server.base_url,
        engine_settings(MemorySettings {
            enabled: true,
            inject_project_memory: true,
            consolidate: false,
            dream_llm: None,
        }),
        Arc::new(ChannelSink(tx)),
    );

    run_simple_turn(&session).unwrap();
    let events = collect_until_finished(&mut rx).await;

    let infos = info_messages(&events);
    assert!(
        infos
            .iter()
            .any(|message| message.contains("2 unreadable entries")
                && message.contains("index.jsonl")),
        "a corrupt index must be reported with the dropped-entry count: {infos:?}"
    );

    session.close();
    server.stop();
}

// ───────────── W10: unreadable SKILL.md is reported, not skipped ─────────────

#[tokio::test]
async fn unreadable_skill_md_is_reported_not_silently_skipped() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    let broken_dir = workspace.join(".vibecoder/skills/broken-skill");
    std::fs::create_dir_all(&broken_dir).unwrap();
    // Invalid UTF-8: read_to_string fails and the skill silently
    // vanished from discovery.
    std::fs::write(broken_dir.join("SKILL.md"), [0xff, 0xfe, b'x']).unwrap();

    let server = RawMockServer::start(vec![completion_response("Fine.")]).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        "s-broken-skill",
        &workspace,
        &store,
        &server.base_url,
        engine_settings(MemorySettings {
            enabled: true,
            inject_project_memory: false,
            consolidate: false,
            dream_llm: None,
        }),
        Arc::new(ChannelSink(tx)),
    );

    // The skill is really absent from the report (it cannot be offered),
    // and the skip is visible.
    let report = session.inspect_capabilities();
    assert!(!report.skills.iter().any(|skill| skill.id == "broken-skill"));

    run_simple_turn(&session).unwrap();
    let events = collect_until_finished(&mut rx).await;

    let infos = info_messages(&events);
    assert!(
        infos
            .iter()
            .any(|message| message.contains("broken-skill")
                && message.contains("could not be read")),
        "an unreadable SKILL.md must leave a trace: {infos:?}"
    );

    session.close();
    server.stop();
}

// ───────────── W10: skill toggles fail loudly when they persist nothing ─────────────

#[test]
fn skill_toggle_for_undiscovered_skill_errors_loudly() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();
    let session = make_session(
        "s-unknown-toggle",
        &workspace,
        &store,
        "http://127.0.0.1:9/v1",
        engine_settings(MemorySettings {
            enabled: false,
            inject_project_memory: false,
            consolidate: false,
            dream_llm: None,
        }),
        Arc::new(NoopEventSink),
    );

    let patch = EngineSettings {
        skills: Some(vec![SkillToggle {
            id: "no-such-skill".into(),
            enabled: false,
        }]),
        ..engine_settings(MemorySettings {
            enabled: false,
            inject_project_memory: false,
            consolidate: false,
            dream_llm: None,
        })
    };
    let error = session.update_settings(&patch).unwrap_err();
    assert_eq!(error.code(), "bad_request");
    assert!(
        error.message().contains("no-such-skill"),
        "the error must name the skill: {}",
        error.message()
    );
    assert!(
        error.message().contains("discover"),
        "the error must say why the toggle cannot persist: {}",
        error.message()
    );
    session.close();
}

#[test]
fn skill_toggle_for_non_managed_skill_errors_loudly() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let store = temp.path().join("store");
    std::fs::create_dir_all(&workspace).unwrap();

    // The packed cua-driver skill (scope Bundled, no file) is discovered
    // when a cua_driver MCP server is enabled — and it is not
    // toggle-managed. Toggling it used to silently no-op while
    // update_settings returned Ok.
    let engine = EngineSettings {
        mcp: Some(vec![MCPServerSpec {
            id: "cua_driver".into(),
            transport: MCPServerTransport::Stdio,
            command: Some("/usr/bin/true".into()),
            args: Some(Vec::new()),
            url: None,
            env: None,
            enabled: true,
        }]),
        ..engine_settings(MemorySettings {
            enabled: false,
            inject_project_memory: false,
            consolidate: false,
            dream_llm: None,
        })
    };
    let session = make_session(
        "s-cua-toggle",
        &workspace,
        &store,
        "http://127.0.0.1:9/v1",
        engine,
        Arc::new(NoopEventSink),
    );
    let report = session.inspect_capabilities();
    assert!(
        report
            .skills
            .iter()
            .any(|skill| skill.id == "cua-driver" && !skill.managed),
        "the packed cua-driver skill must be discovered and non-managed"
    );

    let patch = EngineSettings {
        skills: Some(vec![SkillToggle {
            id: "cua-driver".into(),
            enabled: false,
        }]),
        ..engine_settings(MemorySettings {
            enabled: false,
            inject_project_memory: false,
            consolidate: false,
            dream_llm: None,
        })
    };
    let error = session.update_settings(&patch).unwrap_err();
    assert_eq!(error.code(), "bad_request");
    assert!(
        error.message().contains("cua-driver"),
        "the error must name the skill: {}",
        error.message()
    );
    assert!(
        error.message().contains("managed"),
        "the error must say the SKILL.md is not toggle-managed: {}",
        error.message()
    );
    session.close();
}
