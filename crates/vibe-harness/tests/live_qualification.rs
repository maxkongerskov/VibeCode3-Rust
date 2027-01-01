//! Live-model qualification for the Rust harness against a real local backend.
//!
//! Opt-in (never runs in CI): set `VIBE3_LIVE_OLLAMA` (OpenAI-compatible base
//! URL, e.g. `http://127.0.0.1:11434/v1`) and `VIBE3_LIVE_MODEL` (a model id
//! the server serves). Each test drives `HarnessSession` end-to-end — the same
//! session the Tauri shell pools per chat — against the real server:
//!
//! - a text-only turn completes and streams a real response;
//! - a tool-call turn makes the model call `write_file`, the tool executes,
//!   and the file lands on disk;
//! - `cancel` stops a running turn cleanly (`TurnFinished { cancelled }`);
//! - proactive compaction fires when the model spec reports a small context
//!   window (the same path a real small-window model takes) and emits
//!   `ContextCompacted` with a model-written summary.
//!
//! Run:
//!   VIBE3_LIVE_OLLAMA=http://127.0.0.1:11434/v1 VIBE3_LIVE_MODEL=<id> \
//!     cargo test -p vibe-harness --test live_qualification -- --nocapture

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::time::timeout;
use vibe_harness::engine::{EventSink, HarnessSession, SessionOptions};
use vibe_protocol::{
    BackendConfig, BackendKind, EventMessage, ExecutionMode, ModelSpec, ThinkingEffort,
};

struct ChannelSink(mpsc::UnboundedSender<EventMessage>);
impl EventSink for ChannelSink {
    fn emit(&self, event: EventMessage) {
        let _ = self.0.send(event);
    }
}

fn live() -> Option<(String, String)> {
    let base = std::env::var("VIBE3_LIVE_OLLAMA").ok()?;
    let model = std::env::var("VIBE3_LIVE_MODEL").ok()?;
    Some((base, model))
}

fn model_spec(id: &str, context_length: Option<i64>) -> ModelSpec {
    ModelSpec {
        id: id.into(),
        display_name: None,
        context_length,
        parameter_count_b: None,
        supports_tools: Some(true),
        supports_thinking: None,
        supports_vision: None,
        family: None,
        quantization: None,
        compatibility: None,
    }
}

fn make_session(
    workspace: &std::path::Path,
    base_url: &str,
    model: &str,
    context_length: Option<i64>,
    sink: Arc<dyn EventSink>,
) -> Arc<HarnessSession> {
    make_session_with_effort(workspace, base_url, model, context_length, sink, None)
}

fn make_session_with_effort(
    workspace: &std::path::Path,
    base_url: &str,
    model: &str,
    context_length: Option<i64>,
    sink: Arc<dyn EventSink>,
    effort: Option<ThinkingEffort>,
) -> Arc<HarnessSession> {
    let store = workspace.join("store");
    std::fs::create_dir_all(&store).unwrap();
    HarnessSession::new(SessionOptions {
        session_id: "s-live-qual".into(),
        project_root: workspace.to_path_buf(),
        main_checkout: None,
        backend: BackendConfig {
            kind: BackendKind::Ollama,
            base_url: Some(base_url.into()),
            api_key: None,
        },
        model: model_spec(model, context_length),
        permission: ExecutionMode::Auto,
        effort,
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
        // Seatbelt is a packaged-app concern; the harness path under test is
        // identical and the permission mode is Auto.
        sandbox: false,
        sink,
        client: None,
    })
    .unwrap()
}

async fn collect_turn(rx: &mut mpsc::UnboundedReceiver<EventMessage>, budget: Duration) -> Vec<EventMessage> {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = timeout(remaining, rx.recv())
            .await
            .expect("live turn timed out")
            .expect("event channel closed");
        let done = matches!(event, EventMessage::TurnFinished { .. });
        events.push(event);
        if done {
            break;
        }
    }
    events
}

