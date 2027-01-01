//! Subagent system: the `task` tool and bounded child agent loops.
//!
//! Port of AgentCore's subagent stack to the Rust harness:
//! - `SubagentCatalog.swift` — built-in types (general-purpose / explore /
//!   plan), capability modes, and the tool allowlists, verbatim.
//! - `TaskTool.swift` — the `task` tool schema, argument parsing, depth gate
//!   (max 1), job registration, foreground wait / background detach, and the
//!   `<subagent_meta>` result blocks.
//! - `SubAgentRunner.swift` — the child loop: parent backend + model, the
//!   harness system prompt + budget discipline, registry scrub of the
//!   allowlist (unknown names stripped, `task` banned), iteration cap,
//!   stall policy, synthetic closeToolCalls on cancel/stall, and the
//!   final-summary extraction with `[killed]` completion through
//!   `crate::jobs::BackgroundJobs`.
//!
//! Not ported (explicit absences — see the `task` tool body for the honest
//! error paths): custom markdown agents (`.vibecoder/agents/*.md`), the
//! agent mailbox / `resume_agent_id`, worktree `isolation`, G1
//! SubagentStart/SubagentStop hooks, per-child thread stores and live
//! `updateSubagentOutput` progress. Children also deliberately emit no
//! streaming sink events: Swift's TaskTool passes no `onStream` to the
//! runner, so only tool-level events, the tool-strip notice, and the job
//! completion wake are real here.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use vibe_protocol::{ApprovalDecision, BackendConfig, EventMessage, ModelSpec, PermissionRule};

use crate::backend::{http_client, model_descriptor, stream_completion, BackendError, ChatRequest};
use crate::compaction::active_messages;
use crate::conversation::{ChatMessage, ToolCallInvocation};
use crate::engine::{canonical_json, fit_messages_for_budget, EventSink};
use crate::interaction::{ApprovalPrompt, ApprovalSettle};
use crate::permissions::{authorize, PolicyDecision, PolicyInput};
use crate::prompt::{assemble_system_prompt, PromptInput};
use crate::tools::{
    all_registered_schemas, arg_bool, arg_opt_str, execute_tool, permission_for, tool_schemas,
    ToolOutcome, ToolRuntime,
};

// ───────────────────────── SubagentCatalog (Swift verbatim) ─────────────────────────

/// Swift `SubagentCatalog.readOnlyTools`.
pub const READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "list_directory",
    "glob_files",
    "grep_code",
    "fetch_url",
    "web_search",
    "git_status",
    "git_diff",
    "apple_docs",
];

/// Swift `SubagentCatalog.writeTools`.
pub const WRITE_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "apply_patch",
    "create_directory",
    "delete_file",
    "move_file",
];

/// Swift `SubagentCatalog.executeTools`.
pub const EXECUTE_TOOLS: &[&str] = &[
    "run_shell",
    "build_xcode",
    "xcode_build",
    "run_xcode_tests",
    "swift_check",
    "build_swift_package",
];

/// Swift `SubagentCatalog.planTools`.
pub const PLAN_TOOLS: &[&str] = &[
    "read_file",
    "list_directory",
    "glob_files",
    "grep_code",
    "fetch_url",
    "web_search",
    "git_status",
    "git_diff",
    "create_plan",
    "update_todo",
    "revise_plan",
];

/// Swift `SubagentCatalog.exploreTools`.
pub const EXPLORE_TOOLS: &[&str] = &[
    "read_file",
    "list_directory",
    "glob_files",
    "grep_code",
    "git_status",
    "git_diff",
];

/// Swift `SubagentCatalog.allToolsExceptTask`: everything a general-purpose
/// child may touch, minus recursive spawn.
pub fn all_tools_except_task() -> HashSet<&'static str> {
    let mut set: HashSet<&'static str> = READ_ONLY_TOOLS
        .iter()
        .chain(WRITE_TOOLS)
        .chain(EXECUTE_TOOLS)
        .chain(PLAN_TOOLS)
        .copied()
        .collect();
    set.remove("task");
    set
}

/// Swift `SubagentCatalog.generalPurposePrompt` (adapted from Grok Build
/// `xai-tool-types` task.rs).
pub const GENERAL_PURPOSE_PROMPT: &str = "\
Complete the assigned task directly. Do what was asked; nothing more, nothing less. Respond with a detailed writeup when done.

Strengths:
- Searching across large codebases for code, configurations, and patterns
- Multi-file analysis and architecture investigation
- Multi-step research requiring exploration of many files

Guidelines:
- Use grep_code / glob_files / list_directory for broad searches; read_file for known paths.
- Start broad and narrow down. Try multiple search strategies.
- Be thorough: check multiple locations, consider different naming conventions.
- NEVER create files unless absolutely necessary. Prefer editing existing files.
- NEVER create documentation files (*.md) unless explicitly requested.
- Return absolute file paths and relevant code snippets in your final response.
- Do NOT call the `task` tool. Sub-agents cannot spawn sub-sub-agents.

Workspace boundary:
- Default scope is the project workspace. Stay within it unless told otherwise.";

/// Swift `SubagentCatalog.explorePrompt`.
pub const EXPLORE_PROMPT: &str = "\
You are a fast, read-only codebase exploration agent.

=== READ-ONLY MODE ===
You have NO file editing tools. Do not create, modify, or delete files. Do not run shell commands that mutate the system.

Strengths:
- Rapidly finding files using glob patterns
- Searching code with regex patterns
- Reading and analyzing file contents

Guidelines:
- Use list_directory / glob_files for file pattern matching, grep_code for content search, read_file for known paths.
- Maximize parallel tool calls for speed when the parent loop allows.
- Return absolute file paths in your final response.
- Be CONCISE. Your final answer goes back to the parent agent.
- Do NOT call the `task` tool.

Workspace boundary:
- Your default search scope is the project workspace. Do not search outside it unless asked.";

/// Swift `SubagentCatalog.planPrompt`.
pub const PLAN_PROMPT: &str = "\
You are a read-only software architect. Explore the codebase and design implementation plans.

=== READ-ONLY MODE ===
You have NO file editing tools. Do not create, modify, or delete files.

Process:
1. Understand the requirements and any assigned perspective.
2. Explore: read provided files, find patterns with glob_files/grep_code/read_file, trace relevant code paths.
3. Design: consider trade-offs, follow existing patterns, create implementation approach.
4. Detail: step-by-step strategy, dependencies, sequencing, potential challenges.

## Required Output

End your response with:

### Critical Files for Implementation
List 3-5 files most critical for implementing this plan:
- path/to/file1 - [Brief reason]
- path/to/file2 - [Brief reason]
- path/to/file3 - [Brief reason]

Do NOT call the `task` tool.

Workspace boundary:
- Stay within the project workspace unless asked otherwise.";

// ───────────────────────── capability + type parsing ─────────────────────────

/// Swift `SubagentCapabilityMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentCapabilityMode {
    ReadOnly,
    ReadWrite,
    Execute,
    All,
}

