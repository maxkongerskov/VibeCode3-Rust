//! Group 4 — startup time.
//!
//! Two layers:
//! 1. In-process harness boot (what the Tauri shell pays at setup and per
//!    chat): opening the workspace store and constructing a
//!    `HarnessSession`.
//! 2. The real packaged app (`cargo tauri build` binary): launched with
//!    the opt-in `VIBECODE3_BENCH_STARTUP=1` probe, it prints
//!    `BENCH startup <label> <ms>` marks on stdout — process entry,
//!    windows-created (top of the setup hook; Tauri builds config windows
//!    immediately before it), setup-complete, window-focused (first window
//!    on screen and key — the first builder-level window event observed)
//!    and first-ipc (the renderer's first `vibe_invoke` handled — JS is
//!    alive and the UI is mounted). The bench binary drives the app from
//!    outside, parses the marks and kills the app after the first IPC.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use vibe_harness::engine::{NoopEventSink, SessionOptions};
use vibe_protocol::{BackendConfig, BackendKind, ExecutionMode, ModelSpec};
use vibe_workspace::WorkspaceStore;

use crate::session::CONTEXT;
use crate::stats::Stat;
use crate::BenchCtx;

const APP_RUNS: usize = 5;
const APP_DEADLINE: Duration = Duration::from_secs(40);

#[cfg(test)]
mod tests {
    use super::parse_probe_line;

    #[test]
    fn probe_line_parses_label_and_milliseconds() {
        assert_eq!(
            parse_probe_line("BENCH startup first-ipc 412"),
            Some(("first-ipc", 412))
        );
        assert_eq!(
            parse_probe_line("BENCH startup setup-complete 88"),
            Some(("setup-complete", 88))
        );
        assert_eq!(parse_probe_line("BENCH startup main 0"), Some(("main", 0)));
        // Noise on stdout must not parse as a mark.
        assert_eq!(parse_probe_line("some other log line"), None);
        assert_eq!(parse_probe_line("BENCH startup not-a-number"), None);
        assert_eq!(parse_probe_line(""), None);
    }
}

fn push_timed(group: &mut Map<String, Value>, label: &str, samples: &[f64]) {
    group.insert(
        label.into(),
        serde_json::to_value(Stat::from_samples(samples)).expect("stat json"),
    );
}

/// One parsed `BENCH startup <label> <ms>` line.
pub fn parse_probe_line(line: &str) -> Option<(&str, u64)> {
    let rest = line.strip_prefix("BENCH startup ")?;
    let (label, ms) = rest.split_once(' ')?;
    let ms: u64 = ms.trim().parse().ok()?;
    Some((label, ms))
}

