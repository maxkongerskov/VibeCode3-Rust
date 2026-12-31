//! Group 2 — compaction timing.
//!
//! Three layers, each timed separately so the doc can attribute cost:
//! 1. the summarize round-trip (`summarize_with_model`) on a ~10k-token
//!    prefix against a loopback mock (both zero-latency and provider-paced),
//! 2. the pure in-memory boundary application (`apply_compaction` + the
//!    extractive fail-open summary),
//! 3. the end-to-end trigger-crossing turn with prepare-ahead (held summary
//!    swapped in, no summarize request) vs synchronous-at-trigger (fresh
//!    summarize inside the turn).

use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use vibe_harness::compaction::{
    apply_compaction, estimate_tokens, extractive_summary, summarize_with_model,
};
use vibe_harness::conversation::ChatMessage;
use vibe_protocol::{BackendConfig, BackendKind};

use crate::mock::{MockProvider, ScriptPlan, TurnScript};
use crate::session::{
    make_session, run_timed_turn, seeded_pairs, user_message_with_tokens, ChannelSink, CONTEXT,
};
use crate::stats::Stat;
use crate::BenchCtx;

/// ~10k tokens: 200 seed messages × ~50 tokens each.
const PREFIX_PAIRS: usize = 100;

fn backend(base_url: &str) -> BackendConfig {
    BackendConfig {
        kind: BackendKind::Custom,
        base_url: Some(base_url.to_string()),
        api_key: None,
    }
}

fn push_timed(group: &mut Map<String, Value>, label: &str, samples: &[f64]) {
    group.insert(
        label.into(),
        serde_json::to_value(Stat::from_samples(samples)).expect("stat json"),
    );
}

/// A ~10k-token seed prefix, token-estimated the way the harness does it.
fn prefix_10k() -> Vec<ChatMessage> {
    let messages = seeded_pairs(PREFIX_PAIRS, 50);
    let tokens = estimate_tokens(&messages);
    assert!(
        (9_800..=10_400).contains(&tokens),
        "seed prefix must be ~10k tokens, got {tokens}"
    );
    messages
}

/// Streamed summary: 20 chunks × 40 chars — one to two short paragraphs.
fn summarize_script(first_byte_ms: u64, inter_chunk_ms: u64) -> TurnScript {
    TurnScript::text(20, 40).with_delays(first_byte_ms, inter_chunk_ms)
}

/// A provider-paced normal turn script (the turn the user experiences).
fn normal_script(first_byte_ms: u64, inter_chunk_ms: u64) -> TurnScript {
    TurnScript::reasoning(8, 32, 16).with_delays(first_byte_ms, inter_chunk_ms)
}

/// Drive one turn and wait until the background prepare (if due) settled.
async fn wait_for_held(session: &Arc<vibe_harness::engine::HarnessSession>) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if session.held_compaction_summary().is_some() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return session.held_compaction_summary().is_some();
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