impl SubagentCapabilityMode {
    /// Swift `SubagentCapabilityMode.parse` (alias-tolerant; nil for unknown).
    pub fn parse(raw: Option<&str>) -> Option<Self> {
        let raw = raw?.trim().to_ascii_lowercase();
        if raw.is_empty() {
            return None;
        }
        match raw.as_str() {
            "read-only" | "readonly" | "read_only" => Some(Self::ReadOnly),
            "read-write" | "readwrite" | "read_write" => Some(Self::ReadWrite),
            "execute" => Some(Self::Execute),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    /// Swift `SubagentCapabilityMode.toolNames` (before type intersection).
    fn tool_names(self) -> HashSet<&'static str> {
        match self {
            Self::ReadOnly => READ_ONLY_TOOLS.iter().copied().collect(),
            Self::ReadWrite => READ_ONLY_TOOLS.iter().chain(WRITE_TOOLS).copied().collect(),
            Self::Execute => READ_ONLY_TOOLS
                .iter()
                .chain(WRITE_TOOLS)
                .chain(EXECUTE_TOOLS)
                .copied()
                .collect(),
            Self::All => all_tools_except_task(),
        }
    }
}

/// Swift `SubagentIsolationMode.parse`. Worktree isolation is NOT implemented
/// in the Rust harness; `worktree` requests fail with an explicit error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentIsolationMode {
    None,
    Worktree,
}

impl SubagentIsolationMode {
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw.map(str::trim) else {
            return Self::None;
        };
        match raw.to_ascii_lowercase().as_str() {
            "worktree" | "work_tree" | "work-tree" => Self::Worktree,
            _ => Self::None,
        }
    }
}

/// Swift `SubagentType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentType {
    GeneralPurpose,
    Explore,
    Plan,
}

impl SubagentType {
    /// Swift `SubagentType.parse`: omitted / empty / unknown names all fall
    /// back to `general-purpose` (Swift has no unknown-type error).
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
            return Self::GeneralPurpose;
        };
        match raw.to_ascii_lowercase().as_str() {
            "general-purpose" | "general_purpose" | "generalpurpose" | "general" => {
                Self::GeneralPurpose
            }
            "explore" | "explorer" | "search" => Self::Explore,
            "plan" | "planner" | "architect" => Self::Plan,
            _ => Self::GeneralPurpose,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::GeneralPurpose => "general-purpose",
            Self::Explore => "explore",
            Self::Plan => "plan",
        }
    }

    /// Swift `SubagentType.defaultCapability`.
    fn default_capability(self) -> SubagentCapabilityMode {
        match self {
            Self::GeneralPurpose => SubagentCapabilityMode::All,
            Self::Explore | Self::Plan => SubagentCapabilityMode::ReadOnly,
        }
    }

    /// Swift `SubagentType.preferredTools`.
    fn preferred_tools(self) -> HashSet<&'static str> {
        match self {
            Self::GeneralPurpose => all_tools_except_task(),
            Self::Explore => EXPLORE_TOOLS.iter().copied().collect(),
            Self::Plan => PLAN_TOOLS.iter().copied().collect(),
        }
    }

    pub fn system_prompt(self) -> &'static str {
        match self {
            Self::GeneralPurpose => GENERAL_PURPOSE_PROMPT,
            Self::Explore => EXPLORE_PROMPT,
            Self::Plan => PLAN_PROMPT,
        }
    }

    /// Swift `SubagentType.allowedTools`: preferred ∩ capability − `task`.
    pub fn allowed_tools(
        self,
        capability: Option<SubagentCapabilityMode>,
    ) -> HashSet<&'static str> {
        let mode = capability.unwrap_or_else(|| self.default_capability());
        let mut set: HashSet<&'static str> = self
            .preferred_tools()
            .intersection(&mode.tool_names())
            .copied()
            .collect();
        set.remove("task");
        set
    }

    /// Swift TaskTool `typeDefaultMax`: explore/plan get the tighter cap.
    pub fn default_max_iterations(self) -> usize {
        match self {
            Self::Explore | Self::Plan => 12,
            Self::GeneralPurpose => 15,
        }
    }
}

// ───────────────────────── allowlist scrub (AgentToolAllowlist port) ─────────────────────────

/// Swift `AgentToolAllowlist.bannedTools`: always forbidden on subagents.
pub const BANNED_TOOLS: &[&str] = &["task"];

/// Swift `AgentToolAllowlist.ScrubReport`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrubReport {
    pub allowed: HashSet<String>,
    pub stripped_unknown: Vec<String>,
    pub stripped_banned: Vec<String>,
}

impl ScrubReport {
    pub fn did_strip(&self) -> bool {
        !self.stripped_unknown.is_empty() || !self.stripped_banned.is_empty()
    }

    /// Swift `ScrubReport.diagnosticMessage`.
    pub fn diagnostic_message(&self) -> String {
        let mut parts = Vec::new();
        if !self.stripped_unknown.is_empty() {
            let mut unknown = self.stripped_unknown.clone();
            unknown.sort();
            parts.push(format!("unknown: {}", unknown.join(", ")));
        }
        if !self.stripped_banned.is_empty() {
            let mut banned = self.stripped_banned.clone();
            banned.sort();
            parts.push(format!("banned: {}", banned.join(", ")));
        }
        if parts.is_empty() {
            return "no tools stripped".into();
        }
        format!("stripped tools ({})", parts.join("; "))
    }

    /// Swift `ScrubReport.parentStatusMessage(context:)`.
    pub fn parent_status_message(&self, context: &str) -> String {
        if self.did_strip() {
            format!("Tool strip ({context}): {}", self.diagnostic_message())
        } else {
            String::new()
        }
    }
}

/// Swift `AgentToolAllowlist.scrubReport`: declared ∩ known − banned.
fn scrub_report(declared: &HashSet<String>, known: &HashSet<String>) -> ScrubReport {
    let banned: Vec<String> = declared
        .iter()
        .filter(|name| BANNED_TOOLS.contains(&name.as_str()))
        .cloned()
        .collect();
    let unknown: Vec<String> = declared
        .iter()
        .filter(|name| !known.contains(*name) && !BANNED_TOOLS.contains(&name.as_str()))
        .cloned()
        .collect();
    let allowed: HashSet<String> = declared
        .iter()
        .filter(|name| known.contains(*name) && !BANNED_TOOLS.contains(&name.as_str()))
        .cloned()
        .collect();
    let mut stripped_unknown = unknown;
    let mut stripped_banned = banned;
    stripped_unknown.sort();
    stripped_banned.sort();
    ScrubReport {
        allowed,
        stripped_unknown,
        stripped_banned,
    }
}

/// Swift `AgentToolAllowlist.applyReport`: scrub the requested preset against
/// the live registry; when nothing survives, fall back to the read-only core
/// (scrubbed, then raw minus banned as a last resort).
fn apply_report(requested: &HashSet<String>, known: &HashSet<String>) -> ScrubReport {
    let report = scrub_report(requested, known);
    let fallback: HashSet<String> = READ_ONLY_TOOLS
        .iter()
        .map(|name| name.to_string())
        .collect();
    let mut allowed = report.allowed.clone();
    if allowed.is_empty() {
        allowed = scrub_report(&fallback, known).allowed;
    }
    if allowed.is_empty() {
        allowed = fallback
            .iter()
            .filter(|name| !BANNED_TOOLS.contains(&name.as_str()))
            .cloned()
            .collect();
    }
    ScrubReport {
        allowed,
        stripped_unknown: report.stripped_unknown,
        stripped_banned: report.stripped_banned,
    }
}

