// Prepare-ahead (background) compaction — the port of the Swift sidecar's
// CompactionPolicy / HeldCompactionSummary flow (BackgroundCompaction.swift +
// Sidecar.scheduleBackgroundCompactionIfNeeded / finishBackgroundCompaction /
// applyBackgroundCompactionIfDue).
//
// A summary is pre-generated in the background once the active context
// reaches 60% of the trigger, held with its prefix fingerprint, and swapped
// in at trigger time without re-summarizing while the fingerprint matches.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use vibe_harness::compaction::{active_messages, estimate_tokens, prepare_tokens, trigger_tokens};
use vibe_harness::conversation::ChatMessage;
use vibe_harness::engine::{EventSink, HarnessSession, SessionOptions};
use vibe_protocol::{
    BackendConfig, BackendKind, EventMessage, ExecutionMode, ModelSpec, UserAttachment,
};

const CONTEXT: i64 = 32_768;

struct ChannelSink(mpsc::UnboundedSender<EventMessage>);

impl EventSink for ChannelSink {
    fn emit(&self, event: EventMessage) {
        let _ = self.0.send(event);
    }
}

/// Content-aware mock backend: compaction summarize requests are answered
/// with `SUMMARY#<n>` (n = serve order), every other completion with a
/// plain assistant reply that ends the turn.
struct MockServer {
    base_url: String,
    summarize_count: Arc<AtomicUsize>,
    normal_count: Arc<AtomicUsize>,
    normal_requests: Arc<Mutex<Vec<Value>>>,
    shutdown: tokio::sync::oneshot::Sender<()>,
}

impl MockServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let summarize_count = Arc::new(AtomicUsize::new(0));
        let normal_count = Arc::new(AtomicUsize::new(0));
        let normal_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let (shutdown, mut shutdown_rx) = tokio::sync::oneshot::channel();
        let server_summarize = Arc::clone(&summarize_count);
        let server_normal = Arc::clone(&normal_count);
        let server_requests = Arc::clone(&normal_requests);
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    result = listener.accept() => result,
                };
                let Ok((mut socket, _)) = accepted else { break };
                let summarize_count = Arc::clone(&server_summarize);
                let normal_count = Arc::clone(&server_normal);
                let normal_requests = Arc::clone(&server_requests);
                tokio::spawn(async move {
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
                        if buffer.len() > 4_000_000 {
                            break;
                        }
                    }
                    let Some(header_end) = buffer
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                        .map(|pos| pos + 4)
                    else {
                        return;
                    };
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
                        let read = match socket.read(&mut temp).await {
                            Ok(0) => break,
                            Ok(read) => read,
                            Err(_) => break,
                        };
                        buffer.extend_from_slice(&temp[..read]);
                    }
                    let body_bytes =
                        &buffer[header_end..(header_end + content_length).min(buffer.len())];
                    let Ok(body) = serde_json::from_slice::<Value>(body_bytes) else {
                        return;
                    };
                    let system = body
                        .pointer("/messages/0/content")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let content = if system.contains("# VibeCode3 compaction summary") {
                        let served = summarize_count.fetch_add(1, Ordering::SeqCst) + 1;
                        format!("SUMMARY#{served}")
                    } else {
                        normal_count.fetch_add(1, Ordering::SeqCst);
                        normal_requests.lock().unwrap().push(body);
                        "Done.".to_string()
                    };
                    let completion = json!({
                        "choices": [{"delta": {"content": content}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    });
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {}\n\ndata: [DONE]\n\n",
                        completion
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            summarize_count,
            normal_count,
            normal_requests,
            shutdown,
        }
    }

    fn summarize_count(&self) -> usize {
        self.summarize_count.load(Ordering::SeqCst)
    }

    fn normal_count(&self) -> usize {
        self.normal_count.load(Ordering::SeqCst)
    }

    fn normal_requests(&self) -> Vec<Value> {
        self.normal_requests.lock().unwrap().clone()
    }

    fn stop(self) {
        let _ = self.shutdown.send(());
    }
}