pub async fn run(ctx: &BenchCtx) -> Value {
    let mut group = Map::new();
    let prefix = prefix_10k();
    let cut = prefix.len() / 2;

    // ── 1. summarize a 10k-token prefix (loopback mock) ────────────────
    // Zero-latency mock: the harness's own summarize round-trip cost.
    {
        let mut mock = MockProvider::start(
            ScriptPlan::Always(TurnScript::text(1, 8)),
            summarize_script(0, 0),
        )
        .await;
        let config = backend(&mock.base_url);
        let mut samples = Vec::new();
        for _ in 0..ctx.heavy_iterations {
            let start = Instant::now();
            let summary =
                summarize_with_model(&ctx.http, &config, "bench-mock-model", CONTEXT, &prefix)
                    .await;
            assert!(summary.is_some(), "mock summarize must produce a summary");
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        push_timed(&mut group, "summarize_10k_prefix_loopback_ms", &samples);
        assert_eq!(mock.summarize_count(), ctx.heavy_iterations);
        mock.stop();
    }

    // Provider-paced mock (120 ms first byte + 20×10 ms chunks): what the
    // same round-trip costs against a real local model.
    {
        let mut mock = MockProvider::start(
            ScriptPlan::Always(TurnScript::text(1, 8)),
            summarize_script(120, 10),
        )
        .await;
        let config = backend(&mock.base_url);
        let mut samples = Vec::new();
        for _ in 0..ctx.heavy_iterations {
            let start = Instant::now();
            let summary =
                summarize_with_model(&ctx.http, &config, "bench-mock-model", CONTEXT, &prefix)
                    .await;
            assert!(summary.is_some());
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        push_timed(&mut group, "summarize_10k_prefix_paced_ms", &samples);
        mock.stop();
    }

    // ── 2. in-memory boundary application ─────────────────────────────
    // The whole apply is a split + clone of the message vector; the
    // extractive fallback scans the prefix once with clipping. Both are
    // synchronous CPU work on the trigger turn's critical path.
    {
        let summary_text = "s".repeat(2_048);
        let mut apply_samples = Vec::new();
        let mut extractive_samples = Vec::new();
        for _ in 0..ctx.iterations {
            let start = Instant::now();
            let result = apply_compaction(&prefix, cut, &summary_text);
            apply_samples.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(result.dropped, cut);
            assert!(result.messages.len() == prefix.len() + 1);

            let start = Instant::now();
            let fallback = extractive_summary(&prefix);
            extractive_samples.push(start.elapsed().as_secs_f64() * 1000.0);
            assert!(!fallback.is_empty());
        }
        push_timed(&mut group, "apply_boundary_10k_ms", &apply_samples);
        push_timed(
            &mut group,
            "extractive_fallback_10k_ms",
            &extractive_samples,
        );
    }

    // ── 3. prepare-ahead vs synchronous-at-trigger ──────────────────────
    // Seed = 258 pairs × 50 tokens = 25,800 tokens (context 32,768 →
    // trigger 26,214, prepare 60% = 15,728). Turn 1 ("hi") crosses the
    // prepare threshold, so a summary is pre-generated in the background
    // and held. Turn 2 then crosses the actual trigger:
    //   • +500-token message  → held summary still valid → swapped in, no
    //     summarize request on the turn's critical path;
    //   • +2,000-token message → growth blows the max-growth budget → the
    //     held summary is stale → a fresh summarize runs inside the turn.
    // Same provider pacing for both (25 ms first byte, 2 ms/chunk on normal
    // turns; 120 ms + 20×10 ms on summarize requests).
    let seed = seeded_pairs(258, 50);
    let mut prepare_samples = Vec::new();
    let mut sync_samples = Vec::new();
    for _ in 0..ctx.heavy_iterations {
        for (label, extra_tokens, samples) in [
            ("prepare_ahead", 500usize, &mut prepare_samples),
            ("synchronous_at_trigger", 2_000, &mut sync_samples),
        ] {
            let root = tempfile::tempdir().expect("temp dir");
            let workspace = root.path().join("workspace");
            std::fs::create_dir_all(&workspace).expect("workspace dir");
            let mut mock = MockProvider::start(
                ScriptPlan::Always(normal_script(25, 2)),
                summarize_script(120, 10),
            )
            .await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            let session = make_session(
                &workspace,
                &root.path().join("store"),
                &mock.base_url,
                seed.clone(),
                Arc::new(ChannelSink(tx)),
                Some(ctx.http.clone()),
            );

            // Turn 1: crosses the prepare threshold, summary pre-generated.
            let first = run_timed_turn(&session, &mut rx, "warm the context".into()).await;
            assert!(first.completed, "{label}: turn 1 must complete");
            assert!(
                wait_for_held(&session).await,
                "{label}: a held summary must be pre-generated at 60%"
            );
            let summarize_before = mock.summarize_count();

            // Turn 2: crosses the trigger.
            let trigger_turn =
                run_timed_turn(&session, &mut rx, user_message_with_tokens(extra_tokens)).await;
            assert!(
                trigger_turn.completed,
                "{label}: trigger turn must complete"
            );
            assert!(
                trigger_turn.compacted,
                "{label}: the trigger turn must compact"
            );
            let summarize_delta = mock.summarize_count() - summarize_before;

            match label {
                "prepare_ahead" => {
                    assert_eq!(
                        summarize_delta, 0,
                        "prepare-ahead must swap the held summary in without re-summarizing"
                    );
                    assert!(session.held_compaction_summary().is_none());
                }
                "synchronous_at_trigger" => {
                    assert_eq!(
                        summarize_delta, 1,
                        "the stale-growth path must summarize fresh inside the turn"
                    );
                }
                _ => unreachable!(),
            }
            samples.push(trigger_turn.total_ms);
            mock.stop();
        }
    }
    push_timed(
        &mut group,
        "trigger_turn_prepare_ahead_ms",
        &prepare_samples,
    );
    push_timed(&mut group, "trigger_turn_synchronous_ms", &sync_samples);

    // The delta is the headline: what compaction would have added to the
    // user-visible turn had it not been pre-generated.
    if let (Some(prepared), Some(sync)) = (
        Stat::from_samples(&prepare_samples),
        Stat::from_samples(&sync_samples),
    ) {
        group.insert(
            "prepare_ahead_saves_ms".into(),
            json!({
                "median": (sync.median_ms - prepared.median_ms),
                "mean": (sync.mean_ms - prepared.mean_ms),
                "note": "median/mean synchronous-at-trigger minus prepare-ahead trigger-turn latency",
            }),
        );
    }

    group.insert(
        "script".into(),
        json!({
            "prefix_tokens": estimate_tokens(&prefix),
            "seed_tokens": estimate_tokens(&seed),
            "context_window": CONTEXT,
            "trigger_tokens": vibe_harness::compaction::trigger_tokens(CONTEXT),
            "prepare_tokens": vibe_harness::compaction::prepare_tokens(CONTEXT),
            "summarize_mock": {"first_byte_delay_ms": 120, "inter_chunk_delay_ms": 10, "chunks": 20},
            "normal_turn_mock": {"first_byte_delay_ms": 25, "inter_chunk_delay_ms": 2},
        }),
    );
    Value::Object(group)
}