/// Swift `AgentToolAllowlist.surfaceStrip`: publish the strip notice to the
/// parent surface. In the Rust port the surface is the protocol event
/// `tool.allowlist_stripped` (AgentCore's `.toolAllowlistStripped` event).
fn surface_strip(sink: &Arc<dyn EventSink>, report: &ScrubReport, context: &str) {
    if !report.did_strip() {
        return;
    }
    sink.emit(EventMessage::ToolAllowlistStripped {
        context: context.to_string(),
        summary: report.parent_status_message(context),
        stripped_unknown: report.stripped_unknown.clone(),
        stripped_banned: report.stripped_banned.clone(),
    });
}

// ───────────────────────── parent spawn inputs ─────────────────────────

/// A remembered Always/Never decision for one canonical grant key
/// (Swift `RememberedGrants.GrantDecision`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RememberedGrant {
    Always,
    Never,
}

/// The parent session's Always/Never grant store as seen from the child
/// dispatch seam (W3). Swift's `RememberedGrants` is a process-wide actor,
/// so a subagent's tool calls consult the same grants the parent loop
/// uses, and an "Always allow" answered on a child call is remembered
/// exactly like the parent's own. The engine threads its session grant
/// store in; `None` (bare test runtimes) keeps the child seam on its own.
pub trait SessionGrants: Send + Sync {
    /// The remembered decision for a canonical grant key, if any.
    fn grant_for(&self, key: &str) -> Option<RememberedGrant>;
    /// Persist an explicit Always/Never answer for the key (Swift
    /// `RememberedGrants.remember`: one-shot Once/Deny never write).
    fn remember(&self, key: &str, decision: ApprovalDecision);
}

/// Inputs the engine threads into `ToolRuntime` so the `task` tool can run a
/// child loop with the parent's backend/model and prompt-assembly inputs —
/// the Rust equivalent of what Swift TaskTool captures from `ToolContext`
/// for `SubAgentRunner`. `Default` leaves them unset: runtimes built
/// outside the engine (unit tests) then get Swift's honest
/// "no inference backend" error from the tool.
#[derive(Clone, Default)]
pub struct SubagentInputs {
    pub backend: Option<BackendConfig>,
    pub model: Option<ModelSpec>,
    pub memory_inject: bool,
    pub disabled_tools: HashSet<String>,
    pub rules: Vec<PermissionRule>,
    pub client: Option<reqwest::Client>,
    /// W3: the session's Always/Never grant store — honored on child
    /// asks and written by child Always/Never answers.
    pub grants: Option<Arc<dyn SessionGrants>>,
}

// ───────────────────────── stall policy (ChatLoop port) ─────────────────────────

/// Swift `ChatLoop.planAuthoringTools`: repeated plan updates are progress,
/// not a stall.
const PLAN_AUTHORING_TOOLS: &[&str] = &["create_plan", "update_todo", "revise_plan"];

/// Swift `ChatLoop.turnToolSignature` for the assistant turn just streamed:
/// sorted, order-independent signatures of the non-plan tool calls.
fn turn_tool_signature(invocations: &[ToolCallInvocation]) -> Option<String> {
    let mut sigs: Vec<String> = invocations
        .iter()
        .filter(|call| !PLAN_AUTHORING_TOOLS.contains(&call.name.as_str()))
        .map(|call| {
            let trimmed = call.arguments.trim();
            let canonical = match serde_json::from_str::<Value>(trimmed) {
                Ok(value) => canonical_json(&value),
                Err(_) => trimmed.to_string(),
            };
            format!("{}({})", call.name, canonical)
        })
        .collect();
    if sigs.is_empty() {
        return None;
    }
    sigs.sort();
    Some(sigs.join(" + "))
}

/// Swift `ChatLoop.detectStuckPattern`.
fn detect_stuck_pattern(window: &[String], repetition_threshold: usize) -> Option<String> {
    if repetition_threshold < 2 {
        return None;
    }
    if window.len() >= repetition_threshold {
        let tail = &window[window.len() - repetition_threshold..];
        if tail.iter().all(|sig| sig == &tail[0]) {
            return Some(format!(
                "repeated the same tool call {repetition_threshold} times in a row (`{}`)",
                tail[0]
            ));
        }
    }
    if window.len() >= 4 {
        let tail = &window[window.len() - 4..];
        if tail[0] == tail[2] && tail[1] == tail[3] && tail[0] != tail[1] {
            return Some(format!(
                "alternated between two tool calls without progress (`{}` ↔ `{}`)",
                tail[0], tail[1]
            ));
        }
    }
    None
}

// ───────────────────────── child runner ─────────────────────────

/// Swift `SubAgentRunner.RunResult`, trimmed to what the port surfaces.
#[derive(Debug, Clone)]
pub struct ChildOutcome {
    pub final_text: String,
    pub iterations: usize,
    pub hit_cap: bool,
    pub was_cancelled: bool,
    pub stall_reason: Option<String>,
    pub scrub: Option<ScrubReport>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub tool_count: usize,
    pub duration_ms: u128,
}

impl ChildOutcome {
    /// Swift TaskTool: `String(result.finalText.prefix(2_000))`.
    fn summary(&self) -> String {
        self.final_text.chars().take(2_000).collect()
    }

    /// Swift TaskTool `RunOutcome.failed`: cancel, cap, stall, or an
    /// error-prefixed runner result must not be recorded as a success.
    fn failed(&self, summary: &str) -> bool {
        self.was_cancelled
            || self.hit_cap
            || self.stall_reason.is_some()
            || summary.starts_with("Error:")
            || summary.starts_with("Sub-agent failed")
    }
}

/// Tool-result text Swift uses for calls skipped by cancellation
/// (`AgentCancellation.beforeExecutionMessage`, user-Stop cause).
const CANCEL_MESSAGE: &str = "Cancelled by user before execution.";

fn close_tool_calls(
    invocations: &[ToolCallInvocation],
    reason: &str,
    convo: &mut Vec<ChatMessage>,
) {
    for invocation in invocations {
        convo.push(ChatMessage::tool(
            invocation.id.clone(),
            format!("Skipped: {reason}"),
        ));
    }
}

/// Swift `SubAgentRunner.isCancelled(jobID:)`: cooperative cancel via the
/// parent token (foreground) or a killed background job.
fn job_killed(jobs: &crate::jobs::BackgroundJobs, job_id: &str) -> bool {
    jobs.snapshot(job_id)
        .and_then(|snapshot| snapshot["status"].as_str().map(str::to_string))
        .map(|status| status != "running")
        .unwrap_or(false)
}