fn model() -> ModelSpec {
    ModelSpec {
        id: "mock-model".into(),
        display_name: None,
        context_length: Some(CONTEXT),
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
    history: Vec<ChatMessage>,
    sink: Arc<dyn EventSink>,
) -> Arc<HarnessSession> {
    std::fs::create_dir_all(workspace).unwrap();
    HarnessSession::new(SessionOptions {
        session_id: "s-compaction".into(),
        project_root: workspace.to_path_buf(),
        main_checkout: None,
        backend: BackendConfig {
            kind: BackendKind::Custom,
            base_url: Some(base_url.to_string()),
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
        history: Some(serde_json::to_string(&history).unwrap()),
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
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

async fn wait_for_held(session: &HarnessSession) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if session.held_compaction_summary().is_some() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return session.held_compaction_summary().is_some();
        }
        sleep(Duration::from_millis(15)).await;
    }
}

/// `pairs` user/assistant exchanges each estimating ~`tokens_per_message`.
fn seeded_pairs(pairs: usize, tokens_per_message: usize) -> Vec<ChatMessage> {
    let chars = tokens_per_message * 4 - 24;
    let mut messages = Vec::with_capacity(pairs * 2);
    for _ in 0..pairs {
        messages.push(ChatMessage::user("x".repeat(chars)));
        messages.push(ChatMessage::assistant("y".repeat(chars)));
    }
    messages
}

fn user_message_with_tokens(tokens: usize, label: &str) -> String {
    let _ = label;
    let chars = tokens * 4 - 24;
    "q".repeat(chars.max(1))
}

/// Drive one turn and return its events.
async fn run_turn(
    session: &Arc<HarnessSession>,
    rx: &mut mpsc::UnboundedReceiver<EventMessage>,
    text: String,
) -> Vec<EventMessage> {
    session.start_turn(text, None, None, None).unwrap();
    collect_until_finished(rx).await
}

fn compacted_events(events: &[EventMessage]) -> Vec<&EventMessage> {
    events
        .iter()
        .filter(|event| matches!(event, EventMessage::ContextCompacted { .. }))
        .collect()
}

#[tokio::test]
async fn prepare_ahead_pregenerates_at_sixty_percent_and_swaps_in_at_trigger() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    // 258 pairs × 100 tokens = 25,800 tokens; with the small turn below the
    // conversation sits between 60% of the trigger (15,728) and the trigger
    // (26,214), so the summary is pre-generated after turn 1 and held.
    let seed = seeded_pairs(258, 50);
    let seed_ids: Vec<String> = seed.iter().map(|message| message.id.clone()).collect();
    let session = make_session(
        &temp.path().join("workspace"),
        &temp.path().join("store"),
        &server.base_url,
        seed,
        Arc::new(ChannelSink(tx)),
    );

    let events = run_turn(&session, &mut rx, "hi".into()).await;
    assert!(matches!(
        events.last(),
        Some(EventMessage::TurnFinished { .. })
    ));
    assert_eq!(server.normal_count(), 1);

    // The background prepare fired: one summarize request, one held summary.
    assert!(
        wait_for_held(&session).await,
        "a summary should be pre-generated at 60% of the trigger"
    );
    let held = session.held_compaction_summary().unwrap();
    assert_eq!(held.summary, "SUMMARY#1");
    assert_eq!(server.summarize_count(), 1);
    assert!(held.prefix_count > 0);
    assert_eq!(held.dropped_count, held.prefix_count);
    // Prefix fingerprint: the held summary names the conversation's prefix.
    assert_eq!(held.active_start_id.as_deref(), Some(seed_ids[0].as_str()));
    assert_eq!(held.prefix_last_id, seed_ids[held.prefix_count - 1]);

    // Drive to the trigger with a message small enough that the prefix is
    // intact and growth stayed within the max-growth budget.
    let trigger = trigger_tokens(CONTEXT);
    let events = run_turn(
        &session,
        &mut rx,
        user_message_with_tokens(500, "cross the trigger"),
    )
    .await;
    assert!(matches!(
        events.last(),
        Some(EventMessage::TurnFinished { .. })
    ));

    // The held summary was swapped in — no re-summarization happened.
    assert_eq!(server.summarize_count(), 1, "held summary must be reused");
    assert_eq!(server.normal_count(), 2);
    let compacted = compacted_events(&events);
    assert_eq!(compacted.len(), 1);
    match compacted[0] {
        EventMessage::ContextCompacted {
            summary_preview,
            dropped_messages,
        } => {
            assert!(summary_preview.starts_with("SUMMARY#1"));
            assert_eq!(*dropped_messages as usize, held.dropped_count);
        }
        _ => panic!("expected ContextCompacted"),
    }
    assert!(
        session.held_compaction_summary().is_none(),
        "the held summary is consumed by the swap"
    );

    // The request the model saw started at the pre-generated boundary.
    let turn_two_request = server.normal_requests().last().unwrap().clone();
    let first_history = turn_two_request
        .pointer("/messages/1/content")
        .and_then(Value::as_str)
        .unwrap();
    assert!(first_history.starts_with("[Compacted: SUMMARY#1]"));

    // The persisted transcript keeps the dropped prefix in front of the
    // boundary; the active context starts at the boundary.
    let history: Vec<ChatMessage> = serde_json::from_str(&session.history_json().unwrap()).unwrap();
    let boundary = history
        .iter()
        .position(|message| message.content.starts_with("[Compacted: SUMMARY#1]"))
        .expect("boundary marker in history");
    assert_eq!(boundary, held.prefix_count);
    assert_eq!(
        history.len(),
        258 * 2 + 2 /* turn 1 */ + 1 /* boundary */ + 2 /* turn 2 */
    );
    let active = active_messages(&history);
    assert_eq!(active[0].content, format!("[Compacted: SUMMARY#1]"));
    assert!(
        estimate_tokens(active) < trigger,
        "the active context is back under the trigger"
    );
    server.stop();
}

#[tokio::test]
async fn grown_past_budget_summarizes_fresh_instead_of_using_the_held_summary() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let seed = seeded_pairs(258, 50);
    let session = make_session(
        &temp.path().join("workspace"),
        &temp.path().join("store"),
        &server.base_url,
        seed,
        Arc::new(ChannelSink(tx)),
    );

    let _ = run_turn(&session, &mut rx, "hi".into()).await;
    assert!(wait_for_held(&session).await);
    assert_eq!(server.summarize_count(), 1);
    let held = session.held_compaction_summary().unwrap();
    assert_eq!(held.summary, "SUMMARY#1");

    // One huge user message jumps straight past the trigger: growth exceeds
    // the max-growth budget, the held fingerprint no longer describes the
    // conversation, and compaction summarizes fresh.
    let events = run_turn(
        &session,
        &mut rx,
        user_message_with_tokens(2_000, "jump past the trigger"),
    )
    .await;
    assert!(matches!(
        events.last(),
        Some(EventMessage::TurnFinished { .. })
    ));
    assert_eq!(
        server.summarize_count(),
        2,
        "a fresh summary must be generated when the held one is stale"
    );
    let compacted = compacted_events(&events);
    assert_eq!(compacted.len(), 1);
    match compacted[0] {
        EventMessage::ContextCompacted {
            summary_preview, ..
        } => {
            assert!(summary_preview.starts_with("SUMMARY#2"));
        }
        _ => panic!("expected ContextCompacted"),
    }
    let history: Vec<ChatMessage> = serde_json::from_str(&session.history_json().unwrap()).unwrap();
    assert!(history
        .iter()
        .any(|message| message.content.starts_with("[Compacted: SUMMARY#2]")));
    assert!(session.held_compaction_summary().is_none());
    server.stop();
}

