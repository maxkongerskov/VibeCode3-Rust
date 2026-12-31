//! Group 3 — memory footprint of the in-process harness.
//!
//! The bench binary hosts the harness exactly like the VibeCode3 app does
//! (in-process, one event sink per session), so its RSS is a faithful
//! stand-in for the harness's contribution to the host application.
//! Measured: baseline RSS; RSS after 1/10/50 turns; peak RSS during a
//! tool-heavy turn; and RSS + active-context size across a compaction
//! boundary. RSS rarely returns to the OS (allocator retention), so the
//! active-context token count is recorded alongside as the semantic
//! "memory after compaction" signal.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use vibe_harness::compaction::{active_messages, estimate_tokens};
use vibe_harness::conversation::ChatMessage;

use crate::mock::{MockProvider, MockToolCall, ScriptPlan, TurnScript};
use crate::rss::{rss_kib, PeakRssSampler};
use crate::session::{
    active_tokens_of, make_session, run_timed_turn, seeded_pairs, user_message_with_tokens,
    ChannelSink, CONTEXT,
};
use crate::BenchCtx;

fn kib(value: u64) -> Value {
    json!({"kib": value, "mib": (value as f64 / 1024.0 * 10.0).round() / 10.0})
}

pub async fn run(ctx: &BenchCtx) -> Value {
    let mut group = Map::new();
    let baseline = ctx.rss_baseline_kib;

    // ── baseline RSS after 1 / 10 / 50 short turns ─────────────────────
    {
        let root = tempfile::tempdir().expect("temp dir");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let mut mock = MockProvider::start(
            ScriptPlan::Always(TurnScript::reasoning(16, 32, 24)),
            TurnScript::text(1, 8),
        )
        .await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let session = make_session(
            &workspace,
            &root.path().join("store"),
            &mock.base_url,
            Vec::new(),
            Arc::new(ChannelSink(tx)),
            Some(ctx.http.clone()),
        );
        let mut rss_marks = Map::new();
        let milestones = [1usize, 10, 50];
        let mut milestone_index = 0;
        let mut turn = 0usize;
        while milestone_index < milestones.len() {
            turn += 1;
            let timing = run_timed_turn(&session, &mut rx, format!("memory turn {turn}")).await;
            assert!(timing.completed, "memory turn {turn} must complete");
            if turn == milestones[milestone_index] {
                // Let in-flight background work (journal flush, prompt
                // assembly) settle before reading the counter.
                tokio::time::sleep(Duration::from_millis(150)).await;
                let after = rss_kib();
                let history_bytes = session.history_json().expect("history").len();
                let tokens = active_tokens_of(&session);
                rss_marks.insert(
                    format!("after_{turn}_turns"),
                    json!({
                        "rss": kib(after),
                        "delta_over_baseline_kib": after.saturating_sub(baseline),
                        "history_json_bytes": history_bytes,
                        "active_tokens": tokens,
                    }),
                );
                milestone_index += 1;
            }
        }
        group.insert("turn_rss".into(), Value::Object(rss_marks));
        mock.stop();
    }

    // ── peak RSS during a tool-heavy turn ───────────────────────────────
    {
        let root = tempfile::tempdir().expect("temp dir");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        // Tool payloads: a 2 MiB read, two 128 KiB writes, a chatty shell.
        std::fs::write(workspace.join("big.txt"), "z".repeat(2 * 1024 * 1024)).expect("big.txt");
        let mut mock = MockProvider::start(
            ScriptPlan::ToolThenReply {
                tool: TurnScript::tool_calls(vec![
                    MockToolCall {
                        id: "mem-read-big".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "big.txt"}).to_string(),
                    },
                    MockToolCall {
                        id: "mem-read-small".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "bench.txt"}).to_string(),
                    },
                    MockToolCall {
                        id: "mem-write-a".into(),
                        name: "write_file".into(),
                        arguments: json!({
                            "path": "generated-a.txt",
                            "content": "a".repeat(128 * 1024)
                        })
                        .to_string(),
                    },
                    MockToolCall {
                        id: "mem-write-b".into(),
                        name: "write_file".into(),
                        arguments: json!({
                            "path": "generated-b.txt",
                            "content": "b".repeat(128 * 1024)
                        })
                        .to_string(),
                    },
                    MockToolCall {
                        id: "mem-shell".into(),
                        name: "run_shell".into(),
                        arguments: json!({"command": "seq 1 20000"}).to_string(),
                    },
                    MockToolCall {
                        id: "mem-glob".into(),
                        name: "list_directory".into(),
                        arguments: json!({}).to_string(),
                    },
                ]),
                reply: TurnScript::text(24, 48),
            },
            TurnScript::text(1, 8),
        )
        .await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let session = make_session(
            &workspace,
            &root.path().join("store"),
            &mock.base_url,
            Vec::new(),
            Arc::new(ChannelSink(tx)),
            Some(ctx.http.clone()),
        );
        std::fs::write(workspace.join("bench.txt"), "bench payload\n").expect("bench.txt");

        let pre = rss_kib();
        let sampler = PeakRssSampler::start(Duration::from_millis(20));
        let timing = run_timed_turn(&session, &mut rx, "heavy tool turn".into()).await;
        let peak = sampler.stop();
        assert!(timing.completed, "the tool-heavy turn must complete");
        assert_eq!(
            timing.tool_round_trips_ms.len(),
            6,
            "all six tools must run"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        let post = rss_kib();
        group.insert(
            "tool_heavy_turn".into(),
            json!({
                "rss_before_kib": kib(pre),
                "rss_peak_kib": kib(peak),
                "rss_after_kib": kib(post),
                "peak_over_before_kib": peak.saturating_sub(pre),
                "active_tokens_after": active_tokens_of(&session),
                "tools": 6,
            }),
        );
        mock.stop();
    }

    // ── memory across a compaction boundary ─────────────────────────────
    {
        let root = tempfile::tempdir().expect("temp dir");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let mut mock = MockProvider::start(
            ScriptPlan::Always(TurnScript::reasoning(8, 32, 16)),
            TurnScript::text(20, 40),
        )
        .await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let seed = seeded_pairs(258, 50);
        let seed_tokens = estimate_tokens(&seed);
        let session = make_session(
            &workspace,
            &root.path().join("store"),
            &mock.base_url,
            seed,
            Arc::new(ChannelSink(tx)),
            Some(ctx.http.clone()),
        );
        // Wait for the background prepare, then cross the trigger.
        let first = run_timed_turn(&session, &mut rx, "approach the trigger".into()).await;
        assert!(first.completed);
        let held = loop {
            if session.held_compaction_summary().is_some() {
                break true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(
            held,
            "the prepare-ahead summary must exist before the trigger"
        );
        let before = rss_kib();
        let history_before: Vec<ChatMessage> =
            serde_json::from_str(&session.history_json().expect("history")).expect("history");
        let active_before = estimate_tokens(active_messages(&history_before));
        let compaction = run_timed_turn(&session, &mut rx, user_message_with_tokens(500)).await;
        assert!(compaction.compacted, "the trigger turn must compact");
        tokio::time::sleep(Duration::from_millis(150)).await;
        let after = rss_kib();
        let history_after: Vec<ChatMessage> =
            serde_json::from_str(&session.history_json().expect("history")).expect("history");
        let active_after = estimate_tokens(active_messages(&history_after));
        group.insert(
            "across_compaction".into(),
            json!({
                "seed_tokens": seed_tokens,
                "active_tokens_before": active_before,
                "active_tokens_after": active_after,
                "active_token_reduction": active_before - active_after,
                "rss_before_kib": kib(before),
                "rss_after_kib": kib(after),
                "rss_delta_kib": after as i64 - before as i64,
                "note": "RSS includes allocator retention; the active-context token drop is the semantic compaction win",
            }),
        );
        mock.stop();
    }

    group.insert("rss_baseline_kib".into(), kib(baseline));
    group.insert(
        "method".into(),
        json!({
            "rss_source": "ps -o rss= (kernel-reported, KiB)",
            "peak_sampling_interval_ms": 20,
            "settle_delay_ms": 150,
            "context_window": CONTEXT,
        }),
    );
    Value::Object(group)
}