/// Build the owned child runtime (Swift: the fresh `ToolContext` the runner
/// builds with `subagentDepth: 1`). Conversation-scoped state (read set,
/// checkpoints, turn id, approvals, hooks) is shared with the parent so
/// child mutations stay checkpointed under the parent's turn; the child
/// gets a fresh plan slot because its conversation is new.
fn child_runtime(parent: &ToolRuntime) -> ToolRuntime {
    ToolRuntime {
        jobs: Arc::clone(&parent.jobs),
        workspace: parent.workspace.clone(),
        project_root: parent.project_root.clone(),
        main_checkout: parent.main_checkout.clone(),
        store_dir: parent.store_dir.clone(),
        permission: parent.permission,
        sandbox_on: parent.sandbox_on,
        read_paths: Arc::clone(&parent.read_paths),
        skills: Arc::clone(&parent.skills),
        checkpoints: parent.checkpoints.clone(),
        interaction: Arc::clone(&parent.interaction),
        sink: Arc::clone(&parent.sink),
        turn_id: parent.turn_id.clone(),
        plan: Arc::new(Mutex::new(None)),
        hooks: Arc::clone(&parent.hooks),
        // Children keep the parent's conversation identity (Swift
        // SubAgentRunner: `conversationID: parentConversationID ?? convo.id`)
        // so the skill tool gate and disabled set stay shared.
        conversation_id: parent.conversation_id.clone(),
        disabled_tools: Arc::clone(&parent.disabled_tools),
        skill_gate: Arc::clone(&parent.skill_gate),
        mcp: parent.mcp.clone(),
        subagent: parent.subagent.clone(),
        subagent_depth: 1,
        // Children share the parent's browser policy + injected driver
        // (Swift's BrowserUseRuntime is process-wide, so a child loop sees
        // the same host driver as the parent).
        browser: parent.browser.clone(),
        // Children inherit the host plan-approval reviewer (Swift
        // `AgentDefinition.planApprovalReviewer` reads the shared
        // loopConfig).
        plan_approval_reviewer: parent.plan_approval_reviewer.clone(),
    }
}

/// Dispatch one child tool call: allowlist gate first (Swift checks
/// `allowed` at the call seam), then the same permission/approval seam the
/// parent engine uses — the Rust dispatcher does not authorize on its own
/// and Swift's ToolRegistry authorizes child calls with the parent's
/// configuration, so skipping it here would silently bypass Plan/Ask mode.
async fn dispatch_child_tool(
    runtime: &ToolRuntime,
    invocation: &ToolCallInvocation,
    allowed: &HashSet<String>,
    cancel: &CancellationToken,
) -> ToolOutcome {
    if !allowed.contains(&invocation.name) {
        let mut names: Vec<&str> = allowed.iter().map(String::as_str).collect();
        names.sort();
        return ToolOutcome::error(format!(
            "Tool '{}' is not available to this sub-agent. Allowed tools: {}.",
            invocation.name,
            names.join(", ")
        ));
    }
    let Some(permission) = permission_for(&invocation.name) else {
        return ToolOutcome::error(format!("Unknown tool `{}`.", invocation.name));
    };
    let parsed: Value =
        serde_json::from_str(&invocation.arguments).unwrap_or_else(|_| serde_json::json!({}));
    let args = if parsed.is_object() {
        parsed
    } else {
        serde_json::json!({})
    };
    let inputs = &runtime.subagent;
    let authorize_child = |args: &serde_json::Value| {
        authorize(&PolicyInput {
            tool: &invocation.name,
            permission,
            args,
            mode: runtime.permission,
            sandbox_on: runtime.sandbox_on,
            workspace: &runtime.workspace,
            rules: &inputs.rules,
            disabled_tools: &inputs.disabled_tools,
        })
    };
    // Authorization pass 1 — the model's original input (Swift
    // `ToolRegistry.authorizedInput` runs `checkPermission` before hooks).
    // `Some(reason)` = the call must not run.
    let settle_ask = |policy: PolicyDecision, policy_args: serde_json::Value| async move {
        match policy {
            PolicyDecision::Allow => None,
            PolicyDecision::Deny(reason) => {
                Some(format!("Permission denied: {reason}"))
            }
            PolicyDecision::Ask { reason, command } => {
                // The grant key is derived from the arguments this pass is
                // authorizing (the model's original input on pass 1, the
                // hook-rewritten call on pass 2 — the parent engine keys
                // grants on the effective call the same way).
                // W3: consult the session's Always/Never grants first —
                // Swift's `RememberedGrants.shared` is process-wide, so a
                // grant earned on a parent call authorizes the child's
                // identical call without a second approval row.
                let key = format!("{}\0{}", invocation.name, canonical_json(&policy_args));
                if let Some(grants) = &inputs.grants {
                    match grants.grant_for(&key) {
                        Some(RememberedGrant::Always) => return None,
                        Some(RememberedGrant::Never) => {
                            return Some(format!(
                                "Permission denied: User denied '{}': {reason}",
                                invocation.name
                            ));
                        }
                        None => {}
                    }
                }
                let decision = runtime
                    .interaction
                    .wait_approval(
                        runtime.sink.as_ref(),
                        cancel,
                        ApprovalPrompt {
                            tool_name: &invocation.name,
                            reason: &reason,
                            command,
                            detail: &format!("VibeCode3 — confirm {}", invocation.name),
                            project_root: &runtime.project_root,
                            worktree_root: if runtime.workspace != runtime.project_root {
                                Some(runtime.workspace.as_path())
                            } else {
                                None
                            },
                            permission_request_already_evaluated: false,
                        },
                    )
                    .await;
                match decision {
                    ApprovalSettle::Decision(ApprovalDecision::Once) => None,
                    // W3: an "Always allow" on a child call is remembered
                    // exactly like the parent's own — it must not
                    // evaporate.
                    ApprovalSettle::Decision(ApprovalDecision::Always) => {
                        if let Some(grants) = &inputs.grants {
                            grants.remember(&key, ApprovalDecision::Always);
                        }
                        None
                    }
                    ApprovalSettle::Decision(ApprovalDecision::Never) => {
                        if let Some(grants) = &inputs.grants {
                            grants.remember(&key, ApprovalDecision::Never);
                        }
                        Some(format!(
                            "Permission denied: User denied '{}': {reason}",
                            invocation.name
                        ))
                    }
                    ApprovalSettle::Decision(ApprovalDecision::Deny) => Some(format!(
                        "Permission denied: User denied '{}': {reason}",
                        invocation.name
                    )),
                    // W6: the expiry denies fail-closed but is honest —
                    // not recorded as a user denial, and not remembered.
                    ApprovalSettle::TimedOut => Some(format!(
                        "Approval for '{}' timed out with no answer — the call was not run.",
                        invocation.name
                    )),
                }
            }
        }
    };
    if let Some(denied) = settle_ask(authorize_child(&args), args.clone()).await {
        return ToolOutcome::error(denied);
    }
    // PreToolUse hook gate + re-authorization on the rewritten input —
    // same contract as the parent engine seam (T3): a changed input re-runs
    // the permission check so a hook rewrite can never ride the original
    // call's authorization, and the effective arguments are what execute.
    let gate = match crate::tools::pre_tool_use_gate(runtime, &invocation.name, &args).await {
        Err(reason) => return ToolOutcome::error(reason),
        Ok(gate) => gate,
    };
    let effective_arguments = match gate.rewritten {
        Some(value) if value != args => {
            if let Some(denied) = settle_ask(authorize_child(&value), value.clone()).await {
                return ToolOutcome::error(denied);
            }
            value.to_string()
        }
        _ => invocation.arguments.clone(),
    };
    let mut outcome = execute_tool(&invocation.name, &effective_arguments, runtime, cancel).await;
    // T11: non-fatal hook diagnostics ride on the child result so a deny
    // hook behind an unported matcher is never a silent no-op.
    if !gate.notes.is_empty() {
        outcome.content = format!(
            "{}\n[hook note] {}",
            outcome.content,
            gate.notes.join("; ")
        );
    }
    outcome
}

