//! vibe-bench — the VibeCode3-Rust performance benchmark suite.
//!
//! Runs entirely against loopback-mocked providers: no real model, no
//! network beyond 127.0.0.1. Five groups:
//!
//!   provider   — first-token / full-turn / tool round-trip latency
//!   compaction — summarize 10k-token prefix, boundary apply, prepare-ahead
//!   memory     — RSS after 1/10/50 turns, tool-heavy peak, post-compaction
//!   startup    — in-process boot + packaged-app startup (needs the build)
//!   bundle     — .app / DMG / binary sizes vs VibeCode2 reference numbers
//!
//! Output: JSON to `<out-dir>/performance.json` plus a console summary.
//! The human-readable report lives in `docs/benchmarks/performance.md`.

mod bench_bundle;
mod bench_compaction;
mod bench_memory;
mod bench_provider;
mod bench_startup;
mod mock;
mod rss;
mod session;
mod stats;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{json, Value};

pub struct BenchCtx {
    pub repo_root: PathBuf,
    pub http: reqwest::Client,
    pub iterations: usize,
    pub warmup: usize,
    pub heavy_iterations: usize,
    pub rss_baseline_kib: u64,
    pub app_binary: Option<PathBuf>,
    pub app_bundle: Option<PathBuf>,
    pub dmg: Option<PathBuf>,
}

impl BenchCtx {
    pub fn total_iterations(&self) -> usize {
        self.warmup + self.iterations
    }
}

const GROUPS: [&str; 5] = ["provider", "compaction", "memory", "startup", "bundle"];

struct Args {
    out_dir: PathBuf,
    only: Option<Vec<String>>,
    iterations: usize,
    warmup: usize,
    heavy_iterations: usize,
    app_binary: Option<PathBuf>,
    app_bundle: Option<PathBuf>,
    dmg: Option<PathBuf>,
}

fn repo_root() -> PathBuf {
    // crates/vibe-bench/src → repo root.
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn usage() -> ! {
    eprintln!(
        "vibe-bench — VibeCode3-Rust performance suite (loopback-mocked, no real model)\n\
         \n\
         usage: vibe-bench [options]\n\
         \n\
         options:\n\
           --out-dir <dir>        output directory for performance.json (default: docs/benchmarks)\n\
           --only <groups>        comma-separated subset of {GROUPS:?}\n\
           --iterations <n>       samples per latency measurement (default 30)\n\
           --warmup <n>           discarded warmup samples (default 5)\n\
           --heavy-iterations <n> samples for session-level scenarios (default 5)\n\
           --app-binary <path>    packaged app binary for the startup group\n\
           --app-bundle <path>    .app path for the bundle group\n\
           --dmg <path>           DMG path for the bundle group"
    );
    std::process::exit(2);
}

fn parse_args() -> Args {
    let mut args = Args {
        out_dir: repo_root().join("docs/benchmarks"),
        only: None,
        iterations: 30,
        warmup: 5,
        heavy_iterations: 5,
        app_binary: None,
        app_bundle: None,
        dmg: None,
    };
    let mut raw = std::env::args().skip(1);
    while let Some(flag) = raw.next() {
        let mut next = |flag: &str| -> String {
            match raw.next() {
                Some(value) => value,
                None => {
                    eprintln!("missing value for {flag}");
                    usage();
                }
            }
        };
        match flag.as_str() {
            "--out-dir" => args.out_dir = PathBuf::from(next(&flag)),
            "--only" => {
                args.only = Some(
                    next(&flag)
                        .split(',')
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_string)
                        .collect(),
                );
            }
            "--iterations" => args.iterations = next(&flag).parse().unwrap_or_else(|_| usage()),
            "--warmup" => args.warmup = next(&flag).parse().unwrap_or_else(|_| usage()),
            "--heavy-iterations" => {
                args.heavy_iterations = next(&flag).parse().unwrap_or_else(|_| usage())
            }
            "--app-binary" => args.app_binary = Some(PathBuf::from(next(&flag))),
            "--app-bundle" => args.app_bundle = Some(PathBuf::from(next(&flag))),
            "--dmg" => args.dmg = Some(PathBuf::from(next(&flag))),
            _ => usage(),
        }
    }
    if let Some(only) = &args.only {
        for group in only {
            if !GROUPS.contains(&group.as_str()) {
                eprintln!("unknown group {group:?}; valid groups: {GROUPS:?}");
                usage();
            }
        }
    }
    args
}

fn environment() -> Value {
    let run = |program: &str, args: &[&str]| {
        std::process::Command::new(program)
            .args(args)
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_default()
    };
    json!({
        "os": run("uname", &["-sr"]),
        "arch": run("uname", &["-m"]),
        "macos_version": run("sw_vers", &["-productVersion"]),
        "cpu": run("sysctl", &["-n", "machdep.cpu.brand_string"]),
        "hostname": run("hostname", &["-s"]),
        "rustc": run("rustc", &["--version"]),
    })
}

