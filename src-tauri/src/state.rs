use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use vibe_harness::mcp_tasks::McpTaskRunner;
use vibe_harness::HarnessSession;
use vibe_protocol::BackendKind;
use vibe_workspace::WorkspaceStore;

use crate::browser::DriverRegistry;
use crate::remote::RemoteHub;

/// Opt-in startup probe for the performance suite (`crates/vibe-bench`):
/// with `VIBECODE3_BENCH_STARTUP=1` in the environment, the app prints
/// one-shot `BENCH startup <label> <ms>` marks to stdout — the elapsed
/// milliseconds from `run()` entry to each milestone (setup complete,
/// first window focused, first IPC handled). Zero cost and zero output in
/// normal runs.
pub struct StartupProbe {
    start: Instant,
    marks: Mutex<HashMap<&'static str, AtomicBool>>,
}

impl StartupProbe {
    pub fn from_env() -> Option<Arc<Self>> {
        let enabled = std::env::var_os("VIBECODE3_BENCH_STARTUP")
            .map(|value| value == *"1")
            .unwrap_or(false);
        if enabled {
            Some(Arc::new(Self {
                start: Instant::now(),
                marks: Mutex::new(HashMap::new()),
            }))
        } else {
            None
        }
    }

    /// Emit the mark the first time this label is seen; later calls are
    /// no-ops (focus events and IPC calls repeat, the benchmark wants the
    /// first only).
    pub fn mark(&self, label: &'static str) {
        if self.reserve(label) {
            println!(
                "BENCH startup {} {}",
                label,
                self.start.elapsed().as_millis()
            );
            use std::io::Write;
            let _ = std::io::stdout().flush();
        }
    }

    /// Testable core: has this label been emitted yet? One atomic
    /// reserve-and-remember under the lock, so concurrent emitters cannot
    /// double-print.
    fn reserve(&self, label: &'static str) -> bool {
        let Ok(mut marks) = self.marks.lock() else {
            return false;
        };
        match marks.get(label) {
            Some(seen) => !seen.swap(true, Ordering::SeqCst),
            None => {
                marks.insert(label, AtomicBool::new(true));
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_reserves_each_label_exactly_once() {
        let probe = StartupProbe {
            start: Instant::now(),
            marks: Mutex::new(HashMap::new()),
        };
        assert!(probe.reserve("window-focused"));
        assert!(!probe.reserve("window-focused"));
        assert!(probe.reserve("first-ipc"));
        assert!(!probe.reserve("first-ipc"));
        assert!(probe.reserve("window-focused") == false);
    }

    #[test]
    fn concurrent_reserve_still_emits_once() {
        let probe = Arc::new(StartupProbe {
            start: Instant::now(),
            marks: Mutex::new(HashMap::new()),
        });
        let winners = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let probe = Arc::clone(&probe);
            let winners = Arc::clone(&winners);
            handles.push(std::thread::spawn(move || {
                if probe.reserve("first-ipc") {
                    winners.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("probe thread");
        }
        assert_eq!(winners.load(Ordering::SeqCst), 1);
    }
}

pub struct EnginePool {
    pub sessions: HashMap<String, Arc<HarnessSession>>,
    pub backends: HashMap<String, BackendKind>,
    pub last_used: HashMap<String, u64>,
    pub clock: u64,
    pub max_sessions: usize,
}

impl EnginePool {
    pub fn new(max_sessions: usize) -> Self {
        Self {
            sessions: HashMap::new(),
            backends: HashMap::new(),
            last_used: HashMap::new(),
            clock: 0,
            max_sessions: max_sessions.max(1),
        }
    }

    pub fn touch(&mut self, chat_key: &str) {
        self.clock += 1;
        self.last_used.insert(chat_key.to_string(), self.clock);
    }
}

pub struct AppState {
    pub store: Arc<WorkspaceStore>,
    pub pool: Arc<Mutex<EnginePool>>,
    pub http: reqwest::Client,
    pub remote: Arc<RemoteHub>,
    /// The installed host browser drivers, one hidden webview window per
    /// chat (Swift sidecar `syncBrowserDriver`). Owns the window
    /// cleanup when browsing goes off or a session closes.
    pub browser_drivers: DriverRegistry,
    /// The `mcp:task:*` runner (TS src/main/mcp-tasks.ts): background
    /// MCP tool tasks with polling, TTL and `mcp:task:update` events.
    pub mcp_tasks: Arc<McpTaskRunner>,
    /// Opt-in startup probe (`None` in normal runs); the first
    /// `vibe_invoke` is marked on it.
    pub bench_probe: Option<Arc<StartupProbe>>,
}