/// Run the bounded child agent loop (Swift `SubAgentRunner.run` core):
/// parent backend + model, harness system prompt + the subagent type block,
/// wire-only budget fitting, iteration cap, stall policy, synthetic
/// closeToolCalls, final-summary extraction.
async fn run_child(
    runtime: &ToolRuntime,
    prompt: &str,
    type_prompt: &str,
    requested_allowed: HashSet<String>,
    max_iterations: usize,
    cancel: &CancellationToken,
    job_id: &str,
) -> ChildOutcome {
    let inputs = &runtime.subagent;
    let started = Instant::now();
    let backend = match inputs.backend.clone() {
        Some(backend) => backend,
        None => {
            return ChildOutcome {
                final_text:
                    "Error: task tool has no inference backend in ToolContext. Subagent cannot run."
                        .into(),
                iterations: 0,
                hit_cap: false,
                was_cancelled: false,
                stall_reason: None,
                scrub: None,
                prompt_tokens: 0,
                completion_tokens: 0,
                tool_count: 0,
                duration_ms: started.elapsed().as_millis(),
            };
        }
    };
    let model_spec = match inputs.model.clone() {
        Some(model) if !model.id.trim().is_empty() => model,
        _ => {
            return ChildOutcome {
                final_text: "Error: no model is currently selected — sub-agent cannot run.".into(),
                iterations: 0,
                hit_cap: false,
                was_cancelled: false,
                stall_reason: None,
                scrub: None,
                prompt_tokens: 0,
                completion_tokens: 0,
                tool_count: 0,
                duration_ms: started.elapsed().as_millis(),
            };
        }
    };
    let client = inputs.client.clone().unwrap_or_else(http_client);
    let model = model_descriptor(&model_spec);

    // Registry scrub (Swift: requested allowlist ∩ registered names, `task`
    // banned; unknown names never reach schemas or dispatch). Membership
    // comes from the full registry — deferred tools are registered too
    // (Swift ToolRegistry.registeredNames()), they are just not offered
    // to a fresh child conversation.
    let known: HashSet<String> = all_registered_schemas()
        .into_iter()
        .map(|schema| schema.name)
        .collect();
    let report = apply_report(&requested_allowed, &known);
    surface_strip(&runtime.sink, &report, "SubAgentRunner");
    let allowed = report.allowed.clone();

    // Schemas the child model sees: only the allowed subset. `task` is
    // never in `allowed`, so children cannot see or call it (depth cap 1
    // is enforced at the schema seam AND at the tool's depth gate).
    // Browser verbs follow the project's browsing switch, like the parent
    // loop's offer (Swift: the child's AppSettings.browserUseEnabled).
    // Deferred tools stay hidden: a child is a fresh conversation with no
    // unlockedDeferredTools (Swift ToolSchemaAssembler), so `revise_plan`
    // is registered and dispatchable but never offered to a child model.
    let schemas: Vec<_> = tool_schemas()
        .into_iter()
        .filter(|schema| {
            allowed.contains(&schema.name)
                && (!crate::browser::is_browser_tool_name(&schema.name)
                    || runtime.browser.policy.enabled)
        })
        .collect();
    let tool_chars: usize = schemas
        .iter()
        .map(|schema| {
            schema.name.len() + schema.description.len() + schema.parameters.to_string().len()
        })
        .sum();

    // Same prompt assembly the parent loop uses (harness rules, mode
    // guidance, workspace context, project rules, memory, skills) plus the
    // subagent type prompt from the catalog.
    let mut system_prompt = assemble_system_prompt(&PromptInput {
        workspace: &runtime.workspace,
        project_root: &runtime.project_root,
        main_checkout: runtime.main_checkout.as_deref(),
        model: &model,
        permission: runtime.permission,
        sandbox_on: runtime.sandbox_on,
        has_cua_driver: false,
        skills: &runtime.skills,
        host_prompt: None,
        profile: None,
        memory_inject: inputs.memory_inject,
        // Children don't run the parent's per-turn memory recall; the parent
        // already injected its recall block into its own context.
        memory_recall: None,
    });
    system_prompt.push_str("\n\n");
    system_prompt.push_str(type_prompt);

    // Same request budget discipline as the parent loop.
    let context_length = model_spec.context_length.unwrap_or(32_768).max(2048);
    let output_reserve: i64 = if context_length <= 16_384 { 1024 } else { 4096 };
    let budget_chars = ((context_length - output_reserve).max(1024) as usize)
        .saturating_mul(4)
        .saturating_mul(9)
        / 10;

    let mut convo: Vec<ChatMessage> = vec![ChatMessage::user(prompt.trim().to_string())];
    let mut iterations = 0usize;
    let mut hit_cap = false;
    let mut last_text = String::new();
    let mut was_cancelled = false;
    let mut stall_reason: Option<String> = None;
    let mut signatures: Vec<String> = Vec::new();
    let stall_window = 3usize;
    let mut prompt_tokens = 0i64;
    let mut completion_tokens = 0i64;
    let mut tool_count = 0usize;
    // Set when the transport fails mid-run: Swift's early `errorResult`
    // return ("Sub-agent failed: ...").
    let mut early: Option<ChildOutcome> = None;

    loop {
        if iterations >= max_iterations {
            break;
        }
        if cancel.is_cancelled() || job_killed(&runtime.jobs, job_id) {
            was_cancelled = true;
            break;
        }
        iterations += 1;

        let request_messages = fit_messages_for_budget(
            active_messages(&convo),
            system_prompt.len() + tool_chars,
            budget_chars,
        );
        let mut request = ChatRequest::new(
            model_spec.id.clone(),
            system_prompt.clone(),
            request_messages,
            schemas.clone(),
        );
        // Swift `SamplingParams(temperature: 0.2, topP: 0.95, maxTokens: 4096)`:
        // sub-agents are investigative, not creative.
        request.temperature = 0.2;
        request.top_p = 0.95;
        request.max_tokens = Some(4096);
        let mut on_delta = |_delta| {};
        let completion =
            match stream_completion(&client, &backend, &request, cancel, &mut on_delta).await {
                Ok(completion) => completion,
                Err(BackendError::Cancelled) => {
                    was_cancelled = true;
                    break;
                }
                Err(error) => {
                    // Swift: early `errorResult` return — "Sub-agent failed: ...".
                    early = Some(ChildOutcome {
                        final_text: format!("Sub-agent failed: {error}"),
                        iterations,
                        hit_cap: false,
                        was_cancelled: false,
                        stall_reason: None,
                        scrub: Some(report.clone()),
                        prompt_tokens,
                        completion_tokens,
                        tool_count,
                        duration_ms: started.elapsed().as_millis(),
                    });
                    break;
                }
            };
        prompt_tokens += completion.prompt_tokens.unwrap_or(0);
        completion_tokens += completion.completion_tokens.unwrap_or(0);
        let invocations = completion.tool_calls.clone();
        convo.push(ChatMessage {
            id: uuid::Uuid::new_v4().to_string(),
            role: crate::conversation::Role::Assistant,
            content: completion.content.clone(),
            reasoning_content: completion.reasoning.clone(),
            tool_calls: invocations.clone(),
            tool_call_id: None,
            timestamp: crate::conversation::now_reference_seconds(),
            work_duration_seconds: None,
            thinking_duration_seconds: None,
            images: Vec::new(),
        });

        // No tool calls → final answer.
        if invocations.is_empty() {
            last_text = completion.content.trim().to_string();
            break;
        }

        // Stall subset (Swift SubAgentRunner stallWindow = 3).
        if let Some(signature) = turn_tool_signature(&invocations) {
            signatures.push(signature);
            while signatures.len() > stall_window {
                signatures.remove(0);
            }
            if let Some(reason) = detect_stuck_pattern(&signatures, stall_window) {
                let halt = format!("stalled — {reason}");
                close_tool_calls(&invocations, &halt, &mut convo);
                stall_reason = Some(halt.clone());
                last_text = format!("Sub-agent halted: {halt}");
                break;
            }
        }

        // Dispatch tools serially with a cancel poll between calls
        // (Swift: cancel closes the remaining calls with synthetic results).
        let mut dispatch_cancelled = false;
        for (index, invocation) in invocations.iter().enumerate() {
            if cancel.is_cancelled() || job_killed(&runtime.jobs, job_id) {
                close_tool_calls(&invocations[index..], CANCEL_MESSAGE, &mut convo);
                was_cancelled = true;
                dispatch_cancelled = true;
                break;
            }
            let outcome = dispatch_child_tool(runtime, invocation, &allowed, cancel).await;
            let content = if outcome.is_error && !outcome.content.starts_with("Tool error:") {
                format!("Tool error: {}", outcome.content)
            } else {
                outcome.content
            };
            convo.push(ChatMessage::tool(invocation.id.clone(), content));
            tool_count += 1;
        }
        if dispatch_cancelled {
            break;
        }
    }

    if let Some(early) = early {
        return early;
    }

    // Iteration cap: exited the loop without a final text reply.
    if !was_cancelled
        && stall_reason.is_none()
        && iterations >= max_iterations
        && last_text.is_empty()
    {
        hit_cap = true;
    }

    let final_text = if was_cancelled {
        "Sub-agent cancelled.".to_string()
    } else if !last_text.is_empty() {
        last_text
    } else if hit_cap {
        format!(
            "Sub-agent hit the iteration cap ({max_iterations}) without converging on a final answer."
        )
    } else {
        "Sub-agent finished without producing a final response.".to_string()
    };

    ChildOutcome {
        final_text,
        iterations,
        hit_cap,
        was_cancelled,
        stall_reason,
        scrub: Some(report),
        prompt_tokens,
        completion_tokens,
        tool_count,
        duration_ms: started.elapsed().as_millis(),
    }
}