#[tokio::main]
async fn main() {
    let args = parse_args();
    let wanted = |group: &str| {
        args.only
            .as_ref()
            .map_or(true, |only| only.iter().any(|g| g == group))
    };

    let ctx = BenchCtx {
        repo_root: repo_root(),
        http: vibe_harness::backend::http_client(),
        iterations: args.iterations,
        warmup: args.warmup,
        heavy_iterations: args.heavy_iterations,
        rss_baseline_kib: rss::rss_kib(),
        app_binary: args.app_binary.clone(),
        app_bundle: args.app_bundle.clone(),
        dmg: args.dmg.clone(),
    };

    println!("vibe-bench — VibeCode3-Rust performance suite");
    println!(
        "iterations={} warmup={} heavy={} baseline_rss={} KiB",
        ctx.iterations, ctx.warmup, ctx.heavy_iterations, ctx.rss_baseline_kib
    );

    let mut groups: BTreeMap<String, Value> = BTreeMap::new();
    if wanted("provider") {
        println!("▸ provider latency (loopback mock)…");
        groups.insert("provider_latency".into(), bench_provider::run(&ctx).await);
    }
    if wanted("compaction") {
        println!("▸ compaction timing…");
        groups.insert("compaction".into(), bench_compaction::run(&ctx).await);
    }
    if wanted("memory") {
        println!("▸ memory footprint…");
        groups.insert("memory".into(), bench_memory::run(&ctx).await);
    }
    if wanted("startup") {
        println!("▸ startup time…");
        groups.insert("startup".into(), bench_startup::run(&ctx).await);
    }
    if wanted("bundle") {
        println!("▸ bundle size…");
        groups.insert("bundle".into(), bench_bundle::run(&ctx));
    }

    let report = json!({
        "suite": "vibe-bench",
        "generated_at": vibe_harness::conversation::iso8601_now(),
        "environment": environment(),
        "options": {
            "iterations": ctx.iterations,
            "warmup": ctx.warmup,
            "heavy_iterations": ctx.heavy_iterations,
            "groups": GROUPS,
        },
        "groups": groups,
    });

    std::fs::create_dir_all(&args.out_dir).expect("create out dir");
    let json_path = args.out_dir.join("performance.json");
    std::fs::write(
        &json_path,
        serde_json::to_string_pretty(&report).expect("report json"),
    )
    .expect("write performance.json");
    println!("▸ wrote {}", json_path.display());

    // Console digest so a manual run is immediately readable.
    if let Some(Value::Object(provider)) = report.pointer("/groups/provider_latency") {
        println!("\nprovider latency (ms, median/p95):");
        for key in [
            "reasoning_only_first_token_ms",
            "reasoning_only_first_token_cold_ms",
            "reasoning_only_full_turn_ms",
            "tool_call_full_turn_ms",
            "tool_round_trip_read_file_ms",
            "tool_round_trip_run_shell_ms",
        ] {
            if let Some(Value::Object(stat)) = provider.get(key) {
                println!(
                    "  {key}: median={} p95={} (n={})",
                    stat["median_ms"], stat["p95_ms"], stat["n"]
                );
            }
        }
    }
    if let Some(Value::Object(compaction)) = report.pointer("/groups/compaction") {
        println!("\ncompaction (ms, median/p95):");
        for key in [
            "summarize_10k_prefix_loopback_ms",
            "summarize_10k_prefix_paced_ms",
            "apply_boundary_10k_ms",
            "trigger_turn_prepare_ahead_ms",
            "trigger_turn_synchronous_ms",
        ] {
            if let Some(Value::Object(stat)) = compaction.get(key) {
                println!(
                    "  {key}: median={} p95={} (n={})",
                    stat["median_ms"], stat["p95_ms"], stat["n"]
                );
            }
        }
    }
    if let Some(Value::Object(app)) = report.pointer("/groups/startup/app") {
        println!("\nstartup (ms, median):");
        for key in [
            "spawn_to_first_line_ms",
            "windows-created_ms",
            "setup-complete_ms",
            "window-event_ms",
            "window-focused_ms",
            "first-ipc_ms",
            "spawn_to_first_ipc_ms",
        ] {
            if let Some(Value::Object(stat)) = app.get(key) {
                println!(
                    "  {key}: median={} p95={} (n={})",
                    stat["median_ms"], stat["p95_ms"], stat["n"]
                );
            }
        }
    }
    println!("\ndone. full results: {}", json_path.display());
}
