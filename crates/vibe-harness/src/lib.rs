//! In-process Rust harness for VibeCode3.
//!
//! This is the port target for AgentCore and the Swift `vibecode2-headless`
//! sidecar. It owns the agent loop, tool execution, permissions, checkpoints,
//! skills and protocol/v0 events without spawning a sidecar process.

pub mod backend;
pub mod browser;
pub mod checkpoints;
pub mod codeindex;
pub mod compaction;
pub mod compatibility;
pub mod conversation;
pub mod cron;
pub mod cua;
pub mod diagnostic_lsp;
pub mod editblock;
pub mod engine;
pub mod execute_code;
pub mod git_tools;
pub mod hooks;
pub mod interaction;
pub mod jobhistory;
pub mod jobmonitor;
pub mod jobs;
pub mod journal;
pub mod mailbox;
pub mod mcp;
pub mod mcp_oauth;
pub mod mcp_tasks;
pub mod memory;
pub mod output_budget;
pub mod permissions;
pub mod planmode;
pub mod plugin_tools;
pub mod pr_policy;
pub mod project_diagnostics;
pub mod prompt;
pub mod session_context;
pub mod skillgate;
pub mod skills;
pub mod subagents;
pub mod thinking;
pub mod tools;
pub mod webfetch;
pub mod websearch;
pub mod xcode;

pub use engine::{
    EngineError, EngineExitInfo, EventSink, HarnessSession, NoopEventSink, SessionOptions
};