/// Swift TaskTool `runAndComplete` completion half: settle the job entry.
/// Cancel prefers the killed status — kill a still-running job first, then
/// complete. (Rust `BackgroundJobs` cannot merge the runner summary into a
/// killed snapshot the way Swift's `completeSubagent` does; the killed
/// output keeps the `[killed]` tag only.)
fn complete_child_job(jobs: &crate::jobs::BackgroundJobs, job_id: &str, outcome: &ChildOutcome) {
    let summary = outcome.summary();
    let failed = outcome.failed(&summary);
    if outcome.was_cancelled {
        let still_running = jobs
            .snapshot(job_id)
            .and_then(|snapshot| snapshot["status"].as_str().map(str::to_string))
            .map(|status| status == "running")
            .unwrap_or(false);
        if still_running {
            jobs.kill(job_id);
        }
        jobs.complete_subagent(job_id, summary, true);
    } else {
        jobs.complete_subagent(job_id, summary, failed);
    }
}

/// Swift `TaskTool.parentBackgroundFlag`: `None` when the model omitted both
/// `run_in_background` and `background`.
fn parent_background_flag(args: &Value) -> Option<bool> {
    let set = args.get("run_in_background").is_some() || args.get("background").is_some();
    if !set {
        return None;
    }
    Some(arg_bool(args, "run_in_background", false) || arg_bool(args, "background", false))
}

// ───────────────────────── the `task` tool ─────────────────────────

/// Swift `SubagentCatalog.taskToolDescription`, with the resume paragraph
/// dropped (`resume_agent_id` is not ported — the tool would only error).
pub fn task_tool_description() -> &'static str {
    "Launch a subagent to handle a focused task autonomously. Built-in types:\n- general-purpose: multi-step research / implementation (full tools except nested task)\n- explore: fast read-only codebase exploration\n- plan: read-only architecture / implementation planning\n\nYou MUST set subagent_type. Prefer explore for finding files/code; plan for design; general-purpose for multi-step work that may edit files.\n\nWhen launching multiple independent subagents, emit multiple `task` tool calls in a single assistant message so they run concurrently. `run_in_background: true` still works.\n\nA new task starts fresh — the prompt must be self-contained (include all context the subagent needs; it does not see the parent transcript).\n\nDefault: foreground — waits and returns the subagent's final report. Set run_in_background=true (or background=true) to return task_id immediately; then use get_task_output / wait_tasks / kill_task. Subagents cannot spawn further subagents."
}

/// Dyn-erased entry the dispatcher's `task` arm calls. Erasing the concrete
/// future in a separate function breaks the recursive opaque-type chain
/// (execute_tool → task → child loop → execute_tool) so each Send query
/// terminates; the depth gate caps the runtime recursion at one level.
pub fn dispatch_task<'a>(
    runtime: &'a ToolRuntime,
    args: &'a Value,
    cancel: &'a CancellationToken,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolOutcome> + Send + 'a>> {
    Box::pin(tool_task(runtime, args, cancel))
}

