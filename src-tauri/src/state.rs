use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use vibe_harness::mcp_tasks::McpTaskRunner;
use vibe_harness::HarnessSession;
use vibe_protocol::BackendKind;
use vibe_workspace::WorkspaceStore;

use crate::browser::DriverRegistry;
use crate::remote::RemoteHub;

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
}