#[tokio::test]
async fn no_summary_is_pregenerated_below_sixty_percent_of_the_trigger() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    // 1,000 seed tokens + a small turn stays far under 60% of the trigger.
    let seed = seeded_pairs(10, 50);
    assert!(estimate_tokens(active_messages(&seed)) < prepare_tokens(CONTEXT));
    let session = make_session(
        &temp.path().join("workspace"),
        &temp.path().join("store"),
        &server.base_url,
        seed,
        Arc::new(ChannelSink(tx)),
    );

    let _ = run_turn(&session, &mut rx, "hi".into()).await;
    sleep(Duration::from_millis(250)).await;
    assert_eq!(server.summarize_count(), 0);
    assert!(session.held_compaction_summary().is_none());
    server.stop();
}

#[tokio::test]
async fn checkpoint_rewind_drops_the_held_summary() {
    let temp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let seed = seeded_pairs(258, 50);
    let session = make_session(
        &temp.path().join("workspace"),
        &temp.path().join("store"),
        &server.base_url,
        seed,
        Arc::new(ChannelSink(tx)),
    );

    let turn_id = session.start_turn("hi".into(), None, None, None).unwrap();
    let _ = collect_until_finished(&mut rx).await;
    assert!(wait_for_held(&session).await);

    // Rewinding to the turn's safe point rewrites the conversation; the
    // held summary belongs to the pre-rewind history and must be dropped.
    session.restore_checkpoint(Some(turn_id), true).unwrap();
    assert!(session.held_compaction_summary().is_none());
    assert_eq!(server.summarize_count(), 1, "no re-prepare on rewind");
    server.stop();
}

// Keep imports honest: UserAttachment is part of the SessionOptions surface
// used above via start_turn's attachments parameter.
#[allow(dead_code)]
fn _attachment_type_witness(_attachments: Option<Vec<UserAttachment>>) {}