/// The `task` tool (Swift `TaskTool.execute`).
pub async fn tool_task(
    runtime: &ToolRuntime,
    args: &Value,
    cancel: &CancellationToken,
) -> ToolOutcome {
    // Depth gate — Grok Build MAX_SUBAGENT_DEPTH = 1. The schema seam already
    // hides `task` from children; this is the dispatch-level backstop.
    if runtime.subagent_depth >= 1 {
        return ToolOutcome::error(
            "Subagent depth limit exceeded (max 1). Nested subagents cannot spawn further subagents.",
        );
    }

    // `resume_agent_id`: the mailbox / spawn registry is not ported. Swift's
    // truthful answer for an agent nobody requested a resume for.
    if let Some(resume_id) = arg_opt_str(args, "resume_agent_id")
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return ToolOutcome::error(format!("No resume requested for {resume_id}."));
    }

    let prompt = arg_opt_str(args, "prompt").map(str::trim).unwrap_or("");
    if prompt.is_empty() {
        return ToolOutcome::error("task requires a non-empty 'prompt'");
    }
    let description = arg_opt_str(args, "description")
        .map(str::trim)
        .unwrap_or("subagent task");
    let subagent_type = SubagentType::parse(arg_opt_str(args, "subagent_type"));
    let capability = SubagentCapabilityMode::parse(arg_opt_str(args, "capability_mode"));
    let type_label = subagent_type.label();
    let max_iterations = subagent_type.default_max_iterations();

    // Worktree isolation needs a worktree service that the Rust harness does
    // not have; fail explicitly instead of pretending to isolate.
    if SubagentIsolationMode::parse(arg_opt_str(args, "isolation"))
        == SubagentIsolationMode::Worktree
    {
        return ToolOutcome::error(
            "isolation=worktree is not yet available in the Rust harness port.",
        );
    }

    let inputs = &runtime.subagent;
    if inputs.backend.is_none() {
        return ToolOutcome::error(
            "Error: task tool has no inference backend in ToolContext. Subagent cannot run.",
        );
    }
    let model_ready = inputs
        .model
        .as_ref()
        .map(|model| !model.id.trim().is_empty())
        .unwrap_or(false);
    if !model_ready {
        return ToolOutcome::error("Error: no model selected — subagent cannot run.");
    }

    // Effective allowlist: type preset ∩ capability − task − disabled tools
    // (Swift TaskTool subtracts `context.disabledToolNames`).
    let mut allowed: HashSet<String> = subagent_type
        .allowed_tools(capability)
        .into_iter()
        .map(str::to_string)
        .collect();
    for name in &inputs.disabled_tools {
        allowed.remove(name);
    }

    let run_in_background = parent_background_flag(args).unwrap_or(false);

    // Job registration happens for BOTH foreground and background runs
    // (Swift TaskTool registers before either branch).
    let job_description = format!("{type_label}: {description}");
    let task_id = match runtime.jobs.register_subagent(&job_description) {
        Ok(id) => id,
        Err(error) => {
            return ToolOutcome::error(format!("Failed to register subagent job: {error}"));
        }
    };
    // Tag the job with this conversation (monitor_jobs scoped listing).
    runtime.jobs.tag_conversation(&task_id, &runtime.conversation_id);
    // Swift `AgentMailbox.makeAgentId`: "agent_" + lowercased UUID.
    let agent_id = format!("agent_{task_id}");

    let child = child_runtime(runtime);
    let type_prompt = subagent_type.system_prompt().to_string();
    let prompt_owned = prompt.to_string();

    if run_in_background {
        // Detach the runner: the parent gets the task_id immediately
        // (Swift `BackgroundJobManager.attachSubagentWork`). The background
        // child does not inherit the parent turn's cancel token — only
        // kill_task stops it, matching Swift's detached waiter Task.
        let jobs = Arc::clone(&runtime.jobs);
        let job = task_id.clone();
        let bg_cancel = CancellationToken::new();
        tokio::spawn(async move {
            let outcome = run_child(
                &child,
                &prompt_owned,
                &type_prompt,
                allowed,
                max_iterations,
                &bg_cancel,
                &job,
            )
            .await;
            complete_child_job(&jobs, &job, &outcome);
        });
        let body = format!(
            "Background subagent started.\ntask_id: {task_id}\nid: {agent_id}\nagent_id: {agent_id}\ntype: {type_label}\ndescription: {description}\nUse get_task_output / wait_tasks / kill_task.\n\n<subagent_meta>\nid: {agent_id}\ntask_id: {task_id}\nagent_id: {agent_id}\ntype: {type_label}\ndescription: {description}\nbackground: true\nstatus: running\n</subagent_meta>"
        );
        return ToolOutcome::ok(body);
    }

    // Foreground: await the runner inside the tool call (Swift legacy default).
    let outcome = run_child(
        &child,
        &prompt_owned,
        &type_prompt,
        allowed,
        max_iterations,
        cancel,
        &task_id,
    )
    .await;
    complete_child_job(&runtime.jobs, &task_id, &outcome);

    let summary = outcome.summary();
    let failed = outcome.failed(&summary);
    let mut body = format!(
        "{summary}\n\n<subagent_meta>\nid: {agent_id}\ntask_id: {task_id}\nagent_id: {agent_id}\ntype: {type_label}\ndescription: {description}\niterations: {}\nduration_ms: {}\nprompt_tokens: {}\ncompletion_tokens: {}\ntotal_tokens: {}\ncache_read_tokens: 0\ncache_write_tokens: 0\ntool_count: {}\nhit_cap: {}\ncancelled: {}\nstalled: {}\nbackground: false\nsummary_only: true",
        outcome.iterations,
        outcome.duration_ms,
        outcome.prompt_tokens,
        outcome.completion_tokens,
        outcome.prompt_tokens + outcome.completion_tokens,
        outcome.tool_count,
        outcome.hit_cap,
        outcome.was_cancelled,
        outcome.stall_reason.is_some(),
    );
    if let Some(scrub) = outcome.scrub.as_ref().filter(|scrub| scrub.did_strip()) {
        body.push_str(&format!("\ntool_strip: {}", scrub.diagnostic_message()));
        body.push_str(&format!(
            "\ntool_strip_status: {}",
            scrub.parent_status_message(type_label)
        ));
    }
    body.push_str("\n</subagent_meta>");
    ToolOutcome {
        content: body,
        is_error: failed,
        ..ToolOutcome::default()
    }
}

