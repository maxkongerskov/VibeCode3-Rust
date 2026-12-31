//! Group 1 — provider latency over a loopback mock.
//!
//! Everything the harness adds between "user hit send" and "pixels could
//! move" is measured against a zero-latency loopback provider, so the
//! numbers are pure harness + HTTP + SSE overhead (the Electron+sidecar
//! baseline additionally paid renderer→main IPC, an NDJSON pipe, a Swift
//! hop and a second HTTP client). A second pass adds simulated provider
//! pacing to keep the comparison honest.

use std::sync::Arc;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use crate::mock::{MockProvider, MockToolCall, ScriptPlan, TurnScript};
use crate::session::{make_session, run_timed_turn, ChannelSink, TurnTiming, CONTEXT};
use crate::stats::Stat;
use crate::BenchCtx;

/// A short assistant answer: 16 reasoning chunks + 24 text chunks.
fn reasoning_script() -> TurnScript {
    TurnScript::reasoning(16, 32, 24)
}

/// One turn that runs two tools (a pure-IO read and a shell spawn) and
/// then answers with text.
fn tool_plan() -> ScriptPlan {
    ScriptPlan::ToolThenReply {
        tool: TurnScript::tool_calls(vec![
            MockToolCall {
                id: "bench-read".into(),
                name: "read_file".into(),
                arguments: json!({"path": "bench.txt"}).to_string(),
            },
            MockToolCall {
                id: "bench-shell".into(),
                name: "run_shell".into(),
                arguments: json!({"command": "echo bench-tool-ok"}).to_string(),
            },
        ]),
        reply: TurnScript::text(24, 48),
    }
}

fn push_timed(group: &mut Map<String, Value>, label: &str, samples: &[f64]) {
    group.insert(
        label.into(),
        serde_json::to_value(Stat::from_samples(samples)).expect("stat json"),
    );
}

fn bench_workspace(root: &std::path::Path) -> std::path::PathBuf {
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    std::fs::write(workspace.join("bench.txt"), "bench payload\n").expect("bench.txt");
    workspace
}

/// One fresh session + mock + TCP connection per iteration: the cold path a
/// brand-new chat pays. Session boot is not part of the timing — it is
/// measured separately in the startup group; the turn is timed from
/// `start_turn`.
async fn cold_turns(ctx: &BenchCtx, plan: ScriptPlan) -> Vec<TurnTiming> {
    let mut runs = Vec::new();
    for _ in 0..ctx.total_iterations() {
        let root = tempfile::tempdir().expect("temp dir");
        let workspace = bench_workspace(root.path());
        let mut mock = MockProvider::start(plan.clone(), TurnScript::text(1, 8)).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let session = make_session(
            &workspace,
            &root.path().join("store"),
            &mock.base_url,
            Vec::new(),
            Arc::new(ChannelSink(tx)),
            Some(ctx.http.clone()),
        );
        runs.push(run_timed_turn(&session, &mut rx, "cold turn".into()).await);
        mock.stop();
    }
    runs
}

/// One session reused across every turn: the warm path a live chat pays
/// (connection reuse in the shared reqwest client, session state present).
async fn warm_turns(ctx: &BenchCtx, plan: ScriptPlan) -> Vec<TurnTiming> {
    paced_turns(ctx, plan, ctx.total_iterations()).await
}

/// A session over `turns` turns (pacing is whatever the plan's scripts say).
async fn paced_turns(ctx: &BenchCtx, plan: ScriptPlan, turns: usize) -> Vec<TurnTiming> {
    let root = tempfile::tempdir().expect("temp dir");
    let workspace = bench_workspace(root.path());
    let mut mock = MockProvider::start(plan, TurnScript::text(1, 8)).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = make_session(
        &workspace,
        &root.path().join("store"),
        &mock.base_url,
        Vec::new(),
        Arc::new(ChannelSink(tx)),
        Some(ctx.http.clone()),
    );
    let mut timings = Vec::new();
    for turn in 0..turns {
        timings.push(run_timed_turn(&session, &mut rx, format!("turn {turn}")).await);
    }
    mock.stop();
    timings
}

