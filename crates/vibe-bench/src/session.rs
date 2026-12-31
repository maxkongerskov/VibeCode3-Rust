//! Shared bench scaffolding: session construction (mirroring the harness
//! integration tests) and a timing turn driver that records per-event
//! arrival instants from the session event sink.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::time::timeout;
use vibe_harness::compaction::estimate_tokens;
use vibe_harness::conversation::ChatMessage;
use vibe_harness::engine::{EventSink, HarnessSession, SessionOptions};
use vibe_protocol::{BackendConfig, BackendKind, EventMessage, ExecutionMode, ModelSpec};

/// Context window used across the suite (the same one the compaction
/// integration tests use, so trigger/prepare budgets are known:
/// trigger 26,214 · prepare 15,728 · retention 10,922 tokens).
pub const CONTEXT: i64 = 32_768;

pub const TURN_DEADLINE: Duration = Duration::from_secs(60);

pub struct ChannelSink(pub mpsc::UnboundedSender<EventMessage>);

impl EventSink for ChannelSink {
    fn emit(&self, event: EventMessage) {
        let _ = self.0.send(event);
    }
}

pub fn model() -> ModelSpec {
    ModelSpec {
        id: "bench-mock-model".into(),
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

#[allow(clippy::too_many_arguments)]
pub fn make_session(
    workspace: &Path,
    store: &Path,
    base_url: &str,
    history: Vec<ChatMessage>,
    sink: Arc<dyn EventSink>,
    client: Option<reqwest::Client>,
) -> Arc<HarnessSession> {
    std::fs::create_dir_all(workspace).expect("create bench workspace");
    HarnessSession::new(SessionOptions {
        session_id: "bench-session".into(),
        project_root: workspace.to_path_buf(),
        main_checkout: None,
        backend: BackendConfig {
            kind: BackendKind::Custom,
            base_url: Some(base_url.to_string()),
            api_key: None,
        },
        model: model(),
        // Full: no approval rows, no patch sheets — the bench times the tool
        // execution path, not the interaction desk (the safety integration
        // tests already cover the approval flows).
        permission: ExecutionMode::Full,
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
        history: Some(serde_json::to_string(&history).expect("serialize seed history")),
        store_dir: store.to_path_buf(),
        sandbox: false,
        sink,
        client,
    })
    .expect("bench session")
}

/// What the turn driver measured, in milliseconds from `start_turn`.
#[derive(Debug, Default, Clone)]
pub struct TurnTiming {
    /// First `text.delta` or `thinking.delta` reached the sink.
    pub first_delta_ms: Option<f64>,
    /// First `tool.started` reached the sink.
    pub first_tool_started_ms: Option<f64>,
    /// `tool.started` → `tool.finished` per tool id.
    pub tool_round_trips_ms: Vec<(String, f64)>,
    /// `start_turn` → `turn.finished`.
    pub total_ms: f64,
    pub compacted: bool,
    pub completed: bool,
}

/// Drive one turn to `turn.finished`, timestamping every event on arrival.
pub async fn run_timed_turn(
    session: &Arc<HarnessSession>,
    rx: &mut mpsc::UnboundedReceiver<EventMessage>,
    text: String,
) -> TurnTiming {
    let start = Instant::now();
    let elapsed = |at: Instant| at.duration_since(start).as_secs_f64() * 1000.0;
    session
        .start_turn(text, None, None, None)
        .expect("start bench turn");
    let mut timing = TurnTiming::default();
    let mut tool_started: std::collections::HashMap<String, Instant> =
        std::collections::HashMap::new();
    loop {
        let event = timeout(TURN_DEADLINE, rx.recv())
            .await
            .expect("bench turn timed out")
            .expect("bench event channel closed");
        let now = Instant::now();
        match &event {
            EventMessage::TextDelta { .. } | EventMessage::ThinkingDelta { .. } => {
                if timing.first_delta_ms.is_none() {
                    timing.first_delta_ms = Some(elapsed(now));
                }
            }
            EventMessage::ToolStarted { id, .. } => {
                if timing.first_tool_started_ms.is_none() {
                    timing.first_tool_started_ms = Some(elapsed(now));
                }
                tool_started.insert(id.clone(), now);
            }
            EventMessage::ToolFinished { id, .. } => {
                if let Some(started) = tool_started.remove(id) {
                    timing.tool_round_trips_ms.push((
                        id.clone(),
                        now.duration_since(started).as_secs_f64() * 1000.0,
                    ));
                }
            }
            EventMessage::ContextCompacted { .. } => timing.compacted = true,
            EventMessage::TurnFinished { outcome, .. } => {
                timing.completed = matches!(outcome, Some(vibe_protocol::TurnOutcome::Completed));
                timing.total_ms = elapsed(now);
                return timing;
            }
            EventMessage::TurnError { description } => {
                panic!("bench turn errored: {description}");
            }
            _ => {}
        }
    }
}

/// User/assistant exchange pairs estimating ~`tokens_per_message` each —
/// the same seeding shape as the compaction integration tests.
pub fn seeded_pairs(pairs: usize, tokens_per_message: usize) -> Vec<ChatMessage> {
    let chars = tokens_per_message * 4 - 24;
    let mut messages = Vec::with_capacity(pairs * 2);
    for _ in 0..pairs {
        messages.push(ChatMessage::user("x".repeat(chars)));
        messages.push(ChatMessage::assistant("y".repeat(chars)));
    }
    messages
}

/// A user message estimating ~`tokens` tokens.
pub fn user_message_with_tokens(tokens: usize) -> String {
    "q".repeat(tokens.max(1) * 4 - 24)
}

/// Token estimate of the session's *active* context (from the last
/// compaction boundary onward — what the next request would actually send).
pub fn active_tokens_of(session: &Arc<HarnessSession>) -> usize {
    let history = session.history_json().expect("history json");
    let messages: Vec<ChatMessage> =
        serde_json::from_str(&history).expect("history is a message array");
    estimate_tokens(vibe_harness::compaction::active_messages(&messages))
}