// ───────────────────────── tests ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support;
    use serde_json::json;

    fn set_of(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn catalog_lists_match_swift() {
        // exploreTools ⊆ readOnlyTools (Swift: explore defaults to read-only).
        for name in EXPLORE_TOOLS {
            assert!(READ_ONLY_TOOLS.contains(name), "{name} not read-only");
        }
        let all = all_tools_except_task();
        assert!(!all.contains("task"));
        for name in WRITE_TOOLS.iter().chain(EXECUTE_TOOLS) {
            assert!(all.contains(name), "general-purpose must include {name}");
        }
        for name in ["create_plan", "update_todo", "revise_plan"] {
            assert!(PLAN_TOOLS.contains(&name));
            assert!(all.contains(name));
        }
        // Neither the presets nor the parent-catalog tools like ask_user /
        // load_skill leak into the child surface (Swift catalog parity).
        assert!(!all.contains("ask_user"));
        assert!(!all.contains("load_skill"));
        assert!(!all.contains("execute_code"));
        assert!(!all.contains("get_task_output"));
    }

    #[test]
    fn type_parsing_matches_swift_aliases() {
        assert_eq!(SubagentType::parse(None), SubagentType::GeneralPurpose);
        assert_eq!(SubagentType::parse(Some("")), SubagentType::GeneralPurpose);
        assert_eq!(
            SubagentType::parse(Some(" general-purpose ")),
            SubagentType::GeneralPurpose
        );
        assert_eq!(
            SubagentType::parse(Some("general_purpose")),
            SubagentType::GeneralPurpose
        );
        assert_eq!(
            SubagentType::parse(Some("GENERAL")),
            SubagentType::GeneralPurpose
        );
        assert_eq!(SubagentType::parse(Some("explorer")), SubagentType::Explore);
        assert_eq!(SubagentType::parse(Some("Search")), SubagentType::Explore);
        assert_eq!(SubagentType::parse(Some("planner")), SubagentType::Plan);
        assert_eq!(SubagentType::parse(Some("architect")), SubagentType::Plan);
        // Swift has no unknown-type error: unknown maps to general-purpose.
        assert_eq!(
            SubagentType::parse(Some("banana-researcher")),
            SubagentType::GeneralPurpose
        );
    }

    #[test]
    fn allowed_tools_apply_capability_intersection() {
        let explore = SubagentType::Explore.allowed_tools(None);
        assert_eq!(explore, EXPLORE_TOOLS.iter().copied().collect());
        // Plan's default capability is read-only, so the plan-authoring
        // tools drop out (Swift parity).
        let plan = SubagentType::Plan.allowed_tools(None);
        assert!(plan.contains("read_file"));
        assert!(!plan.contains("create_plan"));
        // general-purpose: full surface minus task.
        let gp = SubagentType::GeneralPurpose.allowed_tools(None);
        assert!(gp.contains("write_file"));
        assert!(gp.contains("run_shell"));
        assert!(!gp.contains("task"));
        // capability_mode only narrows.
        let gp_ro =
            SubagentType::GeneralPurpose.allowed_tools(Some(SubagentCapabilityMode::ReadOnly));
        assert!(gp_ro.contains("read_file"));
        assert!(!gp_ro.contains("write_file"));
        let gp_rw =
            SubagentType::GeneralPurpose.allowed_tools(Some(SubagentCapabilityMode::ReadWrite));
        assert!(gp_rw.contains("write_file"));
        assert!(!gp_rw.contains("run_shell"));
    }

    #[test]
    fn capability_and_isolation_parse_swift_aliases() {
        assert_eq!(
            SubagentCapabilityMode::parse(Some("read-only")),
            Some(SubagentCapabilityMode::ReadOnly)
        );
        assert_eq!(
            SubagentCapabilityMode::parse(Some("readonly")),
            Some(SubagentCapabilityMode::ReadOnly)
        );
        assert_eq!(
            SubagentCapabilityMode::parse(Some("read_write")),
            Some(SubagentCapabilityMode::ReadWrite)
        );
        assert_eq!(
            SubagentCapabilityMode::parse(Some("all")),
            Some(SubagentCapabilityMode::All)
        );
        assert_eq!(SubagentCapabilityMode::parse(Some("nonsense")), None);
        assert_eq!(SubagentCapabilityMode::parse(None), None);
        assert_eq!(
            SubagentIsolationMode::parse(Some("work-tree")),
            SubagentIsolationMode::Worktree
        );
        assert_eq!(
            SubagentIsolationMode::parse(Some("none")),
            SubagentIsolationMode::None
        );
        assert_eq!(
            SubagentIsolationMode::parse(None),
            SubagentIsolationMode::None
        );
    }

    #[test]
    fn scrub_strips_unknown_and_banned_and_falls_back() {
        let known = set_of(&["read_file", "grep_code", "write_file"]);
        let requested = set_of(&["read_file", "grep_code", "fetch_url", "task"]);
        let report = scrub_report(&requested, &known);
        assert_eq!(report.allowed, set_of(&["read_file", "grep_code"]));
        assert_eq!(report.stripped_unknown, vec!["fetch_url".to_string()]);
        assert_eq!(report.stripped_banned, vec!["task".to_string()]);
        assert!(report.did_strip());
        assert!(report.diagnostic_message().contains("unknown: fetch_url"));
        assert!(report.diagnostic_message().contains("banned: task"));
        assert_eq!(
            report.parent_status_message("explore"),
            "Tool strip (explore): stripped tools (unknown: fetch_url; banned: task)"
        );

        // applyReport: empty after scrub → read-only fallback scrubbed.
        let report = apply_report(&set_of(&["fetch_url"]), &known);
        assert_eq!(report.allowed, set_of(&["read_file", "grep_code"]));
        assert_eq!(report.stripped_unknown, vec!["fetch_url".to_string()]);

        // Last resort: nothing known at all → raw fallback minus banned.
        let empty: HashSet<String> = HashSet::new();
        let report = apply_report(&set_of(&["fetch_url"]), &empty);
        assert_eq!(report.allowed.len(), READ_ONLY_TOOLS.len());
        assert!(!report.allowed.contains("task"));
    }

    #[test]
    fn stall_detector_matches_swift() {
        let invocations = |name: &str| {
            vec![ToolCallInvocation {
                id: "c1".into(),
                name: name.into(),
                arguments: "{\"path\":\"src/a.rs\"}".into(),
            }]
        };
        let sig = turn_tool_signature(&invocations("read_file")).unwrap();
        assert!(sig.starts_with("read_file("));
        assert!(sig.contains("\"path\":\"src/a.rs\""));

        // Plan authoring never counts as a stall signature.
        assert!(turn_tool_signature(&invocations("update_todo")).is_none());

        let window: Vec<String> = vec![sig.clone(), sig.clone(), sig.clone()];
        let reason = detect_stuck_pattern(&window, 3).unwrap();
        assert!(reason.starts_with("repeated the same tool call 3 times in a row"));
        // Two identical then a different call: no stall.
        let other = turn_tool_signature(&[ToolCallInvocation {
            id: "c2".into(),
            name: "grep_code".into(),
            arguments: "{}".into(),
        }])
        .unwrap();
        assert!(detect_stuck_pattern(&[sig.clone(), sig.clone(), other], 3).is_none());
    }

    #[tokio::test]
    async fn task_tool_guards_depth_prompt_isolation_and_backend() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();

        // Depth cap 1: a child runtime never gets a second task.
        env.runtime.subagent_depth = 1;
        let depth = crate::tools::execute_tool(
            "task",
            r#"{"prompt":"x","description":"x","subagent_type":"explore"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(depth.is_error);
        assert!(depth
            .content
            .contains("Subagent depth limit exceeded (max 1). Nested subagents cannot spawn further subagents."));
        env.runtime.subagent_depth = 0;

        // Missing prompt.
        let empty =
            crate::tools::execute_tool("task", r#"{"description":"x"}"#, &env.runtime, &cancel)
                .await;
        assert!(empty.is_error);
        assert_eq!(empty.content, "task requires a non-empty 'prompt'");

        // Unported isolation fails explicitly.
        let isolated = crate::tools::execute_tool(
            "task",
            r#"{"prompt":"x","description":"x","subagent_type":"explore","isolation":"worktree"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(isolated.is_error);
        assert!(isolated
            .content
            .contains("isolation=worktree is not yet available"));

        // Resume is not ported: honest Swift "no resume requested" error.
        let resume = crate::tools::execute_tool(
            "task",
            r#"{"prompt":"x","description":"x","subagent_type":"explore","resume_agent_id":"agent_abc"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(resume.is_error);
        assert_eq!(resume.content, "No resume requested for agent_abc.");

        // No inference backend on a bare runtime (Swift message).
        let backend = crate::tools::execute_tool(
            "task",
            r#"{"prompt":"find it","description":"x","subagent_type":"explore"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(backend.is_error);
        assert_eq!(
            backend.content,
            "Error: task tool has no inference backend in ToolContext. Subagent cannot run."
        );

        // Background flag parsing (Swift parentBackgroundFlag).
        assert_eq!(parent_background_flag(&json!({})), None);
        assert_eq!(
            parent_background_flag(&json!({"run_in_background": true})),
            Some(true)
        );
        assert_eq!(
            parent_background_flag(&json!({"background": true})),
            Some(true)
        );
        assert_eq!(
            parent_background_flag(&json!({"run_in_background": false, "background": true})),
            Some(true)
        );
        assert_eq!(
            parent_background_flag(&json!({"run_in_background": false})),
            Some(false)
        );
    }
}