pub async fn run(ctx: &BenchCtx) -> Value {
    let mut group = Map::new();

    // ── reasoning-only turns ─────────────────────────────────────────────
    let warm = warm_turns(ctx, ScriptPlan::Always(reasoning_script())).await;
    push_timed(
        &mut group,
        "reasoning_only_full_turn_ms",
        &warm[ctx.warmup..]
            .iter()
            .map(|t| t.total_ms)
            .collect::<Vec<_>>(),
    );
    push_timed(
        &mut group,
        "reasoning_only_first_token_ms",
        &warm[ctx.warmup..]
            .iter()
            .filter_map(|t| t.first_delta_ms)
            .collect::<Vec<_>>(),
    );

    let cold = cold_turns(ctx, ScriptPlan::Always(reasoning_script())).await;
    push_timed(
        &mut group,
        "reasoning_only_first_token_cold_ms",
        &cold[ctx.warmup..]
            .iter()
            .filter_map(|t| t.first_delta_ms)
            .collect::<Vec<_>>(),
    );

    // ── tool-call turns ─────────────────────────────────────────────────
    let tool_warm = warm_turns(ctx, tool_plan()).await;
    push_timed(
        &mut group,
        "tool_call_full_turn_ms",
        &tool_warm[ctx.warmup..]
            .iter()
            .map(|t| t.total_ms)
            .collect::<Vec<_>>(),
    );
    push_timed(
        &mut group,
        "tool_call_first_tool_started_ms",
        &tool_warm[ctx.warmup..]
            .iter()
            .filter_map(|t| t.first_tool_started_ms)
            .collect::<Vec<_>>(),
    );
    push_timed(
        &mut group,
        "tool_round_trip_read_file_ms",
        &tool_warm[ctx.warmup..]
            .iter()
            .flat_map(|t| {
                t.tool_round_trips_ms
                    .iter()
                    .filter(|(id, _)| id.starts_with("bench-read"))
                    .map(|(_, ms)| *ms)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>(),
    );
    push_timed(
        &mut group,
        "tool_round_trip_run_shell_ms",
        &tool_warm[ctx.warmup..]
            .iter()
            .flat_map(|t| {
                t.tool_round_trips_ms
                    .iter()
                    .filter(|(id, _)| id.starts_with("bench-shell"))
                    .map(|(_, ms)| *ms)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>(),
    );

    // The tool loop must actually have run both tools on every warm turn.
    assert!(
        tool_warm[ctx.warmup..]
            .iter()
            .all(|t| t.tool_round_trips_ms.len() == 2 && t.completed),
        "tool-call bench turns must execute both tools and complete"
    );

    // ── reasoning vs tool-call, same simulated provider pacing ──────────
    // 40 ms to first byte + 2 ms between chunks: a fast local model.
    let paced_runs = ctx.iterations.max(1);
    let paced_reasoning = paced_turns(
        ctx,
        ScriptPlan::Always(reasoning_script().with_delays(40, 2)),
        paced_runs,
    )
    .await;
    let paced_tool = paced_turns(ctx, tool_plan().with_delays(40, 2), paced_runs).await;
    push_timed(
        &mut group,
        "paced_reasoning_full_turn_ms",
        &paced_reasoning
            .iter()
            .map(|t| t.total_ms)
            .collect::<Vec<_>>(),
    );
    push_timed(
        &mut group,
        "paced_tool_call_full_turn_ms",
        &paced_tool.iter().map(|t| t.total_ms).collect::<Vec<_>>(),
    );

    group.insert(
        "script".into(),
        json!({
            "reasoning_only": {"reasoning_chunks": 16, "text_chunks": 24, "delays_ms": [0, 0]},
            "paced": {"first_byte_delay_ms": 40, "inter_chunk_delay_ms": 2},
            "context_window": CONTEXT,
            "note": "timings are taken at the harness event sink — what the Tauri shell relays to the UI",
        }),
    );
    Value::Object(group)
}