/// Spawn the packaged app with the probe env and collect marks until the
/// first IPC is handled (or the deadline hits). Returns per-run marks plus
/// externally measured spawn→first-stdout-line time.
fn probe_app_run(binary: &Path, store_dir: &Path) -> std::io::Result<Vec<(String, u64)>> {
    std::fs::create_dir_all(store_dir)?;
    let mut command = std::process::Command::new(binary);
    command
        .env("VIBECODE3_BENCH_STARTUP", "1")
        .env("VIBECODE3_STORE_DIR", store_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .stdin(std::process::Stdio::null());
    let spawned = Instant::now();
    let mut child = command.spawn()?;

    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = std_mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut marks = Vec::new();
    let mut first_line_ms: Option<u64> = None;
    let deadline = Instant::now() + APP_DEADLINE;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(line) => {
                if first_line_ms.is_none() {
                    first_line_ms = Some(spawned.elapsed().as_millis() as u64);
                }
                if let Some((label, ms)) = parse_probe_line(&line) {
                    marks.push((label.to_string(), ms));
                    if label == "first-ipc" {
                        break;
                    }
                }
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();

    // Attach the external spawn→probe-entry time as its own mark so the
    // stats cover the full spawn→first-ipc span, not just post-main.
    if let Some(ms) = first_line_ms {
        marks.push(("spawn_to_first_line".into(), ms));
    }
    Ok(marks)
}

pub async fn run(ctx: &BenchCtx) -> Value {
    let mut group = Map::new();

    // ── in-process boot: store open + session construction ─────────────
    {
        let mut store_samples = Vec::new();
        let mut session_samples = Vec::new();
        for _ in 0..ctx.iterations {
            let root = tempfile::tempdir().expect("temp dir");
            let workspace = root.path().join("workspace");
            std::fs::create_dir_all(&workspace).expect("workspace dir");

            let start = Instant::now();
            let _store = WorkspaceStore::new(root.path().join("store"));
            store_samples.push(start.elapsed().as_secs_f64() * 1000.0);

            let start = Instant::now();
            let session = vibe_harness::engine::HarnessSession::new(SessionOptions {
                session_id: "startup-bench".into(),
                project_root: workspace.clone(),
                main_checkout: None,
                backend: BackendConfig {
                    kind: BackendKind::Custom,
                    base_url: Some("http://127.0.0.1:9/v1".into()),
                    api_key: None,
                },
                model: ModelSpec {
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
                },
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
                history: None,
                store_dir: root.path().join("store"),
                sandbox: false,
                sink: std::sync::Arc::new(NoopEventSink),
                client: Some(ctx.http.clone()),
            })
            .expect("bench session");
            drop(session);
            session_samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        push_timed(&mut group, "workspace_store_open_ms", &store_samples);
        push_timed(&mut group, "harness_session_new_ms", &session_samples);
    }

    // ── packaged app startup (needs `cargo tauri build`) ────────────────
    let binary: Option<PathBuf> = ctx
        .app_binary
        .clone()
        .or_else(|| Some(default_app_binary(&ctx.repo_root)))
        .filter(|path| path.exists());
    let Some(binary) = binary else {
        group.insert(
            "app".into(),
            json!({
                "status": "skipped",
                "reason": "no packaged app binary found — run `cargo tauri build` first",
            }),
        );
        return Value::Object(group);
    };

    let mut per_mark: std::collections::BTreeMap<String, Vec<f64>> =
        std::collections::BTreeMap::new();
    let mut completed_runs = 0usize;
    for run in 0..APP_RUNS {
        let store_dir = std::env::temp_dir().join(format!(
            "vibecode3-bench-store-{}-{run}",
            std::process::id()
        ));
        match probe_app_run(&binary, &store_dir) {
            Ok(marks) => {
                let saw_first_ipc = marks.iter().any(|(label, _)| label == "first-ipc");
                if saw_first_ipc {
                    completed_runs += 1;
                }
                for (label, ms) in marks {
                    per_mark.entry(label).or_default().push(ms as f64);
                }
            }
            Err(error) => {
                group.insert(
                    "app".into(),
                    json!({
                        "status": "error",
                        "reason": error.to_string(),
                        "runs_completed": completed_runs,
                    }),
                );
                return Value::Object(group);
            }
        }
        let _ = std::fs::remove_dir_all(&store_dir);
    }

    let mut app = Map::new();
    app.insert("status".into(), "ok".into());
    app.insert("runs".into(), json!(APP_RUNS));
    app.insert("runs_with_first_ipc".into(), json!(completed_runs));
    app.insert("binary".into(), json!(binary.display().to_string()));
    for (label, samples) in &per_mark {
        app.insert(
            format!("{label}_ms"),
            serde_json::to_value(Stat::from_samples(samples)).expect("stat json"),
        );
    }
    // The headline: spawn → renderer answering its first IPC request.
    if let Some(samples) = per_mark.get("first-ipc") {
        let total: Vec<f64> = per_mark
            .get("spawn_to_first_line")
            .map(|spawn| {
                samples
                    .iter()
                    .zip(spawn.iter())
                    .map(|(a, b)| a + b)
                    .collect()
            })
            .unwrap_or_else(|| samples.clone());
        app.insert(
            "spawn_to_first_ipc_ms".into(),
            serde_json::to_value(Stat::from_samples(&total)).expect("stat json"),
        );
    }
    group.insert("app".into(), Value::Object(app));
    group.insert(
        "method".into(),
        json!({
            "marks": [
                "main: probe created at run() entry (process main)",
                "windows-created: top of the setup hook — Tauri builds config windows immediately before it",
                "setup-complete: Tauri setup returned, state managed",
                "window-event / window-focused: first builder-level window event — Focused(true) in every run (window on screen and key); creation-time Resized was not observed on macOS",
                "first-ipc: first vibe_invoke handled (renderer JS alive — window with mounted UI)",
                "spawn_to_first_line: exec → first probe line (loader + runtime)"
            ],
            "note": "probe is env-gated (VIBECODE3_BENCH_STARTUP=1); zero cost in normal runs",
            "store": "isolated temp store per run",
        }),
    );
    Value::Object(group)
}

fn default_app_binary(repo_root: &Path) -> PathBuf {
    repo_root.join("target/release/bundle/macos/VibeCode3.app/Contents/MacOS/VibeCode3")
}