fn text_of(events: &[EventMessage]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            EventMessage::TextDelta { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn transcript_receipt(events: &[EventMessage]) -> String {
    let mut receipt = String::new();
    for event in events {
        match event {
            EventMessage::TurnStarted { .. } => receipt.push_str("turn.started "),
            EventMessage::StepStarted { .. } => receipt.push_str("step.started "),
            EventMessage::ToolStarted { name, .. } => {
                receipt.push_str(&format!("tool.started:{name} "));
            }
            EventMessage::ToolResult { invocation, result, .. } => {
                receipt.push_str(&format!(
                    "tool.result:{}:{}:{} ",
                    invocation.name, result.is_error, result.content.chars().take(60).collect::<String>()
                ));
            }
            EventMessage::ContextCompacted { dropped_messages, .. } => {
                receipt.push_str(&format!("context.compacted:{dropped_messages} "));
            }
            EventMessage::TurnFinished { outcome, .. } => {
                receipt.push_str(&format!("turn.finished:{outcome:?} "));
            }
            _ => {}
        }
    }
    receipt
}

#[tokio::test]
async fn live_text_turn_completes() {
    let Some((base, model)) = live() else {
        eprintln!("skipping: VIBE3_LIVE_OLLAMA / VIBE3_LIVE_MODEL not set");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(&workspace, &base, &model, Some(32_768), Arc::new(ChannelSink(tx)));
    let started = Instant::now();
    session
        .start_turn("Reply with exactly the words: live harness text turn works".into(), None, None, None)
        .unwrap();
    let events = collect_turn(&mut rx, Duration::from_secs(600)).await;
    let elapsed = started.elapsed();
    let text = text_of(&events);
    println!(
        "[live] text turn finished in {:.1}s, {} events, transcript: {}",
        elapsed.as_secs_f64(),
        events.len(),
        transcript_receipt(&events)
    );
    println!("[live] model replied: {text}");
    assert!(
        events.iter().any(|event| matches!(event, EventMessage::TurnFinished { outcome: Some(vibe_protocol::TurnOutcome::Completed), .. })),
        "turn must finish completed: {}", transcript_receipt(&events)
    );
    assert!(
        text.to_lowercase().contains("live harness text turn works"),
        "model must echo the requested words, got: {text}"
    );
}

#[tokio::test]
async fn live_tool_call_creates_file() {
    let Some((base, model)) = live() else {
        eprintln!("skipping: VIBE3_LIVE_OLLAMA / VIBE3_LIVE_MODEL not set");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(&workspace, &base, &model, Some(32_768), Arc::new(ChannelSink(tx)));
    let started = Instant::now();
    session
        .start_turn(
            "Create a file called test.txt in the current directory with exactly the word hello in it. Use the write_file tool.".into(),
            None,
            None,
            None,
        )
        .unwrap();
    let events = collect_turn(&mut rx, Duration::from_secs(600)).await;
    let elapsed = started.elapsed();
    println!(
        "[live] tool turn finished in {:.1}s, {} events, transcript: {}",
        elapsed.as_secs_f64(),
        events.len(),
        transcript_receipt(&events)
    );
    let file = workspace.join("test.txt");
    let content = std::fs::read_to_string(&file).unwrap_or_default();
    println!("[live] test.txt content: {content:?}");
    assert!(
        content.trim().to_lowercase().contains("hello"),
        "the model must have created test.txt containing hello, got {content:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EventMessage::ToolStarted { name, .. } if name == "write_file")),
        "the model must have called write_file: {}", transcript_receipt(&events)
    );
}

#[tokio::test]
async fn live_cancel_stops_turn_cleanly() {
    let Some((base, model)) = live() else {
        eprintln!("skipping: VIBE3_LIVE_OLLAMA / VIBE3_LIVE_MODEL not set");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    // Thinking Off: the model streams prose immediately, so the cancel cuts a
    // live text stream instead of a multi-minute reasoning phase.
    let session = make_session_with_effort(
        &workspace,
        &base,
        &model,
        Some(32_768),
        Arc::new(ChannelSink(tx)),
        Some(ThinkingEffort::Off),
    );
    let started = Instant::now();
    session
        .start_turn(
            "Write a very detailed 3000-word essay about the history of computing. Do not stop early.".into(),
            None,
            None,
            None,
        )
        .unwrap();
    // Wait until the model is actually generating (thinking or text deltas),
    // not merely until the step started, so the cancel cuts a live stream.
    // Reaching the `break` proves a generation delta arrived — the timeout's
    // expect fires if none ever does.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = timeout(remaining, rx.recv()).await.expect("no generation before cancel").expect("channel closed");
        if matches!(event, EventMessage::TextDelta { .. } | EventMessage::ThinkingDelta { .. }) {
            break;
        }
    }
    assert!(session.cancel(), "cancel must be accepted while a turn runs");
    let mut events = Vec::new();
    let finish_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let remaining = finish_deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = timeout(remaining, rx.recv()).await.expect("turn did not finish after cancel").expect("channel closed");
        let done = matches!(event, EventMessage::TurnFinished { .. });
        events.push(event);
        if done {
            break;
        }
    }
    println!(
        "[live] cancel finished in {:.1}s after activity, transcript: {}",
        started.elapsed().as_secs_f64(),
        transcript_receipt(&events)
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EventMessage::TurnFinished { outcome: Some(vibe_protocol::TurnOutcome::Cancelled), .. })),
        "turn must finish cancelled: {}", transcript_receipt(&events)
    );
}

#[tokio::test]
async fn live_proactive_compaction_fires_on_small_window() {
    let Some((base, model)) = live() else {
        eprintln!("skipping: VIBE3_LIVE_OLLAMA / VIBE3_LIVE_MODEL not set");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    // Same code path a genuinely small-window model takes: the harness
    // compacts proactively once the active context passes 70% of the window.
    let session = make_session(&workspace, &base, &model, Some(2_048), Arc::new(ChannelSink(tx)));
    let started = Instant::now();
    let prompts = [
        "Write a 600-word story about a lighthouse keeper. Plain text only.",
        "Now write a 600-word essay about tides. Plain text only.",
    ];
    let mut saw_compaction = false;
    for prompt in prompts {
        session.start_turn(prompt.into(), None, None, None).unwrap();
        let events = collect_turn(&mut rx, Duration::from_secs(600)).await;
        println!(
            "[live] compaction-run turn finished, transcript: {}",
            transcript_receipt(&events)
        );
        if events
            .iter()
            .any(|event| matches!(event, EventMessage::ContextCompacted { .. }))
        {
            saw_compaction = true;
        }
    }
    println!(
        "[live] compaction run finished in {:.1}s, saw compaction: {saw_compaction}",
        started.elapsed().as_secs_f64()
    );
    assert!(
        saw_compaction,
        "proactive compaction must fire once the conversation passes the small window's trigger"
    );
}
