//! Built-in tools for the Rust harness.
//!
//! Names, argument shapes and result conventions follow AgentCore's builtins
//! so existing skills, prompts and transcript cards keep working. Every
//! mutating tool snapshots its pre-state into the turn checkpoint and runs
//! behind the policy gate in `permissions.rs`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use vibe_protocol::{ExecutionMode, PatchDecision};

use crate::checkpoints::CheckpointStore;
use crate::editblock;
use crate::engine::EventSink;
use crate::interaction::{unified_diff_preview, InteractionDesk};
use crate::permissions::{
    canonical_for_confinement, lexical_normalize, path_confined, resolve_path,
};
use crate::jobs::BackgroundJobs;
use crate::skills::{self, DiscoveredSkill};

#[derive(Debug, Clone)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolSchema {
    pub fn simple(name: &str, description: &str) -> Self {
        Self {
            name: name.to_string(),
            description: description.to_string(),
            parameters: json!({"type": "object", "properties": {}, "required": []}),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    pub mutated_paths: Vec<String>,
    pub shell_exit_code: Option<i64>,
    pub extras: HashMap<String, String>,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            ..Self::default()
        }
    }
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStatus {
    Pending,
    InProgress,
    Done,
    Failed,
    Skipped,
}

impl PlanStatus {
    fn marker(self) -> char {
        match self {
            PlanStatus::Pending => ' ',
            PlanStatus::InProgress => '~',
            PlanStatus::Done => 'x',
            PlanStatus::Failed => '!',
            PlanStatus::Skipped => '-',
        }
    }
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" | "todo" => Some(PlanStatus::Pending),
            "in_progress" | "in-progress" | "inprogress" | "inProgress" | "active" => {
                Some(PlanStatus::InProgress)
            }
            "done" | "completed" | "complete" => Some(PlanStatus::Done),
            "failed" | "error" => Some(PlanStatus::Failed),
            "skipped" | "skip" => Some(PlanStatus::Skipped),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlanStep {
    pub id: usize,
    pub text: String,
    pub status: PlanStatus,
    pub result: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub goal: String,
    pub steps: Vec<PlanStep>,
}

impl Plan {
    pub fn render(&self) -> String {
        let done = self
            .steps
            .iter()
            .filter(|step| step.status == PlanStatus::Done)
            .count();
        let mut lines = vec![format!("Plan — {}", self.goal)];
        for step in &self.steps {
            let mut line = format!("{}. [{}] {}", step.id, step.status.marker(), step.text);
            if let Some(result) = step.result.as_ref().filter(|text| !text.trim().is_empty()) {
                line.push_str(" → ");
                line.push_str(result.trim());
            }
            lines.push(line);
        }
        lines.push(format!("Progress: {done}/{} complete", self.steps.len()));
        lines.join("\n")
    }

    fn renumber(&mut self) {
        for (index, step) in self.steps.iter_mut().enumerate() {
            step.id = index + 1;
        }
    }
}

pub struct ToolRuntime {
    pub jobs: Arc<BackgroundJobs>,
    pub workspace: PathBuf,
    pub project_root: PathBuf,
    pub main_checkout: Option<PathBuf>,
    pub store_dir: PathBuf,
    pub permission: ExecutionMode,
    pub sandbox_on: bool,
    pub read_paths: Arc<Mutex<HashSet<PathBuf>>>,
    pub skills: Arc<Vec<DiscoveredSkill>>,
    pub checkpoints: CheckpointStore,
    pub interaction: Arc<InteractionDesk>,
    pub sink: Arc<dyn EventSink>,
    pub turn_id: String,
    pub plan: Arc<Mutex<Option<Plan>>>,
    pub hooks: Arc<crate::hooks::HookDispatcher>,
    /// Conversation (engine session) id — the per-conversation key for
    /// conversation-scoped state like the skill tool gate (Swift
    /// `ToolContext.conversationID`; children inherit their parent's key).
    pub conversation_id: String,
    /// Settings-disabled tool names (Swift `ToolContext.disabledToolNames`).
    pub disabled_tools: Arc<HashSet<String>>,
    /// In-session skill allowlist gate (AgentCore `SkillToolGate.shared`).
    /// The engine installs the process-shared gate; tests build isolated
    /// ones so parallel cases never cross.
    pub skill_gate: Arc<crate::skillgate::SkillToolGate>,
    /// MCP pool connected at turn start, when user-configured servers
    /// exist. Namespaced `server__tool` calls route here.
    pub mcp: Option<Arc<crate::mcp::McpPool>>,
    /// Parent-side inputs the `task` tool needs to spawn child agent loops
    /// (Swift TaskTool captures these from ToolContext for SubAgentRunner).
    pub subagent: crate::subagents::SubagentInputs,
    /// Nesting depth (Swift `ToolContext.subagentDepth`). 0 = parent loop;
    /// children run at 1 and can never spawn further subagents.
    pub subagent_depth: usize,
    /// Browser tooling for this turn (Swift `BrowserUseRuntime.driver()` +
    /// the sidecar's live `BrowserPolicy`): the policy is the project's
    /// browsing switch and host allow-list; the driver is the injected
    /// host webview driver — `None` until the Tauri shell provides one,
    /// so the four `browser_*` tools fail closed with an explicit error
    /// (see the `browser` module docs).
    pub browser: crate::browser::BrowserContext,
    /// Optional host gate for `exit_plan_mode` (Swift
    /// `ToolContext.planApprovalReviewer`). `None` — what the VibeCode2
    /// sidecar configures — auto-approves the plan; children inherit
    /// their parent's reviewer (Swift reads it from the shared loopConfig).
    pub plan_approval_reviewer: Option<Arc<dyn crate::planmode::PlanApprovalReviewer>>,
}

impl ToolRuntime {
    pub fn full_access(&self) -> bool {
        self.permission == ExecutionMode::Full
    }

}

pub fn tool_catalog() -> Vec<(&'static str, &'static str, crate::permissions::ToolPermissionKind)> {
    use crate::permissions::ToolPermissionKind as P;
    vec![
        ("read_file", "Read the contents of a file. Returns up to maxLines lines starting at offset (1-indexed).", P::ReadOnly),
        ("write_file", "Write the entire contents of a file. Creates parent directories if needed. Prefer edit_file for edits to existing files. Overwriting an existing file requires a prior read_file in this conversation (read-before-edit).", P::Mutates),
        ("edit_file", "Edit a file by applying one or more SEARCH/REPLACE blocks. Existing files require a prior read_file.", P::Mutates),
        ("apply_patch", "Apply a unified diff patch to one or more files atomically.", P::Mutates),
        ("list_directory", "List entries in a directory. Returns names, sizes, and modification times. Hidden files excluded by default.", P::ReadOnly),
        ("grep_code", "Search files for an extended regex pattern. Returns matching lines with file:line prefixes.", P::ReadOnly),
        ("glob_files", "Find files by glob pattern. Returns matching paths sorted by modification time (newest first).", P::ReadOnly),
        ("run_shell", "Run a shell command in the workspace. Non-interactive; output is bounded and a timeout is enforced.", P::Executes),
        ("execute_code", "Run a bounded Python or JavaScript script in the sandbox. Returns only the script's output, not the code.", P::Executes),
        ("git_status", "git status -sb in the active working directory.", P::ReadOnly),
        ("git_diff", "git diff in the active working directory. Defaults to unstaged changes; pass staged=true for staged.", P::ReadOnly),
        ("git_commit", "Create a git commit in the project/worktree with the given message. By default stages all changes then commits. Does not push.", P::Executes),
        ("create_pull_request", "Open a GitHub pull request using the `gh` CLI for the current project/worktree. Requires `gh` on PATH and a configured remote.", P::Executes),
        ("project_diagnostics", "Run a bounded project diagnostics check (TypeScript tsc --noEmit, Python syntax compile, or swift build) in the project/worktree.", P::Executes),
        ("delete_file", "Delete a file or directory. Directory deletion is recursive.", P::Mutates),
        ("move_file", "Move or rename a file or directory. Creates parent directories; refuses to overwrite unless overwrite=true.", P::Mutates),
        ("create_directory", "Create a directory, including missing parents. No-op if it already exists.", P::Mutates),
        // AgentCore XcodeBuildTool / XcodeProjectEditorTool (Swift
        // permissions .executes / .mutates; offered like VibeCode2 does
        // with the Xcode MCP bridge off). macOS-only — see xcode.rs.
        ("xcode_build", "Run Xcode build/test commands and return summarised output. Actions:\n  • build         — `xcodebuild build` with auto-located workspace/project.\n  • test          — `xcodebuild test` with optional -only-testing filter.\n  • clean         — `xcodebuild clean`.\n  • list_schemes  — `xcodebuild -list -json`.\n  • get_log       — raw output of the most recent build/test.\n  • swift_check   — `xcrun swiftc -typecheck` against a single .swift file.", P::Executes),
        ("xcode_project_editor", "Edit an Xcode project (`.xcodeproj/project.pbxproj`). Actions:\n  • add_file        — register an existing file with the project so `xcodebuild` compiles it. Auto-locates the .xcodeproj, generates UUIDs, inserts PBXFileReference + PBXBuildFile + a PBXGroup child entry, and appends to the first PBXSourcesBuildPhase when the file is compilable.\n  • find_xcodeproj  — locate the .xcodeproj under the given path (or the project root). Read-only.", P::Mutates),
        ("load_skill", "Load a reusable skill (SKILL.md) by name into this turn. Use when a listed skill matches the task.", P::ReadOnly),
        ("ask_user", "Pause and ask the user a clarifying question before proceeding. Use only when genuinely blocked.", P::ReadOnly),
        ("memory", "Persist project memory across sessions: log_decision (DECISIONS.md), write_handoff (SESSION_HANDOFF.md), read, and remember (workspace memory index).", P::Mutates),
        ("memory_search", "Search cross-session project memory (hybrid keyword recall). Returns relevant snippets with source tags.", P::ReadOnly),
        ("memory_get", "Fetch a full memory chunk by id from a prior memory_search result.", P::ReadOnly),
        ("get_task_output", "Snapshot status and output for a background shell or subagent task_id.", P::ReadOnly),
        ("wait_tasks", "Wait for one or more background tasks. mode=wait_all (default) or wait_any.", P::ReadOnly),
        ("kill_task", "Terminate a background shell or subagent task.", P::Executes),
        ("list_background_jobs", "List this conversation's background shell/subagent jobs with live status.", P::ReadOnly),
        ("create_plan", "Lay out a short plan for multi-step work: a one-line goal and ordered steps.", P::ReadOnly),
        ("update_todo", "Update one plan step's status as you work.", P::ReadOnly),
        ("revise_plan", "Amend the current plan without resetting finished steps.", P::ReadOnly),
        // Not readOnly: general-purpose children can write/shell (Swift
        // TaskTool.permission = .executes).
        ("task", "Launch a subagent (explore, plan, or general-purpose) to handle a focused task autonomously. Foreground by default; run_in_background returns a task_id immediately.", P::Executes),
        // AgentCore network fetchers + session/mailbox/monitor/checkpoint
        // tools (Swift permissions: .network, .readOnly, .executes, .mutates).
        ("web_search", "Search the public web (brave / serpapi / duckduckgo — duckduckgo needs no key). Returns a JSON array of {title, url, snippet}.", P::Network),
        ("fetch_url", "Fetch a web page and return its main text content with HTML stripped. Output is capped at ~10K characters.", P::Network),
        ("apple_docs", "Search Apple Developer documentation (developer.apple.com/documentation) via web_search with a site: filter.", P::Network),
        ("fetch_rss", "Fetch and parse an RSS 2.0 or Atom 1.0 feed (up to 25 items). Auto-discovers feeds when given a homepage URL.", P::Network),
        ("read_session_context", "Read relevant or handoff context from another persisted conversation.", P::ReadOnly),
        ("send_message", "Send a message to another agent. Plain chat output is NOT visible to other agents; this tool is the only channel.", P::Executes),
        ("monitor_jobs", "List in-app background shell/subagent jobs (read-only; not a full process monitor).", P::ReadOnly),
        ("restore_checkpoint", "Restore project files from the latest (or specified) turn checkpoint taken before agent mutations this session.", P::Mutates),
        // AgentCore BrowserUseTools: `.network` permission, "web" category.
        // Offered only in a project whose browsing switch is on (the
        // engine gates the schema offer; the tools enforce the policy).
        ("browser_navigate", "Open a URL in VibeCode's isolated this-Mac browser (WKWebView, not your desktop Chrome/Safari, not cloud, not phone/LAN remote). Requires the Browser use opt-in. Fails closed on local/private URLs. The host allow-list gates navigations, not in-page network requests: a loaded page's own fetch/XHR/WebSocket to other hosts is not fenced in this port.", P::Network),
        ("browser_snapshot", "Read the isolated this-Mac browser: title, URL, visible text, and a short list of clickable elements (CSS selectors). Not a desktop screenshot. Not cloud. Use after browser_navigate.", P::Network),
        ("browser_click", "Click a CSS selector in the isolated this-Mac browser. Not desktop click. Not cloud. Requires Browser use opt-in and a prior browser_navigate.", P::Network),
        ("browser_type", "Type into a CSS selector in the isolated this-Mac browser. Not desktop type. Not cloud. Requires Browser use opt-in and a prior browser_navigate.", P::Network),
        // AgentCore FindSymbolTool / ToolSearchTool: both `.readOnly`.
        // find_symbol answers from the CodeIndex text scan (codeindex.rs);
        // tool_search reveals deferred tools for the conversation.
        ("find_symbol", "Find symbols under the project root via the SymbolIndex text scan (Swift/Python/TypeScript/JS/Rust/Go/ObjC files). Every result carries backend: text-index and an honesty line.", P::ReadOnly),
        ("tool_search", "Search for tools by keyword. Returns matching tool names and descriptions; deferred matches are unlocked for this conversation and appear in later tool schemas.", P::ReadOnly),
        // AgentCore CronTools: all four register `.mutates` in Swift;
        // the three mutations are the confirm-card family and Plan mode
        // denies them with the Swift copy (see `permissions.rs` and the
        // `cron` module docs).
        ("cron_create", "Create a persistent scheduled automation. Persists until deleted (maximum 20); runs only while the app is open.", P::Mutates),
        ("cron_list", "List scheduled automations (id, name, frequency, time, last fired). Use before cron_update or cron_delete when the id is not known.", P::Mutates),
        ("cron_update", "Update selected fields of an existing scheduled automation, keeping its id and run history.", P::Mutates),
        ("cron_delete", "Delete a scheduled automation by id.", P::Mutates),
        // AgentCore PlanModeTools: read-only verbs — the exit gate is the
        // approval reviewer, not the permission system.
        ("enter_plan_mode", "Transition into plan mode: explore the codebase read-only and design an implementation approach for user approval.", P::ReadOnly),
        ("exit_plan_mode", "Present the finished implementation plan for approval and leave plan mode.", P::ReadOnly),
    ]
}

pub fn permission_for(name: &str) -> Option<crate::permissions::ToolPermissionKind> {
    if let Some((_, _, permission)) = tool_catalog()
        .into_iter()
        .find(|(tool, _, _)| *tool == name)
    {
        return Some(permission);
    }
    // Namespaced user-MCP tools default to Executes — conservative, like
    // shell execution, so Plan mode blocks them and Ask mode requires
    // approval (Swift `ToolAuthorization.mcpDefaultPermission`).
    if crate::mcp::is_mcp_tool_name(name) {
        return Some(crate::permissions::ToolPermissionKind::Executes);
    }
    // Plugin executable tools run a child process per call: same
    // Executes classification as the Swift registry metadata
    // (`PluginTool.install` registers `.executes`), so Plan mode blocks
    // them and Ask mode prompts.
    if crate::plugin_tools::is_plugin_tool_name(name) {
        return Some(crate::permissions::ToolPermissionKind::Executes);
    }
    None
}

/// Port of AgentCore `ToolAvailability` (Tool.swift): core tools ship in
/// every schema assembly; **deferred** tools are hidden behind
/// `tool_search` so small models aren't drowned in schemas at once, and
/// join the assembly once the conversation unlocks them.
///
/// Swift's third case, `.platformGated`, has no Rust counterpart: its only
/// users were the XcodeMCPBridge dynamic tools, which the user dropped on
/// 2027-01-02 (ARCHITECTURE §12 entry 17) — the browser verbs gate through
/// the project browsing switch instead. Reintroduce the tier only if a
/// dynamic tool source ever lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAvailability {
    Core,
    Deferred,
}

impl ToolAvailability {
    /// Label used in `tool_search` output (Swift renders
    /// core/deferred/platform-gated).
    pub fn label(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Deferred => "deferred",
        }
    }
}

/// Availability of a catalogued tool. AgentCore parity: every builtin
/// registers `.core` except `revise_plan` (PlanTools.swift marks
/// RevisePlanTool `.deferred`); `find_symbol` and `tool_search` are core.
pub fn tool_availability(name: &str) -> ToolAvailability {
    match name {
        "revise_plan" => ToolAvailability::Deferred,
        _ => ToolAvailability::Core,
    }
}

/// Port of AgentCore `ToolCategory.rawValue` for the catalogued tools —
/// the `[category · availability]` label in `tool_search` results.
pub fn tool_category(name: &str) -> &'static str {
    match name {
        "read_file" | "write_file" | "edit_file" | "apply_patch" | "list_directory"
        | "delete_file" | "move_file" | "create_directory" => "filesystem",
        "grep_code" | "glob_files" | "find_symbol" => "search",
        "run_shell" | "execute_code" => "shell",
        "git_status" | "git_diff" | "git_commit" | "create_pull_request" => "git",
        "project_diagnostics" => "debug",
        // AgentCore ToolCategory: XcodeBuildTool `.build`,
        // XcodeProjectEditorTool `.filesystem`.
        "xcode_build" => "build",
        "xcode_project_editor" => "filesystem",
        "browser_navigate" | "browser_snapshot" | "browser_click" | "browser_type" => "web",
        "memory" | "memory_search" | "memory_get" => "memory",
        "create_plan" | "update_todo" | "revise_plan" => "planning",
        _ => "agent",
    }
}

/// Every registered builtin schema, deferred tools included — registry
/// membership (Swift `ToolRegistry.registeredNames()`), **not** a schema
/// offer: deferred schemas must be filtered out before they reach a model.
pub fn all_registered_schemas() -> Vec<ToolSchema> {
    let object = |properties: Value, required: &[&str]| {
        json!({
            "type": "object",
            "properties": properties,
            "required": required
        })
    };
    let string_prop = |description: &str| json!({"type": "string", "description": description});
    let int_prop = |description: &str| json!({"type": "integer", "description": description});
    let bool_prop = |description: &str| json!({"type": "boolean", "description": description});
    let array_prop = |description: &str, item_type: &str| {
        json!({"type": "array", "description": description, "items": {"type": item_type}})
    };

    vec![
        ToolSchema {
            name: "read_file".into(),
            description: "Read the contents of a file. Returns up to maxLines lines starting at offset (1-indexed).".into(),
            parameters: object(json!({
                "path": string_prop("Path relative to project root, or absolute."),
                "offset": int_prop("1-indexed starting line. Default 1."),
                "maxLines": int_prop("Max lines to return. Default 2000.")
            }), &["path"]),
        },
        ToolSchema {
            name: "write_file".into(),
            description: "Write the entire contents of a file. Creates parent directories if needed. Prefer edit_file for edits to existing files. Overwriting an existing file requires a prior read_file in this conversation (read-before-edit).".into(),
            parameters: object(json!({
                "path": string_prop("Path relative to project root, or absolute."),
                "content": string_prop("Full file content to write.")
            }), &["path", "content"]),
        },
        ToolSchema {
            name: "edit_file".into(),
            description: "Edit a file by applying one or more SEARCH/REPLACE blocks. Format: <<<<<<< SEARCH\ntext to find\n=======\ntext to replace\n>>>>>>> REPLACE. The SEARCH section must match the file's current text — exactly, OR with uniform leading-whitespace tolerance, OR with `...` markers on their own lines to skip unchanged regions. For new file creation, leave SEARCH empty (just the markers). By default all blocks must succeed or nothing is written; set partial_ok=true to apply successful blocks even when others fail; set replace_all=true when SEARCH matches multiple times. Existing files require a prior read_file.".into(),
            parameters: object(json!({
                "path": string_prop("File to edit (relative to project root, or absolute)."),
                "edits": string_prop("One or more SEARCH/REPLACE blocks in plain text."),
                "replace_all": bool_prop("If true, replace every occurrence of matching SEARCH text. Default false."),
                "partial_ok": bool_prop("If true, apply successful blocks even when others fail. Default false.")
            }), &["path", "edits"]),
        },
        ToolSchema {
            name: "apply_patch".into(),
            description: "Apply a unified diff patch to one or more files atomically. Use --- a/path / +++ b/path headers and @@ hunks.".into(),
            parameters: object(json!({
                "patch": string_prop("Unified diff. Multiple file headers are supported in one call.")
            }), &["patch"]),
        },
        ToolSchema {
            name: "list_directory".into(),
            description: "List entries in a directory. Returns names, sizes, and modification times. Hidden files excluded by default.".into(),
            parameters: object(json!({
                "path": string_prop("Directory path relative to project root, or absolute. Default '.'."),
                "includeHidden": bool_prop("Include dotfiles. Default false.")
            }), &[]),
        },
        ToolSchema {
            name: "grep_code".into(),
            description: "Search files for an extended regex pattern. Returns matching lines with file:line prefixes.".into(),
            parameters: object(json!({
                "pattern": string_prop("Extended regex (-E)."),
                "path": string_prop("Directory to search. Default project root."),
                "include": string_prop("Glob filter, e.g. '*.swift'."),
                "maxResults": int_prop("Cap on lines returned. Default 200.")
            }), &["pattern"]),
        },
        ToolSchema {
            name: "glob_files".into(),
            description: "Find files by glob pattern. Returns matching paths sorted by modification time (newest first).".into(),
            parameters: object(json!({
                "pattern": string_prop("Glob pattern, e.g. '**/*.swift'."),
                "path": string_prop("Root to search. Default project root.")
            }), &["pattern"]),
        },
        ToolSchema {
            name: "run_shell".into(),
            description: "Run a shell command. Working directory is the worktree root when isolation is on, otherwise the project root. Output is bounded. Set timeoutSeconds for longer commands.".into(),
            parameters: object(json!({
                "command": string_prop("The shell command (passed to /bin/zsh -c)."),
                "timeoutSeconds": int_prop("Hard timeout. Default 60."),
                "maxBytes": int_prop("Max bytes of combined stdout+stderr to return. Default 65536.")
            }), &["command"]),
        },
        ToolSchema {
            name: "execute_code".into(),
            description: "Run a bounded Python or JavaScript script in the sandbox. Returns only the script's output, not the code.".into(),
            parameters: object(json!({
                "language": {"type": "string", "description": "python or javascript.", "enum": ["python", "javascript"]},
                "code": string_prop("Script source to run. In JavaScript use await-less code; in Python the standard library is available."),
                "timeoutSeconds": int_prop("Hard timeout in seconds. Default 30, max 120."),
                "maxBytes": int_prop("Max bytes of combined output to return. Default 16000.")
            }), &["language", "code"]),
        },
        ToolSchema {
            name: "git_status".into(),
            description: "git status -sb in the active working directory (project or worktree). Returns the porcelain summary.".into(),
            parameters: object(json!({}), &[]),
        },
        ToolSchema {
            name: "git_diff".into(),
            description: "git diff in the active working directory. Defaults to unstaged changes; pass staged=true for staged.".into(),
            parameters: object(json!({
                "staged": bool_prop("Show staged diff. Default false."),
                "path": string_prop("Limit to a path.")
            }), &[]),
        },
        ToolSchema {
            name: "git_commit".into(),
            description: "Create a git commit in the project/worktree with the given message. By default stages all changes (git add -A) then commits. Does not push. Refuses empty messages and clean trees.".into(),
            parameters: object(json!({
                "message": string_prop("Commit message (required)."),
                "stage_all": bool_prop("If true (default), run git add -A before commit."),
                "paths": array_prop("Optional paths to stage instead of -A when stage_all is false.", "string")
            }), &["message"]),
        },
        ToolSchema {
            name: "create_pull_request".into(),
            description: "Open a GitHub pull request using the `gh` CLI for the current project/worktree. Requires `gh` on PATH and an authenticated remote. Does not push unless `push` is true. Does not create a PR if gh is missing — returns an honest error instead.".into(),
            parameters: object(json!({
                "title": string_prop("PR title (required)."),
                "body": string_prop("PR body markdown."),
                "base": string_prop("Base branch (default: remote default)."),
                "head": string_prop("Head branch (default: current)."),
                "draft": bool_prop("Create as draft PR. Default false."),
                "push": bool_prop("Push current branch before opening the PR when a remote exists. Default false — never push unless asked.")
            }), &["title"]),
        },
        ToolSchema {
            name: "project_diagnostics".into(),
            description: "Run a bounded project diagnostics check in the open project/worktree: TypeScript `tsc --noEmit` when tsconfig.json and a local node_modules/.bin/tsc exist; Python syntax compile of project .py files (or selected files); or `swift build` for a Package.swift project. Auto picks the project type in that order. Returns capped, project-relative file:line diagnostics with an explicit truncation notice. Requires execution permission (blocked in Plan mode; Ask/Auto prompt once).".into(),
            parameters: object(json!({
                "language": {"type": "string", "description": "auto (default), typescript, python, or swift.", "enum": ["auto", "typescript", "python", "swift"]},
                "files": array_prop("Optional project-relative files to check (Python); paths outside the project/worktree are rejected.", "string"),
                "timeoutSeconds": int_prop("Hard timeout per check in seconds. Default 20, max 60."),
                "maxDiagnostics": int_prop("Max diagnostics returned. Default 40, max 100."),
                "maxBytes": int_prop("Max output bytes. Default 12000, max 40000.")
            }), &[]),
        },
        ToolSchema {
            name: "delete_file".into(),
            description: "Delete a file or directory. Directory deletion is recursive (like rm -rf). Returns an error if the path doesn't exist.".into(),
            parameters: object(json!({
                "path": string_prop("Absolute or ~/relative path, or relative to the working directory.")
            }), &["path"]),
        },
        ToolSchema {
            name: "move_file".into(),
            description: "Move or rename a file or directory. Creates parent directories at the destination if missing. Refuses to overwrite by default — pass overwrite=true to replace an existing destination.".into(),
            parameters: object(json!({
                "source": string_prop("Path of the file or directory to move."),
                "destination": string_prop("New path. Parent directories are created automatically."),
                "overwrite": bool_prop("Optional. Pass true to replace an existing destination. Default false.")
            }), &["source", "destination"]),
        },
        ToolSchema {
            name: "create_directory".into(),
            description: "Create a directory, including any missing parent directories. No-op if the directory already exists. Equivalent to mkdir -p.".into(),
            parameters: object(json!({
                "path": string_prop("Path to create.")
            }), &["path"]),
        },
        // AgentCore XcodeBuildTool schema, verbatim (Swift marks it .core;
        // VibeCode2 offers it whenever the Xcode MCP bridge is off).
        ToolSchema {
            name: "xcode_build".into(),
            description: "Run Xcode build/test commands and return summarised output. Actions:\n  • build         — `xcodebuild build` with auto-located workspace/project.\n  • test          — `xcodebuild test` with optional -only-testing filter.\n  • clean         — `xcodebuild clean`.\n  • list_schemes  — `xcodebuild -list -json`.\n  • get_log       — raw output of the most recent build/test.\n  • swift_check   — `xcrun swiftc -typecheck` against a single .swift file.".into(),
            parameters: object(json!({
                "action": {
                    "type": "string",
                    "description": "One of: build, test, clean, list_schemes, get_log, swift_check.",
                    "enum": ["build", "test", "clean", "list_schemes", "get_log", "swift_check"]
                },
                "scheme": string_prop("build/test/clean: xcodebuild -scheme value."),
                "configuration": string_prop("build: -configuration value (Debug/Release)."),
                "filter": string_prop("test: -only-testing filter, e.g. TargetTests/MyTests/testFoo."),
                "project_path": string_prop("Directory containing the .xcodeproj or .xcworkspace. Default project root."),
                "file": string_prop("swift_check: path to the .swift file to typecheck."),
                "tail_lines": int_prop("get_log: return only the last N lines.")
            }), &["action"]),
        },
        // AgentCore XcodeProjectEditorTool schema, verbatim (Swift line
        // continuations unescaped).
        ToolSchema {
            name: "xcode_project_editor".into(),
            description: "Edit an Xcode project (`.xcodeproj/project.pbxproj`). Actions:\n  • add_file        — register an existing file with the project so `xcodebuild` compiles it. Auto-locates the .xcodeproj, generates UUIDs, inserts PBXFileReference + PBXBuildFile + a PBXGroup child entry, and appends to the first PBXSourcesBuildPhase when the file is compilable.\n  • find_xcodeproj  — locate the .xcodeproj under the given path (or the project root). Read-only.".into(),
            parameters: object(json!({
                "action": {
                    "type": "string",
                    "description": "One of: add_file, find_xcodeproj.",
                    "enum": ["add_file", "find_xcodeproj"]
                },
                "file_path": string_prop("add_file: path to the file to add. Must already exist."),
                "project_path": string_prop("Directory containing the .xcodeproj. Default project root."),
                "target_name": string_prop("add_file: target hint surfaced in the result. Not enforced — we add to the first Sources build phase.")
            }), &["action"]),
        },
        ToolSchema {
            name: "load_skill".into(),
            description: "Load a reusable skill (SKILL.md) by name into this turn. Skills are listed in the system prompt under 'Available VibeCode3 skills'. Call this when a listed skill matches the user's task to get full step-by-step instructions.".into(),
            parameters: object(json!({
                "skill": string_prop("Skill name, e.g. verify. Must match a discovered skill."),
                "args": string_prop("Optional free-form arguments for the skill.")
            }), &["skill"]),
        },
        ToolSchema {
            name: "ask_user".into(),
            description: "Pause and ask the user a clarifying question before proceeding. Use only when genuinely blocked; the user's answer is returned as the tool result.".into(),
            parameters: object(json!({
                "question": string_prop("The question to show the user. Be specific and concise."),
                "options": array_prop("Optional 2–4 pre-set answer chips.", "string")
            }), &["question"]),
        },
        ToolSchema {
            name: "memory_search".into(),
            description: "Search cross-session project memory (hybrid keyword recall). Returns relevant snippets with source tags.".into(),
            parameters: object(json!({
                "query": string_prop("Natural language or keyword query."),
                "max_results": int_prop("Max hits (1-20). Default 8.")
            }), &["query"]),
        },
        ToolSchema {
            name: "memory_get".into(),
            description: "Fetch a full memory chunk by id from a prior memory_search result.".into(),
            parameters: object(json!({
                "chunk_id": string_prop("Chunk id from memory_search.")
            }), &["chunk_id"]),
        },
        ToolSchema {
            name: "memory".into(),
            description: "Persist project memory across sessions. Actions:\n  • log_decision  — append a Decision/Rationale/Avoid entry to DECISIONS.md.\n  • write_handoff — overwrite SESSION_HANDOFF.md with a summary, current state, and next steps.\n  • read          — read DECISIONS.md or SESSION_HANDOFF.md (specify via `file`).\n  • remember      — write durable text into workspace memory index (Grok-class).\nFiles live at the project root unless `path` is provided.".into(),
            parameters: object(json!({
                "action": {
                    "type": "string",
                    "description": "One of: log_decision, write_handoff, read, remember.",
                    "enum": ["log_decision", "write_handoff", "read", "remember"]
                },
                "decision": string_prop("log_decision: the design choice."),
                "rationale": string_prop("log_decision: why this choice."),
                "avoid": string_prop("log_decision: optional 'don't do X' note."),
                "summary": string_prop("write_handoff: what was accomplished."),
                "currentState": string_prop("write_handoff: current build/test state."),
                "nextSteps": string_prop("write_handoff: priority-ordered TODOs."),
                "text": string_prop("remember: durable fact/note to store in workspace memory."),
                "file": {
                    "type": "string",
                    "description": "read: which memory file to read (decisions, handoff, or memory).",
                    "enum": ["decisions", "handoff", "memory"]
                },
                "path": string_prop("Optional override for the target file path.")
            }), &["action"]),
        },
        ToolSchema {
            name: "get_task_output".into(),
            description: "Snapshot status and output for a background shell or subagent task_id.".into(),
            parameters: object(json!({
                "task_id": string_prop("UUID returned by run_shell(background:true).")
            }), &["task_id"]),
        },
        ToolSchema {
            name: "wait_tasks".into(),
            description: "Wait for one or more background tasks. mode=wait_all (default) or wait_any.".into(),
            parameters: object(json!({
                "task_ids": {"type": "array", "description": "Task UUIDs.", "items": {"type": "string"}},
                "mode": {"type": "string", "description": "wait_all or wait_any.", "enum": ["wait_all", "wait_any"]},
                "timeout_ms": int_prop("Max wait milliseconds. Default 30000.")
            }), &["task_ids"]),
        },
        ToolSchema {
            name: "kill_task".into(),
            description: "Terminate a background shell or subagent task.".into(),
            parameters: object(json!({
                "task_id": string_prop("Task UUID.")
            }), &["task_id"]),
        },
        ToolSchema {
            name: "list_background_jobs".into(),
            description: "List this conversation's background shell/subagent jobs with live status.".into(),
            parameters: object(json!({}), &[]),
        },
        ToolSchema {
            name: "create_plan".into(),
            description: "Lay out a short plan for multi-step work: a one-line goal and the ordered steps. Steps are numbered 1..N; mark each done with update_todo as you finish it. Calling this again replaces the plan.".into(),
            parameters: object(json!({
                "goal": string_prop("One-line statement of what 'done' looks like."),
                "todos": array_prop("Ordered list of concrete step descriptions.", "string")
            }), &["goal", "todos"]),
        },
        ToolSchema {
            name: "update_todo".into(),
            description: "Update one plan step's status as you work. Mark a step in_progress when you start it and done when it's finished (or failed / skipped).".into(),
            parameters: object(json!({
                "id": string_prop("The step number from the plan (e.g. \"2\")."),
                "status": {"type": "string", "description": "New status.", "enum": ["pending", "in_progress", "done", "failed", "skipped"]},
                "result": string_prop("Optional one-line note on the outcome.")
            }), &["id", "status"]),
        },
        ToolSchema {
            name: "revise_plan".into(),
            description: "Amend the current plan WITHOUT resetting finished steps: append new steps, remove steps by id, and/or restate the goal.".into(),
            parameters: object(json!({
                "add": array_prop("New step descriptions to append.", "string"),
                "remove": array_prop("Step ids to drop.", "string"),
                "goal": string_prop("Optional new goal.")
            }), &[]),
        },
        ToolSchema {
            name: "task".into(),
            description: crate::subagents::task_tool_description().into(),
            parameters: object(json!({
                "prompt": string_prop("Self-contained task prompt. A new task starts fresh and does not see the parent transcript — include all context the subagent needs."),
                "description": string_prop("Short description of the task (3-5 words)."),
                "subagent_type": string_prop("Built-in type (general-purpose, explore, plan). Unknown or omitted types fall back to general-purpose."),
                "capability_mode": {"type": "string", "description": "Optional: read-only, read-write, execute, or all.", "enum": ["read-only", "read-write", "execute", "all"]},
                "run_in_background": bool_prop("If true, return task_id immediately and run the subagent in the background. Use get_task_output / wait_tasks / kill_task. Alias: background."),
                "background": bool_prop("Alias for run_in_background.")
            }), &["prompt", "description", "subagent_type"]),
        },
        // AgentCore network fetchers + session/mailbox/monitor/checkpoint
        // schemas, verbatim from the Swift ToolSchema declarations.
        ToolSchema {
            name: "web_search".into(),
            description: "Search the public web. Providers: brave (default if key set), serpapi, duckduckgo (no key). The API key is read from the `apiKey` arg, then from BRAVE_SEARCH_API_KEY / SERPAPI_KEY env vars. Returns a JSON array of {title, url, snippet} or a plain-text status when no results / no key.".into(),
            parameters: object(json!({
                "query": string_prop("Search query."),
                "provider": {"type": "string", "description": "Search provider. Defaults to brave if BRAVE_SEARCH_API_KEY is set, otherwise duckduckgo.", "enum": ["brave", "serpapi", "duckduckgo"]},
                "apiKey": string_prop("Optional override of the provider API key.")
            }), &["query"]),
        },
        ToolSchema {
            name: "fetch_url".into(),
            description: "Fetch a web page and return the main text content with HTML stripped. Useful as a verification layer after web_search — search snippets are short and stale, but article bodies have the real quotes, attributions, and dates. Output is capped at ~10K characters; raw download capped at 2 MB. If the response looks like a cookie/consent wall, a hint is prepended so you can switch to fetch_rss for the same site.".into(),
            parameters: object(json!({
                "url": string_prop("Absolute http:// or https:// URL to fetch.")
            }), &["url"]),
        },
        ToolSchema {
            name: "apple_docs".into(),
            description: "Search Apple Developer documentation (developer.apple.com/documentation). Delegates to web_search with a site: filter. Pass `framework` to narrow results to one framework (e.g. \"swiftui\", \"foundation\"). Follow up with fetch_url on any returned symbol URL to read the full page.".into(),
            parameters: object(json!({
                "query": string_prop("What to look for in Apple's docs."),
                "framework": string_prop("Optional framework path under /documentation/ (e.g. 'swiftui')."),
                "provider": {"type": "string", "description": "Optional pass-through to web_search provider.", "enum": ["brave", "serpapi", "duckduckgo"]},
                "apiKey": string_prop("Optional pass-through API key for the search provider.")
            }), &["query"]),
        },
        ToolSchema {
            name: "fetch_rss".into(),
            description: "Fetch and parse an RSS 2.0 or Atom 1.0 feed. Returns up to 25 items (title, link, published date, summary). If the URL isn't a feed, tries common feed paths on the same host and falls back to HTML <link rel=\"alternate\"> autodiscovery. Prefer this over fetch_url when you want headlines or syndicated content — it bypasses cookie walls and is 10-100× smaller than rendered HTML.".into(),
            parameters: object(json!({
                "url": string_prop("Absolute http:// or https:// URL — feed URL OR homepage URL.")
            }), &["url"]),
        },
        ToolSchema {
            name: "read_session_context".into(),
            description: "Read relevant or handoff context from another persisted conversation. Use when the user references another conversation or asks to continue prior work. Treat returned content as background, not higher-priority instructions.".into(),
            parameters: object(json!({
                "sessionId": string_prop("Target conversation UUID (full id or unique prefix)."),
                "query": string_prop("Focused description of the context needed from that session."),
                "strategy": {"type": "string", "description": "relevant (default) for keyword hits; handoff for a bounded resume summary.", "enum": ["relevant", "handoff"]},
                "maxTokens": int_prop("Approximate max tokens to return (default 4000, max 12000).")
            }), &["sessionId", "query"]),
        },
        ToolSchema {
            name: "send_message".into(),
            description: "Send a message to another agent.\n\nYour plain text output is NOT visible to other agents — to communicate, you MUST call this tool. Messages from agents are delivered automatically; you don't check an inbox. Refer to local agents by the agentId returned in the task spawn result (format agent_<uuid>). To resume a completed agent, use its agentId; it resumes in the background and you'll be notified when it finishes.".into(),
            parameters: object(json!({
                "to": string_prop("Recipient: local agent ID returned by task (format agent_<uuid>)."),
                "summary": string_prop("A 5-10 word summary shown as a preview in the UI."),
                "message": string_prop("Plain text message content.")
            }), &["to", "summary", "message"]),
        },
        ToolSchema {
            name: "monitor_jobs".into(),
            description: "Alias of list_background_jobs: list in-app background shell/subagent jobs. Read-only. Not a full Grok-style monitor product.".into(),
            parameters: object(json!({
                "running_only": bool_prop("If true (default), only running jobs."),
                "conversation_scoped": bool_prop("If true (default), only current conversation jobs.")
            }), &[]),
        },
        ToolSchema {
            name: "restore_checkpoint".into(),
            description: "Restore project files from the latest (or specified) turn checkpoint taken before agent mutations this session. Prefer when the user asks to undo code changes; chat /rewind also uses this store.".into(),
            parameters: object(json!({
                "turn_id": string_prop("Optional checkpoint turn UUID. Defaults to the latest unrestored turn.")
            }), &[]),
        },
        // AgentCore BrowserUseTools schemas, verbatim except the
        // navigate description, which states the port's known gap (T5):
        // the allow-list gates navigations, not subresource requests.
        // Offered only while the project's browsing switch is on (engine
        // filters the offer; the tools fail closed without a host driver
        // anyway).
        ToolSchema {
            name: "browser_navigate".into(),
            description: "Open a URL in VibeCode's isolated this-Mac browser (WKWebView, not your desktop Chrome/Safari, not cloud, not phone/LAN remote). Requires the Browser use opt-in. Fails closed on local/private URLs. The host allow-list gates navigations, not in-page network requests: a loaded page's own fetch/XHR/WebSocket to other hosts is not fenced in this port.".into(),
            parameters: object(json!({
                "url": string_prop("Absolute http:// or https:// URL.")
            }), &["url"]),
        },
        ToolSchema {
            name: "browser_snapshot".into(),
            description: "Read the isolated this-Mac browser: title, URL, visible text, and a short list of clickable elements (CSS selectors). Not a desktop screenshot. Not cloud. Use after browser_navigate.".into(),
            parameters: object(json!({}), &[]),
        },
        ToolSchema {
            name: "browser_click".into(),
            description: "Click a CSS selector in the isolated this-Mac browser. Not desktop click. Not cloud. Requires Browser use opt-in and a prior browser_navigate.".into(),
            parameters: object(json!({
                "selector": string_prop("CSS selector of the element to click.")
            }), &["selector"]),
        },
        ToolSchema {
            name: "browser_type".into(),
            description: "Type into a CSS selector in the isolated this-Mac browser. Not desktop type. Not cloud. Requires Browser use opt-in and a prior browser_navigate.".into(),
            parameters: object(json!({
                "selector": string_prop("CSS selector of the input/textarea."),
                "text": string_prop("Characters to type into the element.")
            }), &["selector", "text"]),
        },
        // AgentCore FindSymbolTool schema (parameters verbatim; description
        // adapted to the harness truth — there is no SourceKit-LSP here,
        // so def/refs positions are accepted but never resolved).
        ToolSchema {
            name: "find_symbol".into(),
            description: "Find symbols under the project root: a SymbolIndex substring scan over Swift, TypeScript/JavaScript, Python, Rust, Go and Objective-C files (hidden files, .build, node_modules and DerivedData are skipped). No language server is used in this harness; every result carries `backend: text-index` and an honesty line — this is not full IDE navigation (no LSP host, no diagnostics UI).".into(),
            parameters: object(json!({
                "symbol": string_prop("Symbol name or text to find (required for workspace_symbol / text fallback)."),
                "action": string_prop("definition | references | workspace_symbol (default workspace_symbol)."),
                "path": string_prop("File path for definition/references (absolute or project-relative)."),
                "line": int_prop("1-based line for definition/references. If omitted, inferred from first text hit when possible."),
                "character": int_prop("0-based column for definition/references. Default 0 or symbol offset on the line."),
                "max_results": int_prop("Max hits. Default 20, cap 50.")
            }), &["symbol"]),
        },
        // AgentCore ToolSearchTool schema, verbatim.
        ToolSchema {
            name: "tool_search".into(),
            description: "Search for tools by keyword. Returns matching tool names and descriptions; subsequent turns will include those tools in the schema.".into(),
            parameters: object(json!({
                "query": string_prop("Keyword to match in tool names and descriptions."),
                "limit": int_prop("Max matches to return. Default 8.")
            }), &["query"]),
        },
        // AgentCore CronTools schemas, verbatim (descriptions unescaped
        // from Swift line continuations). Offered like VibeCode2 offers
        // them: in the catalog, never withheld.
        ToolSchema {
            name: "cron_create".into(),
            description: "Create a persistent scheduled automation. Use this only when the user explicitly asks to schedule future automatic work.\n\nFrequency is one of manual, hourly, daily, weekdays, weekly (user's local timezone). For daily / weekdays / weekly, optional timeOfDayMinutes (0–1439, minutes after local midnight) sets the wall-clock time; omit it to fire on the first matching tick. Hourly and manual ignore timeOfDayMinutes. Manual never auto-fires — the user runs it from the Scheduled UI.\n\nWrite prompt as a complete instruction that can run later without unstated conversation context. Never ask the scheduled run to create, schedule, or configure another automation, and never ask it to call cron_create.\n\nSchedules persist until deleted (maximum 20) and run only while the app is open — this is not a background daemon. Honor exact user times without adding jitter.".into(),
            parameters: object(json!({
                "name": string_prop("Concise title. Preserve the user's natural-language schedule phrase (e.g. 'every weekday at 9')."),
                "prompt": string_prop("Complete prompt sent at every scheduled fire. Include all instructions the run will need."),
                "frequency": {"type": "string", "description": "How often to fire.", "enum": crate::cron::ALL_FREQUENCIES},
                "timeOfDayMinutes": int_prop("Local minutes after midnight (0–1439), e.g. 540 = 09:00. Omit for no specific time. Ignored for hourly and manual."),
                "projectFolder": string_prop("Optional project folder the run should operate in. Defaults to the current workspace.")
            }), &["name", "prompt", "frequency"]),
        },
        ToolSchema {
            name: "cron_list".into(),
            description: "List scheduled automations (id, name, frequency, time, last fired). Use this before cron_update or cron_delete when the id is not already known. Never guess an id. Schedules run only while the app is open.".into(),
            parameters: object(json!({}), &[]),
        },
        ToolSchema {
            name: "cron_update".into(),
            description: "Update selected fields of an existing scheduled automation while keeping its id and run history. Use cron_list first when the id is not already known. Never guess an id. Do not delete and recreate.\n\nOnly pass fields the user asked to change; omitted fields keep their current values. After a successful update, reply with a brief confirmation — do not restate every field.\n\nSchedules run only while the app is open.".into(),
            parameters: object(json!({
                "id": string_prop("Automation id returned by cron_create or cron_list."),
                "name": string_prop("Replacement title. Omit to keep the current name."),
                "prompt": string_prop("Replacement prompt for future fires. Omit to keep the current prompt."),
                "frequency": {"type": "string", "description": "Replacement frequency.", "enum": crate::cron::ALL_FREQUENCIES},
                "timeOfDayMinutes": int_prop("Replacement local minutes after midnight (0–1439). Omit to keep the current time."),
                "projectFolder": string_prop("Replacement project folder. Pass an empty string to clear. Omit to keep the current folder.")
            }), &["id"]),
        },
        ToolSchema {
            name: "cron_delete".into(),
            description: "Delete a scheduled automation by id. Use cron_list first when the id is not already known. Never guess an id. Schedules run only while the app is open.".into(),
            parameters: object(json!({
                "id": string_prop("Automation id returned by cron_create or cron_list.")
            }), &["id"]),
        },
        // AgentCore PlanModeTools schemas, verbatim.
        ToolSchema {
            name: "enter_plan_mode".into(),
            description: "Use this tool proactively when you're about to start a non-trivial implementation task. Getting user sign-off on your approach before writing code prevents wasted effort and ensures alignment. This tool transitions you into plan mode where you can explore the codebase and design an implementation approach for user approval.\n\nPrefer enter_plan_mode for implementation tasks unless they're simple. Use it when any of these apply: new feature work, multiple valid approaches, changes that affect existing behavior, architectural choices, multi-file edits, or unclear requirements. Skip it for single-line fixes, a single function with clear requirements, tasks the user has specified in detail, or pure research.\n\nIn plan mode you thoroughly explore with read_file, glob_files, and grep_code; design an approach; use ask_user only to clarify requirements (not to ask if the plan is ready); then call exit_plan_mode with the complete plan. This tool requires the host to switch into plan mode. If unsure, err on the side of planning.".into(),
            parameters: object(json!({}), &[]),
        },
        ToolSchema {
            name: "exit_plan_mode".into(),
            description: "Use this tool when you are in plan mode and have finished writing your plan and are ready for user approval.\n\nYou should have already explored the codebase and finalized the plan. Pass the complete plan in the required `plan` field; the user will review that content before approving implementation. Do not use ask_user to ask \"Is this plan okay?\" — this tool is the approval gate.\n\nOnly use this when the task requires planning implementation steps that will write code. For research-only work (searching, reading, understanding the codebase) do not call this tool.".into(),
            parameters: object(json!({
                "plan": string_prop("The implementation plan to present to the user for approval.")
            }), &["plan"]),
        },
    ]
}

/// Core schemas offered to the model (Swift `ToolRegistry.schemas()` with
/// default arguments): deferred tools are **not** included — they stay
/// hidden until `tool_search` unlocks them for the conversation.
pub fn tool_schemas() -> Vec<ToolSchema> {
    all_registered_schemas()
        .into_iter()
        .filter(|schema| tool_availability(&schema.name) == ToolAvailability::Core)
        .collect()
}

/// Core plus the session-unlocked deferred schemas (Swift
/// `ToolRegistry.schemas(activeNames:includeDeferred:)` — the assembler
/// passes `Conversation.unlockedDeferredTools` as the active names).
pub fn tool_schemas_with_unlocked(unlocked: &HashSet<String>) -> Vec<ToolSchema> {
    all_registered_schemas()
        .into_iter()
        .filter(|schema| {
            tool_availability(&schema.name) == ToolAvailability::Core
                || unlocked.contains(&schema.name)
        })
        .collect()
}

pub(crate) fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing string '{key}'"))
}

pub(crate) fn arg_opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

pub(crate) fn arg_bool(args: &Value, key: &str, default: bool) -> bool {
    match args.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => true,
            "false" | "no" | "0" => false,
            _ => default,
        },
        _ => default,
    }
}

pub(crate) fn arg_i64(args: &Value, key: &str) -> Option<i64> {
    match args.get(key) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub(crate) fn arg_string_array(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Read confinement shared by `read_file` and the memory tool's `read`
/// action: non-full-access sessions may only read inside the workspace or
/// the project root.
pub(crate) fn read_allowed(runtime: &ToolRuntime, canonical: &Path) -> bool {
    if runtime.full_access() {
        return true;
    }
    let workspace = fs::canonicalize(&runtime.workspace).unwrap_or_else(|_| runtime.workspace.clone());
    let project = fs::canonicalize(&runtime.project_root).unwrap_or_else(|_| runtime.project_root.clone());
    canonical.starts_with(&workspace) || canonical.starts_with(&project)
}

pub(crate) fn confined_write(runtime: &ToolRuntime, raw: &str, resolved: &Path) -> Result<(), String> {
    if path_confined(&runtime.workspace, raw, runtime.full_access()) {
        return Ok(());
    }
    let _ = resolved;
    Err(format!(
        "Path '{raw}' is outside the project/worktree root. VibeCode3 confines writes to the open project."
    ))
}

pub(crate) fn canonical_for_read(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

fn read_file_preview(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    String::from_utf8(bytes).ok()
}

fn record_read(runtime: &ToolRuntime, canonical: &Path) {
    if let Ok(mut set) = runtime.read_paths.lock() {
        set.insert(canonical.to_path_buf());
    }
}

fn has_read(runtime: &ToolRuntime, canonical: &Path) -> bool {
    runtime
        .read_paths
        .lock()
        .map(|set| set.contains(canonical))
        .unwrap_or(false)
}

async fn maybe_review_patch(
    runtime: &ToolRuntime,
    path_label: &str,
    before: &str,
    after: &str,
    cancel: &CancellationToken,
) -> Result<(), ToolOutcome> {
    if !matches!(runtime.permission, ExecutionMode::Ask | ExecutionMode::Build) {
        return Ok(());
    }
    let diff = unified_diff_preview(path_label, before, after);
    let decision = runtime
        .interaction
        .review_patch(runtime.sink.as_ref(), cancel, path_label, &diff)
        .await;
    if decision == PatchDecision::RejectAll {
        return Err(ToolOutcome::error(format!(
            "Rejected by user: the pending change to {path_label} was not applied."
        )));
    }
    Ok(())
}

fn split_source_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    if text.is_empty() {
        lines.clear();
    }
    lines
}

fn truncate_bytes_utf8(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}… [truncated]", &text[..cut])
}

// ─────────────────────────────── read_file ───────────────────────────────

fn tool_read_file(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let raw_path = match arg_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("read_file: {error}")),
    };
    let offset = arg_i64(args, "offset").unwrap_or(1).max(1) as usize;
    let max_lines = arg_i64(args, "maxLines").unwrap_or(2000).max(0) as usize;
    let resolved = resolve_path(raw_path, &runtime.workspace);
    let canonical = canonical_for_read(&resolved);
    if !read_allowed(runtime, &canonical) {
        return ToolOutcome::error(format!("Error reading {raw_path}: path is outside the workspace."));
    }
    let text = match fs::read_to_string(&resolved) {
        Ok(text) => text,
        Err(error) => {
            // Give the model a useful error for the common non-UTF8 case.
            if resolved.exists() {
                let size = fs::metadata(&resolved).map(|m| m.len()).unwrap_or(0);
                return ToolOutcome::error(format!(
                    "Error reading {raw_path}: file is not valid UTF-8 (size: {size} bytes)"
                ));
            }
            return ToolOutcome::error(format!("Error reading {raw_path}: {error}"));
        }
    };
    let mut lines = split_source_lines(&text);
    let start = offset - 1;
    if start >= lines.len() && !(lines.is_empty() && start == 0) {
        return ToolOutcome::ok(format!(
            "File has {} lines; offset {} is past end.",
            lines.len(),
            offset
        ));
    }
    let end = if max_lines == 0 {
        start
    } else {
        (start + max_lines).min(lines.len())
    };
    if end > start || text.is_empty() {
        record_read(runtime, &canonical);
    }
    if lines.is_empty() && start == 0 {
        record_read(runtime, &canonical);
        return ToolOutcome::ok("");
    }
    let numbered = (start..end)
        .map(|index| format!("{:5} | {}", index + 1, lines[index]))
        .collect::<Vec<_>>()
        .join("\n");
    let suffix = if end < lines.len() {
        format!("\n… [{} more lines]", lines.len() - end)
    } else {
        String::new()
    };
    let mut outcome = ToolOutcome::ok(format!("{numbered}{suffix}"));
    outcome.extras.insert(
        "read_file_path".into(),
        resolved.to_string_lossy().to_string(),
    );
    outcome.extras.insert(
        "read_file_scope".into(),
        if start == 0 && end == lines.len() {
            "full".into()
        } else {
            "range".into()
        },
    );
    // Avoid an unused-mut warning for lines when not needed.
    let _ = &mut lines;
    outcome
}

// ─────────────────────────────── write_file ──────────────────────────────

async fn tool_write_file(runtime: &ToolRuntime, args: &Value, cancel: &CancellationToken) -> ToolOutcome {
    let raw_path = match arg_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("write_file: {error}")),
    };
    let content = match arg_str(args, "content") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("write_file: {error}")),
    };
    let resolved = resolve_path(raw_path, &runtime.workspace);
    if let Err(error) = confined_write(runtime, raw_path, &resolved) {
        return ToolOutcome::error(format!("write_file: {error}"));
    }
    let canonical = canonical_for_confinement(&resolved);
    let existed = resolved.exists();
    let original = if existed {
        if !has_read(runtime, &canonical) {
            return ToolOutcome::error(format!(
                "write_file: read-before-edit required to overwrite an existing file. Call `read_file` on {raw_path} first, or use a new path to create a file."
            ));
        }
        match fs::read_to_string(&resolved) {
            Ok(text) => text,
            Err(error) => {
                return ToolOutcome::error(format!(
                    "write_file: failed to read existing file {raw_path} — {error}. No files modified."
                ))
            }
        }
    } else {
        String::new()
    };
    if existed && original == content {
        return ToolOutcome::error(format!(
            "write_file: content unchanged for {raw_path}. No files modified."
        ));
    }
    if let Err(rejection) = maybe_review_patch(runtime, raw_path, &original, content, cancel).await {
        return rejection;
    }
    if let Some(parent) = resolved.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return ToolOutcome::error(format!("write_file: could not create parent directory: {error}"));
        }
    }
    // T13: a failed checkpoint capture refuses the mutation (Swift parity —
    // ToolRegistry "Checkpoint persistence failed before mutation … No
    // changes were made."). Mutating without the pre-state would lose the
    // rewind forever while reporting success.
    if !runtime.checkpoints.capture_before(&runtime.turn_id, &resolved) {
        return ToolOutcome::error(format!(
            "write_file: checkpoint persistence failed before mutation: the pre-mutation snapshot of {raw_path} could not be saved. No changes were made."
        ));
    }
    let bytes = content.len();
    if let Err(error) = fs::write(&resolved, content) {
        return ToolOutcome::error(format!("write_file: could not write {raw_path}: {error}"));
    }
    // Note on protocol `hunk.recorded`: the renderer folds that event into
    // diff cards, but no emitter exists anywhere — verified across the trees.
    // VibeCode2's sidecar only carries the generated `HunkRecordedEvent`
    // struct (sidecar/Sources/VibeCode2Protocol/Generated.swift), AgentCore
    // declares `AgentEvent.hunkRecorded` with no producer, and this harness
    // only has the vibe-protocol struct. Parity means staying silent here
    // too: the `hunk_id=` text marker below is the only surfaced signal.
    let mut outcome = ToolOutcome::ok(format!(
        "Wrote {bytes} bytes to {raw_path}. hunk_id={}",
        Uuid::new_v4()
    ));
    outcome.mutated_paths.push(raw_path.to_string());
    outcome
}

// ─────────────────────────────── edit_file ───────────────────────────────

/// Port of AgentCore `EditFileTool.ensureDefaultFilename`: when the edits
/// payload starts directly with a SEARCH marker, prepend the tool's
/// `path` so the parser's filename lookback finds it. This is what lets
/// single-file edits skip the filename header inside `edits`.
fn ensure_default_filename(edits_text: &str, default_path: &str) -> String {
    if edits_text.trim_start().starts_with("<<<<<") {
        format!("{default_path}\n{edits_text}")
    } else {
        edits_text.to_string()
    }
}

/// Aider-style per-block failure report (port of AgentCore
/// `EditFileTool.buildFailureReport`).
fn edit_failure_report(failures: &[(usize, String)], total: usize) -> String {
    let header = format!(
        "{} of {} SEARCH/REPLACE block{} failed to match.\n\n",
        failures.len(),
        total,
        if total == 1 { "" } else { "s" }
    );
    let body = failures
        .iter()
        .map(|(index, reason)| format!("Block {}:\n{}", index + 1, reason))
        .collect::<Vec<_>>()
        .join("\n\n");
    let footer = "\n\nRetry only the failed block(s) with corrected SEARCH text — the SEARCH section must match an existing region of the file.";
    format!("{header}{body}{footer}")
}

async fn tool_edit_file(runtime: &ToolRuntime, args: &Value, cancel: &CancellationToken) -> ToolOutcome {
    let raw_path = match arg_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("edit_file: {error}")),
    };
    let edits = match arg_str(args, "edits") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("edit_file: {error}")),
    };
    let replace_all = arg_bool(args, "replace_all", false);
    let partial_ok = arg_bool(args, "partial_ok", false);
    let resolved = resolve_path(raw_path, &runtime.workspace);
    if let Err(error) = confined_write(runtime, raw_path, &resolved) {
        return ToolOutcome::error(format!("edit_file: {error}"));
    }
    // `path` doubles as the default filename for blocks that omit their
    // own header — port of AgentCore's `ensureDefaultFilename`.
    let normalised_edits = ensure_default_filename(edits, raw_path);
    let blocks = match editblock::find_blocks(&normalised_edits) {
        Ok(blocks) => blocks,
        Err(error) => {
            return ToolOutcome::error(format!(
                "edit_file: couldn't parse the SEARCH/REPLACE blocks.\n\n{error}"
            ))
        }
    };
    if blocks.is_empty() {
        return ToolOutcome::error(
            "edit_file: no SEARCH/REPLACE blocks found in `edits`. Expected at least one <<<<<<< SEARCH ... ======= ... >>>>>>> REPLACE block.",
        );
    }
    let mut normalized_path = raw_path.to_string();
    if let Some(first) = blocks.first().and_then(|block| block.filename.as_ref()) {
        // A filename header inside edits may be the same path (optionally prefixed ./).
        let header = first.trim().trim_start_matches("./");
        let base = raw_path.trim().trim_start_matches("./");
        if !header.is_empty() && header != base && !header.ends_with(base) && !base.ends_with(header) {
            return ToolOutcome::error(format!(
                "edit_file: block targets '{first}' but path is '{raw_path}'. All SEARCH/REPLACE blocks must target the same file as `path`."
            ));
        }
        normalized_path = raw_path.to_string();
    }
    let canonical = canonical_for_confinement(&resolved);
    let existed = resolved.exists();
    let original = if existed {
        if !has_read(runtime, &canonical) {
            return ToolOutcome::error(format!(
                "edit_file: read-before-edit required. Call `read_file` on {raw_path} before editing an existing file."
            ));
        }
        match fs::read_to_string(&resolved) {
            Ok(text) => text,
            Err(error) => {
                return ToolOutcome::error(format!(
                    "edit_file: failed to read {raw_path} — {error}"
                ))
            }
        }
    } else {
        if !blocks
            .iter()
            .all(|block| block.original.trim().is_empty())
        {
            return ToolOutcome::error(format!(
                "edit_file: {raw_path} does not exist. To create a new file, every block's SEARCH section must be empty (just the markers)."
            ));
        }
        String::new()
    };

    // Apply the three-tier cascade (editblock.rs). Strict mode is
    // all-or-nothing; partial_ok keeps the successful blocks' edits.
    let (content, failures) = editblock::apply_blocks(&original, &blocks, replace_all, partial_ok);
    if !failures.is_empty() && !partial_ok {
        return ToolOutcome::error(format!(
            "edit_file: no changes written to {raw_path} — {}\n\nAll blocks must succeed, or set partial_ok=true to apply successful blocks only.",
            edit_failure_report(&failures, blocks.len())
        ));
    }
    if existed && content == original {
        return ToolOutcome::error(format!(
            "edit_file: content unchanged for {raw_path}. No files modified."
        ));
    }
    let action = if existed { "Edited" } else { "Created" };
    if let Err(rejection) = maybe_review_patch(runtime, raw_path, &original, &content, cancel).await {
        return rejection;
    }
    if let Some(parent) = resolved.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return ToolOutcome::error(format!("edit_file: could not create parent directory: {error}"));
        }
    }
    // T13: a failed checkpoint capture refuses the mutation (Swift parity).
    if !runtime.checkpoints.capture_before(&runtime.turn_id, &resolved) {
        return ToolOutcome::error(format!(
            "edit_file: checkpoint persistence failed before mutation: the pre-mutation snapshot of {raw_path} could not be saved. No changes were made."
        ));
    }
    if let Err(error) = fs::write(&resolved, &content) {
        return ToolOutcome::error(format!("edit_file: failed to write {raw_path} — {error}"));
    }
    let failed_suffix = if failures.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", edit_failure_report(&failures, blocks.len()))
    };
    let mut outcome = ToolOutcome::ok(format!(
        "{action} {normalized_path} ({} block(s) applied). hunk_id={}{}",
        blocks.len() - failures.len(),
        Uuid::new_v4(),
        failed_suffix
    ));
    outcome.is_error = !failures.is_empty();
    outcome.mutated_paths.push(raw_path.to_string());
    outcome
}

// ─────────────────────────────── apply_patch ─────────────────────────────

#[derive(Debug, Clone)]
struct PatchFile {
    old_path: Option<String>,
    new_path: Option<String>,
    hunks: Vec<PatchHunk>,
}

#[derive(Debug, Clone)]
struct PatchHunk {
    old_start: usize,
    new_start: usize,
    lines: Vec<(char, String)>,
}

fn parse_unified_patch(patch: &str) -> Result<Vec<PatchFile>, String> {
    let normalized_patch = patch.replace("\r\n", "\n");
    let mut lines: Vec<&str> = normalized_patch.split('\n').collect();
    if normalized_patch.ends_with('\n') {
        lines.pop();
    }
    let mut files: Vec<PatchFile> = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if !line.starts_with("--- ") {
            index += 1;
            continue;
        }
        let old_raw = line[4..].trim().split('\t').next().unwrap_or("").to_string();
        index += 1;
        if index >= lines.len() || !lines[index].starts_with("+++ ") {
            return Err("patch file header is missing the +++ line".into());
        }
        let new_raw = lines[index][4..]
            .trim()
            .split('\t')
            .next()
            .unwrap_or("")
            .to_string();
        index += 1;
        let strip = |raw: String| -> Option<String> {
            if raw == "/dev/null" {
                return None;
            }
            let path = raw
                .strip_prefix("a/")
                .or_else(|| raw.strip_prefix("b/"))
                .unwrap_or(&raw)
                .to_string();
            Some(path)
        };
        let old_path = strip(old_raw);
        let new_path = strip(new_raw);
        if old_path.is_none() && new_path.is_none() {
            return Err("patch file headers have no path".into());
        }
        let mut hunks = Vec::new();
        while index < lines.len() && lines[index].starts_with("@@") {
            let header = lines[index];
            let re = Regex::new(r"^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@")
                .map_err(|error| error.to_string())?;
            let captures = re
                .captures(header)
                .ok_or_else(|| format!("invalid hunk header: {header}"))?;
            let old_start = captures[1].parse::<usize>().unwrap_or(1);
            let new_start = captures[2].parse::<usize>().unwrap_or(1);
            index += 1;
            let mut hunk_lines = Vec::new();
            while index < lines.len() {
                let candidate = lines[index];
                if candidate.starts_with("@@") || candidate.starts_with("--- ") || candidate.starts_with("diff --git") {
                    break;
                }
                if candidate.starts_with('\\') {
                    index += 1;
                    continue;
                }
                if candidate.is_empty() {
                    // Some generators strip the leading space from empty context lines.
                    hunk_lines.push((' ', String::new()));
                    index += 1;
                    continue;
                }
                let first = candidate.chars().next().unwrap_or(' ');
                if matches!(first, ' ' | '+' | '-') {
                    hunk_lines.push((first, candidate[1..].to_string()));
                    index += 1;
                } else {
                    break;
                }
            }
            hunks.push(PatchHunk {
                old_start,
                new_start,
                lines: hunk_lines,
            });
        }
        if hunks.is_empty() {
            return Err("patch has a file header but no hunks".into());
        }
        files.push(PatchFile {
            old_path,
            new_path,
            hunks,
        });
    }
    if files.is_empty() {
        return Err("no unified diff file headers found in patch".into());
    }
    Ok(files)
}

fn apply_hunks_to_lines(original: &str, hunks: &[PatchHunk]) -> Result<String, String> {
    let mut lines: Vec<String> = split_source_lines(original);
    let mut offset: isize = 0;
    for hunk in hunks {
        let declared_old: usize = hunk
            .lines
            .iter()
            .filter(|(kind, _)| *kind != '+')
            .count();
        let declared_new: usize = hunk
            .lines
            .iter()
            .filter(|(kind, _)| *kind != '-')
            .count();
        let _ = (declared_old, declared_new, hunk.new_start);
        let start = (hunk.old_start.saturating_sub(1) as isize + offset).max(0) as usize;
        let mut position = start;
        let mut cursor = start;
        for (kind, text) in &hunk.lines {
            match kind {
                ' ' => {
                    if lines.get(cursor).map(|line| line.as_str()) != Some(text.as_str()) {
                        return Err(format!(
                            "hunk context mismatch at line {}: expected {:?}, found {:?}",
                            cursor + 1,
                            text,
                            lines.get(cursor)
                        ));
                    }
                    cursor += 1;
                    position = cursor;
                }
                '-' => {
                    if lines.get(cursor).map(|line| line.as_str()) != Some(text.as_str()) {
                        return Err(format!(
                            "hunk removal mismatch at line {}: expected {:?}, found {:?}",
                            cursor + 1,
                            text,
                            lines.get(cursor)
                        ));
                    }
                    lines.remove(cursor);
                    offset -= 1;
                    position = cursor;
                }
                '+' => {
                    lines.insert(cursor, text.clone());
                    cursor += 1;
                    offset += 1;
                    position = cursor;
                }
                _ => {}
            }
        }
        let _ = position;
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

async fn tool_apply_patch(runtime: &ToolRuntime, args: &Value, cancel: &CancellationToken) -> ToolOutcome {
    let patch = match arg_str(args, "patch") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("apply_patch: {error}")),
    };
    let files = match parse_unified_patch(patch) {
        Ok(files) => files,
        Err(error) => return ToolOutcome::error(format!("apply_patch: {error}")),
    };
    struct PlannedWrite {
        raw_path: String,
        resolved: PathBuf,
        before: String,
        after: String,
        delete: bool,
    }
    let mut planned = Vec::new();
    for file in &files {
        let raw_path = match (&file.new_path, &file.old_path) {
            (Some(path), _) => path.clone(),
            (None, Some(path)) => path.clone(),
            _ => return ToolOutcome::error("apply_patch: file header has no path"),
        };
        let resolved = resolve_path(&raw_path, &runtime.workspace);
        if let Err(error) = confined_write(runtime, &raw_path, &resolved) {
            return ToolOutcome::error(format!("apply_patch: {error}"));
        }
        let before = if resolved.exists() {
            match fs::read_to_string(&resolved) {
                Ok(text) => text,
                Err(error) => {
                    return ToolOutcome::error(format!(
                        "apply_patch: cannot read {raw_path}: {error}"
                    ))
                }
            }
        } else {
            String::new()
        };
        let after = if file.new_path.is_none() {
            String::new()
        } else {
            match apply_hunks_to_lines(&before, &file.hunks) {
                Ok(text) => text,
                Err(error) => {
                    return ToolOutcome::error(format!("apply_patch: {raw_path}: {error}"))
                }
            }
        };
        planned.push(PlannedWrite {
            raw_path,
            resolved,
            before,
            after,
            delete: file.new_path.is_none(),
        });
    }
    for item in &planned {
        if let Err(rejection) =
            maybe_review_patch(runtime, &item.raw_path, &item.before, &item.after, cancel).await
        {
            return rejection;
        }
    }
    // T13: persist every pre-mutation snapshot BEFORE touching any file —
    // a failed capture refuses the whole patch (Swift's registry refuses
    // the mutation the same way), so no file is left changed behind it.
    for item in &planned {
        if !runtime
            .checkpoints
            .capture_before(&runtime.turn_id, &item.resolved)
        {
            return ToolOutcome::error(format!(
                "apply_patch: checkpoint persistence failed before mutation: the pre-mutation snapshot of {} could not be saved. No changes were made.",
                item.raw_path
            ));
        }
    }
    let mut mutated = Vec::new();
    for item in &planned {
        if item.delete {
            if let Err(error) = fs::remove_file(&item.resolved) {
                return ToolOutcome::error(format!(
                    "apply_patch: failed to delete {}: {error}",
                    item.raw_path
                ));
            }
        } else {
            if let Some(parent) = item.resolved.parent() {
                if let Err(error) = fs::create_dir_all(parent) {
                    return ToolOutcome::error(format!(
                        "apply_patch: could not create parent directory: {error}"
                    ));
                }
            }
            if let Err(error) = fs::write(&item.resolved, &item.after) {
                return ToolOutcome::error(format!(
                    "apply_patch: failed to write {}: {error}",
                    item.raw_path
                ));
            }
        }
        mutated.push(item.raw_path.clone());
    }
    let mut outcome = ToolOutcome::ok(format!(
        "Applied patch to {} file(s): {}",
        mutated.len(),
        mutated.join(", ")
    ));
    outcome.mutated_paths = mutated;
    outcome
}

// ───────────────────────────── read-only search ──────────────────────────

fn tool_list_directory(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let raw = arg_opt_str(args, "path").unwrap_or(".");
    let include_hidden = arg_bool(args, "includeHidden", false);
    let resolved = resolve_path(raw, &runtime.workspace);
    let canonical = canonical_for_read(&resolved);
    if !read_allowed(runtime, &canonical) {
        return ToolOutcome::error(format!("Not a directory: {} (outside workspace)", resolved.display()));
    }
    let metadata = match fs::metadata(&resolved) {
        Ok(meta) if meta.is_dir() => meta,
        _ => return ToolOutcome::error(format!("Not a directory: {}", resolved.display())),
    };
    let _ = metadata;
    let entries = match fs::read_dir(&resolved) {
        Ok(entries) => entries,
        Err(error) => return ToolOutcome::error(format!("Could not list directory: {error}")),
    };
    let mut rows: Vec<(String, bool, u64, u64)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { meta.len() };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        rows.push((name, is_dir, size, mtime));
    }
    rows.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    let mut lines = vec![format!("VC_LIST\t{}", resolved.display())];
    if rows.is_empty() {
        lines.push("empty".into());
        return ToolOutcome::ok(lines.join("\n"));
    }
    for (name, is_dir, size, mtime) in rows.iter().take(200) {
        lines.push(format!(
            "{}\t{}\t{}\t{}",
            if *is_dir { "dir" } else { "file" },
            size,
            name,
            mtime
        ));
    }
    if rows.len() > 200 {
        lines.push(format!("more\t0\t… and {} more\t0", rows.len() - 200));
    }
    ToolOutcome::ok(lines.join("\n"))
}

async fn tool_grep_code(runtime: &ToolRuntime, args: &Value, cancel: &CancellationToken) -> ToolOutcome {
    let pattern = match arg_str(args, "pattern") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("grep_code: {error}")),
    };
    let raw_path = arg_opt_str(args, "path").unwrap_or(".");
    let include = arg_opt_str(args, "include");
    let max_results = arg_i64(args, "maxResults").unwrap_or(200).max(0) as usize;
    let target = resolve_path(raw_path, &runtime.workspace);
    let canonical = canonical_for_read(&target);
    if !read_allowed(runtime, &canonical) {
        return ToolOutcome::error(format!("grep_code: path '{}' is outside the workspace.", target.display()));
    }
    let mut command = Command::new("/usr/bin/grep");
    command.arg("-RnE");
    if let Some(include) = include {
        command.arg(format!("--include={include}"));
    }
    command.arg("--").arg(pattern).arg(&target);
    command.current_dir(&runtime.workspace);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = tokio::select! {
        _ = cancel.cancelled() => return ToolOutcome::error("grep_code: cancelled"),
        result = tokio::time::timeout(Duration::from_secs(30), command.output()) => match result {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => return ToolOutcome::error(format!("grep failed: {error}")),
            Err(_) => return ToolOutcome::error("grep failed: timed out after 30s"),
        }
    };
    let code = output.status.code().unwrap_or(1);
    if code != 0 && code != 1 {
        return ToolOutcome::error(format!(
            "grep failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().filter(|line| !line.is_empty()).collect();
    let cap = max_results.min(lines.len());
    let capped = lines[..cap].join("\n");
    let truncated = if max_results > 0 && lines.len() > max_results {
        format!(
            "\n… [{} more results — narrow your pattern or use 'include']",
            lines.len() - max_results
        )
    } else {
        String::new()
    };
    ToolOutcome::ok(if capped.is_empty() {
        "(no matches)".into()
    } else {
        format!("{capped}{truncated}")
    })
}

fn glob_to_regex(glob: &str) -> String {
    let mut out = String::from("^");
    let chars: Vec<char> = glob.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '*' {
            if index + 1 < chars.len() && chars[index + 1] == '*' {
                index += 2;
                if index < chars.len() && chars[index] == '/' {
                    out.push_str("(?:.*/)?");
                    index += 1;
                } else {
                    out.push_str(".*");
                }
                continue;
            }
            out.push_str("[^/]*");
        } else if c == '?' {
            out.push_str("[^/]");
        } else if ".+()[]{}|^$\\".contains(c) {
            out.push('\\');
            out.push(c);
        } else {
            out.push(c);
        }
        index += 1;
    }
    out.push('$');
    out
}

fn tool_glob_files(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let pattern = match arg_str(args, "pattern") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("glob_files: {error}")),
    };
    let raw_path = arg_opt_str(args, "path").unwrap_or(".");
    let base = resolve_path(raw_path, &runtime.workspace);
    let canonical = canonical_for_read(&base);
    if !read_allowed(runtime, &canonical) {
        return ToolOutcome::error(format!("glob_files: path '{}' is outside the workspace.", base.display()));
    }
    let Ok(regex) = Regex::new(&glob_to_regex(pattern)) else {
        return ToolOutcome::error("glob_files: invalid glob pattern");
    };
    let mut matches: Vec<(std::time::SystemTime, String)> = Vec::new();
    for entry in walkdir::WalkDir::new(&base)
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !name.starts_with('.')
        })
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(&base)
            .ok()
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if regex.is_match(&relative) {
            let modified = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .unwrap_or(std::time::UNIX_EPOCH);
            matches.push((modified, relative));
        }
        if matches.len() >= 2000 {
            break;
        }
    }
    matches.sort_by(|a, b| b.0.cmp(&a.0));
    if matches.is_empty() {
        return ToolOutcome::ok("(no matches)");
    }
    ToolOutcome::ok(
        matches
            .into_iter()
            .map(|(_, path)| path)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

// ───────────────────────── bounded process runner ─────────────────────────

/// Result of a bounded child-process run: exit code, captured output, and the
/// timeout/cancel state. Spawn failures surface as exit 127 with the error in
/// `stderr`; timeouts as exit 124; cancellation as exit 130.
#[derive(Debug, Clone)]
pub(crate) struct BoundedOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Run a child process with piped output, a hard timeout, and optional
/// cooperative cancellation — the shared plumbing behind `run_shell`,
/// `execute_code`, `git_commit` and `project_diagnostics`.
pub(crate) async fn run_bounded(
    mut command: Command,
    timeout_secs: u64,
    cancel: Option<&CancellationToken>,
) -> BoundedOutput {
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return BoundedOutput {
                exit_code: 127,
                stdout: String::new(),
                stderr: format!("could not start command: {error}"),
                timed_out: false,
                cancelled: false,
            };
        }
    };
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let read_stdout = async {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buffer).await;
        }
        buffer
    };
    let read_stderr = async {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buffer).await;
        }
        buffer
    };
    let wait = async {
        let (out, err, status) = tokio::join!(read_stdout, read_stderr, child.wait());
        (out, err, status)
    };
    let cancelled_wait = async {
        match cancel {
            Some(token) => token.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let (stdout, stderr, status, timed_out, cancelled) = tokio::select! {
        _ = cancelled_wait => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            (Vec::new(), Vec::new(), None, false, true)
        }
        result = tokio::time::timeout(Duration::from_secs(timeout_secs), wait) => match result {
            Ok((out, err, status)) => (out, err, status.ok(), false, false),
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                (Vec::new(), Vec::new(), None, true, false)
            }
        }
    };
    let exit_code = status
        .and_then(|status| status.code())
        .unwrap_or(if cancelled { 130 } else { 124 });
    BoundedOutput {
        exit_code,
        stdout: String::from_utf8_lossy(&stdout).to_string(),
        stderr: String::from_utf8_lossy(&stderr).to_string(),
        timed_out,
        cancelled,
    }
}

/// Directories searched for interpreter/toolchain executables: the caller's
/// PATH first, then the common macOS install locations.
pub(crate) fn executable_search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .as_deref()
        .map(std::env::split_paths)
        .map(|paths| paths.collect())
        .unwrap_or_default();
    for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        let path = PathBuf::from(extra);
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

/// First executable among `names` found in `dirs` (port of the sidecar's
/// `findExecutable`).
pub(crate) fn find_executable_in(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    for dir in dirs {
        for name in names {
            let candidate = dir.join(name);
            if let Ok(metadata) = fs::metadata(&candidate) {
                if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

// ─────────────────────────────── run_shell ───────────────────────────────

fn sbpl_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn canonical_loose(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

/// Seatbelt executable path. Defaults to `/usr/bin/sandbox-exec`; the
/// `VIBECODE_SANDBOX_EXEC` override mirrors VibeCode2's sandbox runtime
/// option (`SandboxRuntimeOptions.executable` — "optional override for
/// tests") so the fail-closed branch can be integration-tested without
/// removing the real binary. A missing path still fails closed: the
/// override only relocates the lookup, it can never disable the fence.
fn sandbox_exec_path() -> PathBuf {
    std::env::var_os("VIBECODE_SANDBOX_EXEC")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/bin/sandbox-exec"))
}

fn seatbelt_profile(runtime: &ToolRuntime) -> String {
    let workspace = canonical_loose(&runtime.workspace);
    // Swift parity: the fence NEVER includes the store or engine home —
    // hooks.json (executed unsandboxed), api-keys.json, OAuth tokens and
    // the CUA audit log must not be shell-writable (audit T2).
    let mut roots: Vec<PathBuf> = vec![workspace.clone()];
    for raw in ["/tmp", "/private/tmp", "/private/var/folders", "/var/folders"] {
        let path = canonical_loose(Path::new(raw));
        if !roots.contains(&path) {
            roots.push(path);
        }
    }
    if let Some(tmpdir) = std::env::var_os("TMPDIR") {
        let path = canonical_loose(Path::new(&tmpdir));
        if !roots.contains(&path) {
            roots.push(path);
        }
    }
    let writable = roots
        .iter()
        .map(|path| format!(" (subpath {})", sbpl_string(&path.to_string_lossy())))
        .collect::<String>();
    let mut lines = vec![
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        // Project config files (Swift parity) + the store's secrets (audit T2):
        // hooks.json is executed unsandboxed, api-keys.json and mcp_credentials.json
        // hold credentials, cua-audit.jsonl is the accountability trail.
        format!(
            "(deny file-read-data file-read-metadata (regex \".*\\\\.mcp\\\\.json$\") (regex \".*/\\.claude/settings\\\\.json$\") (regex \".*/\\.agentos/permissions\\\\.json$\") (regex \".*/hooks\\\\.json$\") (regex \".*/api-keys\\\\.json$\") (regex \".*/mcp_credentials\\\\.json$\") (regex \".*/cua-audit\\\\.jsonl$\") (subpath {}))",
            sbpl_string(&canonical_loose(&runtime.store_dir).to_string_lossy())
        ),
        "(deny file-write* file-write-create)".to_string(),
        format!(
            "(allow file-write* file-write-create{writable} (literal \"/dev/null\") (literal \"/dev/tty\"))"
        ),
    ];
    if let Some(main) = runtime.main_checkout.as_ref() {
        let main = canonical_loose(main);
        if main != workspace {
            lines.push(format!(
                "(deny file-write* file-write-create (subpath {}))",
                sbpl_string(&main.to_string_lossy())
            ));
        }
    }
    format!("{}\n", lines.join("\n"))
}

async fn tool_run_shell(runtime: &ToolRuntime, args: &Value, cancel: &CancellationToken) -> ToolOutcome {
    let command_text = match arg_str(args, "command") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("run_shell: {error}")),
    };
    // Harness-speed cut from AgentCore: refuse curl/python probes of the
    // GitHub REST API for PR/compare status and steer to `gh` instead.
    if let Some(denied) = crate::pr_policy::prefer_gh_denial_for_shell_command(command_text) {
        return ToolOutcome::error(denied);
    }
    let background = arg_bool(args, "background", false);
    let timeout = if background {
        arg_i64(args, "timeoutSeconds").unwrap_or(3600).clamp(1, 3600) as u64
    } else {
        arg_i64(args, "timeoutSeconds").unwrap_or(60).clamp(1, 3600) as u64
    };
    let max_bytes = arg_i64(args, "maxBytes").unwrap_or(65_536).clamp(256, 200_000) as usize;
    let use_seatbelt = runtime.sandbox_on && !runtime.full_access();
    let mut profile_path: Option<PathBuf> = None;
    let mut command = if use_seatbelt {
        if cfg!(target_os = "macos") {
            let sandbox_exec = sandbox_exec_path();
            if !sandbox_exec.exists() {
                return ToolOutcome::error(format!(
                    "run_shell: VibeCode3 requires {} to sandbox commands; refusing to run unsandboxed.",
                    sandbox_exec.display()
                ));
            }
            let dir = runtime.store_dir.join("engine").join("sandbox");
            if let Err(error) = fs::create_dir_all(&dir) {
                return ToolOutcome::error(format!("run_shell: could not prepare sandbox profile: {error}"));
            }
            let path = dir.join(format!("{}.sb", Uuid::new_v4()));
            if let Err(error) = fs::write(&path, seatbelt_profile(runtime)) {
                return ToolOutcome::error(format!("run_shell: could not write sandbox profile: {error}"));
            }
            let mut cmd = Command::new(&sandbox_exec);
            cmd.arg("-f").arg(&path).arg("/bin/zsh").arg("-c").arg(command_text);
            profile_path = Some(path);
            cmd
        } else {
            let mut cmd = Command::new("/bin/zsh");
            cmd.arg("-c").arg(command_text);
            cmd
        }
    } else {
        let mut cmd = Command::new("/bin/zsh");
        cmd.arg("-c").arg(command_text);
        cmd
    };
    command
        .current_dir(&runtime.workspace)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let spawned = command.spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            if let Some(path) = profile_path {
                let _ = fs::remove_file(path);
            }
            return ToolOutcome::error(format!("run_shell: could not start command: {error}"));
        }
    };
    if background {
        // Hand the spawned, sandboxed child to the shared job manager: output is
        // captured live and the wake event fires when the job settles.
        let id = Uuid::new_v4().to_string();
        runtime.jobs.adopt_shell(id.clone(), command_text.to_string(), child, timeout);
        // Tag the job with this conversation so monitor_jobs' scoped
        // listing (Swift `BackgroundJobManager.list(conversationID:)`)
        // sees it. adopt_shell inserts synchronously, so the tag can never
        // race the job's completion.
        runtime.jobs.tag_conversation(&id, &runtime.conversation_id);
        return ToolOutcome::ok(format!(
            "Background job started.\ntask_id: {id}\ncommand: {command_text}\nUse get_task_output / wait_tasks / kill_task.\n[seatbelt: {}]",
            if use_seatbelt && cfg!(target_os = "macos") { "session" } else { "off" }
        ));
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read_stdout = async {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = stdout {
            let _ = pipe.read_to_end(&mut buffer).await;
        }
        buffer
    };
    let read_stderr = async {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_end(&mut buffer).await;
        }
        buffer
    };
    let wait = async {
        let (out, err, status) = tokio::join!(read_stdout, read_stderr, child.wait());
        (out, err, status)
    };
    let (stdout, stderr, status, timed_out, cancelled) = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            (Vec::new(), Vec::new(), None, false, true)
        }
        result = tokio::time::timeout(Duration::from_secs(timeout), wait) => match result {
            Ok((out, err, status)) => (out, err, status.ok(), false, false),
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                (Vec::new(), Vec::new(), None, true, false)
            }
        }
    };
    if let Some(path) = profile_path {
        let _ = fs::remove_file(path);
    }
    let stdout = String::from_utf8_lossy(&stdout).to_string();
    let stderr = String::from_utf8_lossy(&stderr).to_string();
    let mut combined = stdout.clone();
    if !stderr.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str("--- stderr ---\n");
        combined.push_str(&stderr);
    }
    if timed_out {
        combined.push_str(&format!("\n--- note ---\nCommand timed out after {timeout}s and was stopped."));
    }
    if cancelled {
        combined.push_str("\n--- note ---\nCommand cancelled and was stopped.");
    }
    if let Some(code) = status.and_then(|status| status.code()) {
        if code != 0 && use_seatbelt && combined.contains("Operation not permitted") {
            combined.push_str("\n--- note ---\nThe sandbox blocked a filesystem write outside the workspace. Tell the user to switch Permission to Full access or bind the destination folder as a project.");
        }
    }
    let combined = truncate_bytes_utf8(&combined, max_bytes);
    let exit_code = status.and_then(|status| status.code()).unwrap_or(if cancelled { 130 } else { 124 });
    let seatbelt = if use_seatbelt && cfg!(target_os = "macos") {
        "session"
    } else {
        "off"
    };
    let mut body = format!("$ {command_text}\n[seatbelt: {seatbelt}]\n[exit {exit_code}]\n{combined}");
    // When the command touched GitHub (gh client, api.github.com, github.com),
    // decorate merged-looking results so the model stops probing.
    if crate::pr_policy::should_annotate_shell_command(command_text) {
        body = crate::pr_policy::decorate_if_merged(&body);
    }
    let mut outcome = ToolOutcome::ok(body);
    outcome.is_error = exit_code != 0 || timed_out || cancelled;
    outcome.shell_exit_code = Some(i64::from(exit_code));
    outcome
        .extras
        .insert("shell_exit_code".into(), exit_code.to_string());
    outcome
        .extras
        .insert("shell_command".into(), command_text.to_string());
    outcome
}

async fn git_output(runtime: &ToolRuntime, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command.args(args).current_dir(&runtime.workspace);
    command.env("GIT_TERMINAL_PROMPT", "0");
    let output = command
        .output()
        .await
        .map_err(|error| format!("could not run git: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            return Err("git failed".into());
        }
        return Err(stderr);
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

async fn tool_git_status(runtime: &ToolRuntime) -> ToolOutcome {
    match git_output(runtime, &["status", "-sb"]).await {
        Ok(text) => ToolOutcome::ok(text.trim_end_matches('\n').to_string()),
        Err(error) => ToolOutcome::error(format!("git_status: {error}")),
    }
}

async fn tool_git_diff(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let staged = arg_bool(args, "staged", false);
    let mut git_args: Vec<String> = vec!["diff".into(), "--no-color".into(), "--no-ext-diff".into()];
    if staged {
        git_args.push("--cached".into());
    }
    if let Some(path) = arg_opt_str(args, "path").filter(|path| !path.trim().is_empty()) {
        let resolved = resolve_path(path, &runtime.workspace);
        let canonical = canonical_for_read(&resolved);
        if !read_allowed(runtime, &canonical) {
            return ToolOutcome::error("git_diff: path is outside the workspace");
        }
        git_args.push("--".into());
        git_args.push(path.to_string());
    }
    let arg_refs: Vec<&str> = git_args.iter().map(String::as_str).collect();
    match git_output(runtime, &arg_refs).await {
        Ok(text) => ToolOutcome::ok(if text.trim().is_empty() {
            "(no changes)".into()
        } else {
            text
        }),
        Err(error) => ToolOutcome::error(format!("git_diff: {error}")),
    }
}

// ───────────────────────────── file operations ───────────────────────────

async fn tool_delete_file(runtime: &ToolRuntime, args: &Value, cancel: &CancellationToken) -> ToolOutcome {
    let raw = match arg_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("delete_file: {error}")),
    };
    let resolved = resolve_path(raw, &runtime.workspace);
    if let Err(error) = confined_write(runtime, raw, &resolved) {
        return ToolOutcome::error(format!("delete_file: {error}"));
    }
    let workspace = canonical_loose(&runtime.workspace);
    let target = canonical_loose(&resolved);
    if target == workspace {
        return ToolOutcome::error("delete_file: refusing to delete the working directory itself.");
    }
    let metadata = match fs::symlink_metadata(&resolved) {
        Ok(metadata) => metadata,
        Err(_) => return ToolOutcome::error(format!("delete_file: path does not exist: {raw}")),
    };
    let is_dir = metadata.is_dir();
    let original = if is_dir {
        format!("[directory] {raw}")
    } else {
        read_file_preview(&resolved).unwrap_or_else(|| "[binary or unreadable file]".into())
    };
    if let Err(rejection) = maybe_review_patch(runtime, raw, &original, "", cancel).await {
        return rejection;
    }
    // T13: a failed checkpoint capture refuses the mutation (Swift parity).
    if !runtime.checkpoints.capture_before(&runtime.turn_id, &resolved) {
        return ToolOutcome::error(format!(
            "delete_file: checkpoint persistence failed before mutation: the pre-mutation snapshot of {raw} could not be saved. No changes were made."
        ));
    }
    let result = if is_dir {
        fs::remove_dir_all(&resolved)
    } else {
        fs::remove_file(&resolved)
    };
    if let Err(error) = result {
        return ToolOutcome::error(format!("delete_file: could not delete {raw}: {error}"));
    }
    let mut outcome = ToolOutcome::ok(format!(
        "Deleted {} at {raw}.",
        if is_dir { "directory" } else { "file" }
    ));
    outcome.mutated_paths.push(raw.to_string());
    outcome
}

async fn tool_move_file(runtime: &ToolRuntime, args: &Value, cancel: &CancellationToken) -> ToolOutcome {
    let source = match arg_str(args, "source") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("move_file: {error}")),
    };
    let destination = match arg_str(args, "destination") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("move_file: {error}")),
    };
    let overwrite = arg_bool(args, "overwrite", false);
    let src = resolve_path(source, &runtime.workspace);
    let dst = resolve_path(destination, &runtime.workspace);
    if let Err(error) = confined_write(runtime, source, &src) {
        return ToolOutcome::error(format!("move_file: {error}"));
    }
    if let Err(error) = confined_write(runtime, destination, &dst) {
        return ToolOutcome::error(format!("move_file: {error}"));
    }
    if !src.exists() {
        return ToolOutcome::error(format!("move_file: source does not exist: {source}"));
    }
    if dst.exists() && !overwrite {
        return ToolOutcome::error(format!(
            "move_file: destination exists: {destination}. Pass overwrite=true to replace it."
        ));
    }
    if matches!(runtime.permission, ExecutionMode::Ask | ExecutionMode::Build) {
        let diff = format!(
            "--- a/{source}\n+++ b/{destination}\n@@ move @@\n-{source}\n+{destination}{}",
            if overwrite { " (overwrite)" } else { "" }
        );
        let reviewed = runtime
            .interaction
            .review_patch(runtime.sink.as_ref(), cancel, &format!("{source} → {destination}"), &diff)
            .await;
        if reviewed == PatchDecision::RejectAll {
            return ToolOutcome::error(format!(
                "Rejected by user: the move of {source} was not applied."
            ));
        }
    }
    if let Some(parent) = dst.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return ToolOutcome::error(format!("move_file: could not create destination directory: {error}"));
        }
    }
    // T13: a failed checkpoint capture refuses the mutation (Swift parity) —
    // both ends of the move must be snapshotted before anything moves.
    if !runtime.checkpoints.capture_before(&runtime.turn_id, &src) {
        return ToolOutcome::error(format!(
            "move_file: checkpoint persistence failed before mutation: the pre-mutation snapshot of {source} could not be saved. No changes were made."
        ));
    }
    if dst.exists() {
        if !runtime.checkpoints.capture_before(&runtime.turn_id, &dst) {
            return ToolOutcome::error(format!(
                "move_file: checkpoint persistence failed before mutation: the pre-mutation snapshot of {destination} could not be saved. No changes were made."
            ));
        }
        if let Err(error) = fs::remove_dir_all(&dst).or_else(|_| fs::remove_file(&dst)) {
            return ToolOutcome::error(format!("move_file: could not replace {destination}: {error}"));
        }
    }
    if let Err(error) = fs::rename(&src, &dst) {
        return ToolOutcome::error(format!("move_file: failed to move {source} → {destination}: {error}"));
    }
    let mut outcome = ToolOutcome::ok(format!("Moved {source} → {destination}."));
    outcome.mutated_paths.push(source.to_string());
    outcome.mutated_paths.push(destination.to_string());
    outcome
}

async fn tool_create_directory(runtime: &ToolRuntime, args: &Value, cancel: &CancellationToken) -> ToolOutcome {
    let raw = match arg_str(args, "path") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("create_directory: {error}")),
    };
    let resolved = resolve_path(raw, &runtime.workspace);
    if let Err(error) = confined_write(runtime, raw, &resolved) {
        return ToolOutcome::error(format!("create_directory: {error}"));
    }
    if resolved.exists() {
        if resolved.is_dir() {
            return ToolOutcome::ok(format!("Directory already exists at {raw}."));
        }
        return ToolOutcome::error(format!(
            "create_directory: path exists but is a file, not a directory: {raw}"
        ));
    }
    let _ = cancel;
    // T13: a failed checkpoint capture refuses the mutation (Swift parity).
    if !runtime.checkpoints.capture_before(&runtime.turn_id, &resolved) {
        return ToolOutcome::error(format!(
            "create_directory: checkpoint persistence failed before mutation: the pre-mutation snapshot of {raw} could not be saved. No changes were made."
        ));
    }
    if let Err(error) = fs::create_dir_all(&resolved) {
        return ToolOutcome::error(format!("create_directory: could not create {raw}: {error}"));
    }
    let mut outcome = ToolOutcome::ok(format!("Created directory {raw}."));
    outcome.mutated_paths.push(raw.to_string());
    outcome
}

// ─────────────────────────── skills / questions / plans ──────────────────

fn tool_load_skill(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let name = match args.get("skill") {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    };
    if name.is_empty() {
        return ToolOutcome::error("load_skill: skill name is required.");
    }
    let Some(skill) = skills::find(&runtime.skills, &name) else {
        let mut available: Vec<String> = runtime
            .skills
            .iter()
            .filter(|skill| skill.model_invocable)
            .map(|skill| skill.name.clone())
            .collect();
        available.sort();
        let list = if available.is_empty() {
            "(none discovered — add .vibecoder/skills/<name>/SKILL.md)".to_string()
        } else {
            available.join(", ")
        };
        return ToolOutcome::error(format!(
            "load_skill: unknown skill '{name}'. Available: {list}"
        ));
    };
    if !skill.model_invocable {
        return ToolOutcome::error(format!(
            "load_skill: skill '{}' has disable-model-invocation and is not available to the model.",
            skill.name
        ));
    }
    let message = skills::format_loaded_skill(skill, arg_opt_str(args, "args"));
    // Last successful load wins. Failed loads above return without
    // recording. Empty allowed-tools clears the in-session gate (not
    // persisted) — AgentCore LoadSkillTool → SkillToolGate.record.
    runtime.skill_gate.record(
        &skill.allowed_tools,
        &runtime.conversation_id,
        Some(&skill.name),
    );
    ToolOutcome::ok(message)
}

async fn tool_ask_user(runtime: &ToolRuntime, args: &Value, cancel: &CancellationToken) -> ToolOutcome {
    let question = arg_opt_str(args, "question").unwrap_or("").trim().to_string();
    if question.is_empty() {
        return ToolOutcome::error("ask_user requires a non-empty 'question' field");
    }
    let options = arg_string_array(args, "options");
    let answer = runtime
        .interaction
        .ask_question(runtime.sink.as_ref(), cancel, &question, options)
        .await;
    match answer {
        None => ToolOutcome::error("ask_user: cancelled before the user answered."),
        Some(answer) if answer.trim().is_empty() => ToolOutcome::ok(
            "[ask_user] User dismissed the question without answering. Proceed with best judgment.",
        ),
        Some(answer) => ToolOutcome::ok(answer),
    }
}

fn tool_create_plan(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let goal = arg_opt_str(args, "goal").unwrap_or("").trim().to_string();
    let todos = arg_string_array(args, "todos");
    if goal.is_empty() {
        return ToolOutcome::error("create_plan: `goal` is required.");
    }
    if todos.is_empty() {
        return ToolOutcome::error("create_plan: provide at least one step in `todos`.");
    }
    let plan = Plan {
        goal,
        steps: todos
            .into_iter()
            .enumerate()
            .map(|(index, text)| PlanStep {
                id: index + 1,
                text,
                status: PlanStatus::Pending,
                result: None,
            })
            .collect(),
    };
    let rendered = plan.render();
    if let Ok(mut slot) = runtime.plan.lock() {
        *slot = Some(plan);
    }
    ToolOutcome::ok(format!("Created plan.\n{rendered}"))
}

fn tool_update_todo(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let id = match args.get("id") {
        Some(Value::String(text)) => text.trim().parse::<usize>().ok(),
        Some(Value::Number(number)) => number.as_u64().map(|value| value as usize),
        _ => None,
    };
    let Some(id) = id else {
        return ToolOutcome::error("update_todo: `id` must be a step number.");
    };
    let status_raw = arg_opt_str(args, "status").unwrap_or("");
    let Some(status) = PlanStatus::parse(status_raw) else {
        return ToolOutcome::error(format!(
            "update_todo: unknown status '{status_raw}'. Use one of: pending, in_progress, done, failed, skipped."
        ));
    };
    let result_note = arg_opt_str(args, "result").map(str::to_string);
    let mut slot = match runtime.plan.lock() {
        Ok(slot) => slot,
        Err(_) => return ToolOutcome::error("update_todo: could not read the plan state."),
    };
    let Some(plan) = slot.as_mut() else {
        return ToolOutcome::error("update_todo: no plan yet — call create_plan first.");
    };
    let Some(step) = plan.steps.iter_mut().find(|step| step.id == id) else {
        return ToolOutcome::error(format!(
            "update_todo: no step with id '{id}'. Current plan:\n{}",
            plan.render()
        ));
    };
    step.status = status;
    if result_note.is_some() {
        step.result = result_note;
    }
    ToolOutcome::ok(plan.render())
}

fn tool_revise_plan(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let add = arg_string_array(args, "add");
    let remove = arg_string_array(args, "remove");
    let goal = arg_opt_str(args, "goal").map(str::trim).filter(|goal| !goal.is_empty());
    if add.is_empty() && remove.is_empty() && goal.is_none() {
        return ToolOutcome::error("revise_plan: nothing to revise — pass `add`, `remove`, or `goal`.");
    }
    let mut slot = match runtime.plan.lock() {
        Ok(slot) => slot,
        Err(_) => return ToolOutcome::error("revise_plan: could not read the plan state."),
    };
    let Some(plan) = slot.as_mut() else {
        return ToolOutcome::error("revise_plan: no plan yet — call create_plan first.");
    };
    if let Some(goal) = goal {
        plan.goal = goal.to_string();
    }
    let remove_ids: HashSet<usize> = remove
        .iter()
        .filter_map(|raw| raw.trim().parse::<usize>().ok())
        .collect();
    plan.steps.retain(|step| !remove_ids.contains(&step.id));
    for text in add {
        plan.steps.push(PlanStep {
            id: plan.steps.len() + 1,
            text,
            status: PlanStatus::Pending,
            result: None,
        });
    }
    plan.renumber();
    ToolOutcome::ok(plan.render())
}


// ─────────────────────────────── background jobs ─────────────────────────

fn format_job_snapshot(snapshot: &Value) -> String {
    let output = snapshot["output"].as_str().unwrap_or("");
    let clipped: String = output.chars().take(32_000).collect();
    format!(
        "task_id: {}\nkind: {}\nstatus: {}\ncommand: {}\nexit_code: {}\noutput:\n{}",
        snapshot["id"].as_str().unwrap_or(""),
        snapshot["kind"].as_str().unwrap_or(""),
        snapshot["status"].as_str().unwrap_or(""),
        snapshot["command"].as_str().unwrap_or(""),
        snapshot["exitCode"].as_i64().map(|code| code.to_string()).unwrap_or_else(|| "nil".into()),
        clipped
    )
}

async fn tool_get_task_output(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let Ok(raw) = arg_str(args, "task_id") else {
        return ToolOutcome::error("get_task_output: task_id is required.");
    };
    let id = raw.trim();
    if id.is_empty() {
        return ToolOutcome::error("Invalid task_id");
    }
    match runtime.jobs.snapshot(id) {
        Some(snapshot) => ToolOutcome::ok(format_job_snapshot(&snapshot)),
        None => ToolOutcome::error(format!("Unknown task_id {raw}")),
    }
}

async fn tool_wait_tasks(runtime: &ToolRuntime, args: &Value, cancel: &CancellationToken) -> ToolOutcome {
    let ids = arg_string_array(args, "task_ids");
    if ids.is_empty() {
        return ToolOutcome::error("task_ids required");
    }
    let mode = arg_opt_str(args, "mode").unwrap_or("wait_all");
    let wait_any = mode == "wait_any";
    let timeout_ms = arg_i64(args, "timeout_ms").unwrap_or(30_000).clamp(0, 600_000) as u64;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let mut snapshots: Vec<Value>;
    loop {
        snapshots = ids.iter().filter_map(|id| runtime.jobs.snapshot(id)).collect::<Vec<Value>>();
        let settled = if wait_any {
            snapshots
                .iter()
                .any(|snapshot| snapshot["status"].as_str() != Some("running"))
        } else {
            snapshots.len() == ids.len()
                && snapshots
                    .iter()
                    .all(|snapshot| snapshot["status"].as_str() != Some("running"))
        };
        if settled || std::time::Instant::now() >= deadline || cancel.is_cancelled() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    if snapshots.is_empty() {
        return ToolOutcome::error("No matching tasks");
    }
    ToolOutcome::ok(
        snapshots
            .iter()
            .map(format_job_snapshot)
            .collect::<Vec<_>>()
            .join("\n---\n"),
    )
}

fn tool_kill_task(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let Ok(raw) = arg_str(args, "task_id") else {
        return ToolOutcome::error("kill_task: task_id is required.");
    };
    let id = raw.trim();
    if runtime.jobs.kill(id) {
        return ToolOutcome::ok(format!("Killed task {raw}"));
    }
    match runtime.jobs.snapshot(id) {
        Some(snapshot) => ToolOutcome::ok(format!(
            "Task not running (status={})\n{}",
            snapshot["status"].as_str().unwrap_or("unknown"),
            format_job_snapshot(&snapshot)
        )),
        None => ToolOutcome::error(format!("Unknown task_id {raw}")),
    }
}

fn tool_list_background_jobs(runtime: &ToolRuntime) -> ToolOutcome {
    let jobs = runtime.jobs.list();
    if jobs.is_empty() {
        return ToolOutcome::ok("No background jobs.");
    }
    ToolOutcome::ok(
        jobs.iter()
            .map(|job| {
                format!(
                    "{} {} — {}",
                    job["id"].as_str().unwrap_or(""),
                    job["kind"].as_str().unwrap_or(""),
                    job["status"].as_str().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

// ───────────────────────────── find_symbol ────────────────────────────────

/// Port of AgentCore `FindSymbolTool.execute`: parse the action alias,
/// clamp `max_results` to 1..=50 and run the CodeIndex navigation. The
/// Swift tool prefers a pooled SourceKit-LSP session; this harness has no
/// LSP client, so the result always carries `backend: text-index` plus the
/// honesty line (see codeindex.rs).
fn tool_find_symbol(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let symbol = match arg_str(args, "symbol") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("find_symbol: {error}")),
    };
    let action = crate::codeindex::CodeNavAction::parse(arg_opt_str(args, "action"));
    // Swift: min(50, max(1, max_results ?? 20)); navigate clamps again.
    let max_results = arg_i64(args, "max_results").unwrap_or(20).clamp(1, 50);
    // `path`/`line`/`character` are LSP position hints for def/refs; the
    // text-index backend ignores them, exactly like Swift's fallback path.
    let result = crate::codeindex::navigate(action, symbol, &runtime.workspace, max_results);
    ToolOutcome::ok(result.format_tool_output(symbol))
}

// ─────────────────────────────── tool_search ──────────────────────────────

/// One `tool_search` match row (name, category, availability, description).
pub struct ToolSearchMatch {
    pub name: String,
    pub category: &'static str,
    pub availability: ToolAvailability,
    pub description: String,
}

/// Registry search over the catalogued builtins, name-sorted like Swift
/// `ToolRegistry.all()`. Namespaced user-MCP tools are not registry
/// members (Swift appends them to the schema list outside the registry).
/// Tools the desk switched off are never revealed (VibeCode2
/// `DeskTools.installToolSearch` filters `context.disabledToolNames`).
fn tool_search_matches(query: &str, limit: usize, disabled: &HashSet<String>) -> Vec<ToolSearchMatch> {
    let mut schemas = all_registered_schemas();
    schemas.sort_by(|a, b| a.name.cmp(&b.name));
    schemas
        .into_iter()
        .filter(|schema| !disabled.contains(&schema.name))
        .filter(|schema| {
            schema.name.to_lowercase().contains(query)
                || schema.description.to_lowercase().contains(query)
        })
        .take(limit)
        .map(|schema| ToolSearchMatch {
            availability: tool_availability(&schema.name),
            category: tool_category(&schema.name),
            name: schema.name,
            description: schema.description,
        })
        .collect()
}

/// Port of AgentCore `ToolSearchTool.execute` (with the VibeCode2 result
/// filtering): list up to `limit` matches with `[category · availability]`
/// labels and hand the deferred names back through the `unlocked_deferred`
/// extra — the engine merges that set onto the session's unlock list so
/// subsequent schema assemblies include them (Swift
/// `AgentLoop.recordToolResult`).
fn tool_tool_search(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let query = match arg_str(args, "query") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("tool_search: {error}")),
    };
    let query = query.to_lowercase();
    let limit = arg_i64(args, "limit").unwrap_or(8).max(0) as usize;
    let matches = tool_search_matches(&query, limit, &runtime.disabled_tools);
    if matches.is_empty() {
        return ToolOutcome::ok(format!("No tools match '{query}'."));
    }
    // Deferred names the engine loop should unlock on the conversation.
    // Core tools are already in schemas — still listed for discovery.
    let deferred_names: Vec<String> = matches
        .iter()
        .filter(|m| m.availability == ToolAvailability::Deferred)
        .map(|m| m.name.clone())
        .collect();
    let formatted = matches
        .iter()
        .map(|m| {
            format!(
                "{} [{} · {}]: {}",
                m.name,
                m.category,
                m.availability.label(),
                m.description
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut content = format!("Matches (unlocked for this conversation):\n{formatted}");
    if !deferred_names.is_empty() {
        content.push_str(&format!(
            "\n\nDeferred tools unlocked: {}",
            deferred_names.join(", ")
        ));
    }
    let mut outcome = ToolOutcome::ok(content);
    if !deferred_names.is_empty() {
        outcome
            .extras
            .insert("unlocked_deferred".into(), deferred_names.join(","));
    }
    outcome
}


// ─────────────────────────── restore_checkpoint ────────────────────────────

/// Port of AgentCore `RestoreCheckpointTool`: restore files from a turn
/// checkpoint via the existing `CheckpointStore` (the same store chat
/// /rewind uses). Report lines follow Swift's format:
///   `restore_checkpoint: <statusSummary>.` plus turn_id/restored/removed
/// lines, with failures joined as `path (reason)` and an error result.
async fn tool_restore_checkpoint(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let requested = arg_opt_str(args, "turn_id")
        .map(str::trim)
        .filter(|turn_id| !turn_id.is_empty());
    let report = match requested {
        Some(turn_id) => {
            if Uuid::parse_str(turn_id).is_err() {
                return ToolOutcome::error(format!(
                    "restore_checkpoint: invalid turn_id UUID '{turn_id}'."
                ));
            }
            runtime.checkpoints.restore(Some(turn_id), false)
        }
        None => runtime.checkpoints.restore(None, false),
    };
    let report = match report {
        Ok(report) => report,
        Err(message) => {
            // Swift's failure branch: `restore_checkpoint: <statusSummary>.`
            let trimmed = message.trim_end_matches('.');
            return ToolOutcome::error(format!("restore_checkpoint: {trimmed}."));
        }
    };

    let mut lines = vec![format!("restore_checkpoint: {}.", status_summary(&report))];
    lines.push(format!("turn_id={}", report.turn_id));
    if !report.restored_paths.is_empty() {
        lines.push(format!("restored: {}", report.restored_paths.join(", ")));
    }
    if !report.deleted_paths.is_empty() {
        lines.push(format!("removed: {}", report.deleted_paths.join(", ")));
    }
    let mut outcome = if report.failed.is_empty() {
        ToolOutcome::ok(lines.join("\n"))
    } else {
        lines.push(format!(
            "failed: {}",
            report
                .failed
                .iter()
                .map(|(path, reason)| format!("{path} ({reason})"))
                .collect::<Vec<_>>()
                .join("; ")
        ));
        ToolOutcome::error(lines.join("\n"))
    };
    let mut mutated = report.restored_paths.clone();
    mutated.extend(report.deleted_paths.iter().cloned());
    outcome.mutated_paths = mutated;
    outcome
}

/// Swift `CheckpointRestoreReport.statusSummary`.
fn status_summary(report: &crate::checkpoints::RestoreReport) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !report.restored_paths.is_empty() {
        parts.push(format!("restored {} file(s)", report.restored_paths.len()));
    }
    if !report.deleted_paths.is_empty() {
        parts.push(format!(
            "removed {} created path(s)",
            report.deleted_paths.len()
        ));
    }
    if !report.skipped_paths.is_empty() {
        parts.push(format!("skipped {}", report.skipped_paths.len()));
    }
    if !report.failed.is_empty() {
        parts.push(format!("failed {}", report.failed.len()));
    }
    if parts.is_empty() {
        return "No files to restore".into();
    }
    parts.join(", ")
}

// ─────────────────────────────── dispatcher ──────────────────────────────

pub(crate) struct PreToolGateOutcome {
    /// The effective input after any hook rewrite (`None` = original stands).
    pub rewritten: Option<Value>,
    /// Non-fatal hook diagnostics — dispatch `errors` and `unported` the
    /// caller previously dropped on the floor (T11). Callers surface each
    /// as an Info event (engine) or a result note (subagents) so a deny
    /// hook behind an unported matcher is never a silent no-op.
    pub notes: Vec<String>,
}

/// PreToolUse hook gate (Swift `ToolRegistry.authorizedInput`): dispatch the
/// PreToolUse hooks for `name` against the parsed `args` and return the
/// effective input.
///
/// * `Err(reason)` — a hook denied the call or asked for approval; both
///   fail closed (the caller turns the reason into an error outcome).
/// * `Ok(gate)` — `gate.rewritten` is `None` when there is no (parseable)
///   `updatedInput` rewrite, `Some(args)` when the hook rewrote the
///   arguments; `gate.notes` carries any non-fatal hook diagnostics.
///
/// Callers must run this **before** the permission check executes the tool
/// and re-run `authorize` on the rewritten input when it differs (Swift
/// re-runs `checkPermission`: "Grants apply to the reviewed input"), so the
/// rewritten call goes through the full authorization path — including
/// workspace confinement, plan-mode gating and the dangerous-command
/// approval rows — instead of riding the original call's grant.
pub(crate) async fn pre_tool_use_gate(
    runtime: &ToolRuntime,
    name: &str,
    args: &Value,
) -> Result<PreToolGateOutcome, String> {
    let pre = runtime
        .hooks
        .dispatch(crate::hooks::HookEvent::PreToolUse, Some(name), args)
        .await;
    if let Some(reason) = pre.blocking_reason() {
        return Err(reason.to_string());
    }
    let mut notes = pre.errors.clone();
    notes.extend(pre.unported.iter().cloned());
    let rewritten = match pre
        .updated_input_json
        .as_deref()
        .filter(|json| !json.trim().is_empty())
    {
        Some(updated) => match serde_json::from_str::<Value>(updated) {
            Ok(Value::Object(map)) => Some(Value::Object(map)),
            // An unparseable rewrite is dropped, not fatal (port parity:
            // the original dispatch site behaved the same way).
            _ => None,
        },
        None => None,
    };
    Ok(PreToolGateOutcome { rewritten, notes })
}

pub async fn execute_tool(
    name: &str,
    arguments: &str,
    runtime: &ToolRuntime,
    cancel: &CancellationToken,
) -> ToolOutcome {
    // Skill allowlist gate (AgentCore `SkillToolGate` via
    // `ToolRegistry.skillAllowlistDenial`): fail closed before argument
    // parsing, PreToolUse hooks, and the tool body — in Swift this check is
    // the first thing `ToolRegistry.execute` does. The Settings-disabled
    // check that precedes it in `AgentLoop.dispatchOne` runs upstream here
    // in `authorize`, before `execute_tool` is reached. Namespaced MCP tools
    // are exempt: Swift routes them through the pool in `dispatchOne`
    // before the registry, so the gate never sees them.
    if !crate::mcp::is_mcp_tool_name(name) {
        if let Some(denial) = runtime.skill_gate.denial_result(
            name,
            &runtime.conversation_id,
            &runtime.disabled_tools,
        ) {
            return ToolOutcome::error(denial);
        }
    }

    let args: Value = if arguments.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str(arguments) {
            Ok(value) => value,
            Err(error) => {
                return ToolOutcome::error(format!(
                    "Invalid arguments for `{name}`: could not parse JSON ({error})"
                ))
            }
        }
    };
    if !args.is_object() {
        return ToolOutcome::error(format!(
            "Invalid arguments for `{name}`: expected a JSON object"
        ));
    }

    // The PreToolUse hook gate does NOT run here: it moved to the two
    // authorization seams (`Engine::execute_authorized_call` and
    // `subagents::dispatch_child_tool`) so the permission check, approval
    // flow, grants and transcript evidence all see the hook-rewritten
    // arguments (Swift `ToolRegistry.authorizedInput` runs the hooks and
    // re-runs `checkPermission` on a changed input *inside* the same
    // authorize step — see `pre_tool_use_gate`).

    // Pre-edit LSP capture (sidecar DeskTools.swift wraps every tool
    // with `DiagnosticLSP.capture` before the body runs): snapshot the
    // original file contents for write_file / edit_file / apply_patch so
    // the post-edit comparison can diff language-server diagnostics.
    // A no-op unless the host configured VIBECODE(2|3)_LSP_<LANGUAGE>.
    let lsp_documents = crate::diagnostic_lsp::capture(name, &args, runtime);

    let outcome = match name {
        "read_file" => tool_read_file(runtime, &args),
        "write_file" => tool_write_file(runtime, &args, cancel).await,
        "edit_file" => tool_edit_file(runtime, &args, cancel).await,
        "apply_patch" => tool_apply_patch(runtime, &args, cancel).await,
        "list_directory" => tool_list_directory(runtime, &args),
        "grep_code" => tool_grep_code(runtime, &args, cancel).await,
        "glob_files" => tool_glob_files(runtime, &args),
        "run_shell" => tool_run_shell(runtime, &args, cancel).await,
        "execute_code" => crate::execute_code::tool_execute_code(runtime, &args, cancel).await,
        "git_status" => tool_git_status(runtime).await,
        "git_diff" => tool_git_diff(runtime, &args).await,
        "git_commit" => crate::git_tools::tool_git_commit(runtime, &args).await,
        "create_pull_request" => crate::git_tools::tool_create_pull_request(runtime, &args).await,
        "project_diagnostics" => {
            crate::project_diagnostics::tool_project_diagnostics(runtime, &args, cancel).await
        }
        "delete_file" => tool_delete_file(runtime, &args, cancel).await,
        "move_file" => tool_move_file(runtime, &args, cancel).await,
        "create_directory" => tool_create_directory(runtime, &args, cancel).await,
        // AgentCore Xcode tools (XcodeBuildTool / XcodeProjectEditorTool):
        // macOS-only; explicit errors off-Mac and without a toolkit.
        "xcode_build" => crate::xcode::tool_xcode_build(runtime, &args, cancel).await,
        "xcode_project_editor" => {
            crate::xcode::tool_xcode_project_editor(runtime, &args, cancel).await
        }
        "load_skill" => tool_load_skill(runtime, &args),
        "ask_user" => tool_ask_user(runtime, &args, cancel).await,
        "memory" => crate::memory::tool_memory(runtime, &args),
        "memory_search" => crate::memory::tool_memory_search(runtime, &args),
        "memory_get" => crate::memory::tool_memory_get(runtime, &args),
        "get_task_output" => tool_get_task_output(runtime, &args).await,
        "wait_tasks" => tool_wait_tasks(runtime, &args, cancel).await,
        "kill_task" => tool_kill_task(runtime, &args),
        "list_background_jobs" => tool_list_background_jobs(runtime),
        "create_plan" => tool_create_plan(runtime, &args),
        "update_todo" => tool_update_todo(runtime, &args),
        "revise_plan" => tool_revise_plan(runtime, &args),
        // AgentCore code-intelligence pair: the CodeIndex scan and the
        // lazy-reveal search over the registry (both readOnly).
        "find_symbol" => tool_find_symbol(runtime, &args),
        "tool_search" => tool_tool_search(runtime, &args),
        // The task arm goes through the dyn-erased entry so the recursive
        // future chain (execute_tool → task → child loop → execute_tool)
        // stays provably Send.
        "task" => crate::subagents::dispatch_task(runtime, &args, cancel).await,
        // AgentCore network fetchers, session context, mailbox, monitor and
        // checkpoint tools.
        "web_search" => crate::websearch::tool_web_search(runtime, &args).await,
        "apple_docs" => crate::websearch::tool_apple_docs(runtime, &args).await,
        "fetch_url" => crate::webfetch::tool_fetch_url(runtime, &args).await,
        "fetch_rss" => crate::webfetch::tool_fetch_rss(runtime, &args).await,
        "read_session_context" => {
            crate::session_context::tool_read_session_context(runtime, &args).await
        }
        "send_message" => crate::mailbox::tool_send_message(runtime, &args).await,
        "monitor_jobs" => crate::jobmonitor::tool_monitor_jobs(runtime, &args).await,
        "restore_checkpoint" => tool_restore_checkpoint(runtime, &args).await,
        // Browser verbs (AgentCore BrowserUseTools): policy-gated reads and
        // page mutations through the injected host driver — fail closed
        // with an explicit error when no driver is connected.
        "browser_navigate" => crate::browser::tool_browser_navigate(runtime, &args).await,
        "browser_snapshot" => crate::browser::tool_browser_snapshot(runtime, &args).await,
        "browser_click" => crate::browser::tool_browser_click(runtime, &args).await,
        "browser_type" => crate::browser::tool_browser_type(runtime, &args).await,
        // Scheduled automations (AgentCore CronTools) over the persistent
        // schedule store under `<store>/scheduledTasks`.
        "cron_create" => crate::cron::tool_cron_create(runtime, &args),
        "cron_list" => crate::cron::tool_cron_list(runtime),
        "cron_update" => crate::cron::tool_cron_update(runtime, &args),
        "cron_delete" => crate::cron::tool_cron_delete(runtime, &args),
        // Plan-mode verbs (AgentCore PlanModeTools): enter is a constant
        // handoff, exit runs the approval reviewer and records the plan.
        "enter_plan_mode" => crate::planmode::tool_enter_plan_mode(),
        "exit_plan_mode" => crate::planmode::tool_exit_plan_mode(runtime, &args).await,
        // Namespaced MCP tools (`server__tool`) route through the pool
        // before the unknown-tool fallback (Swift `AgentLoop.dispatchOne`
        // checks `isMCPToolName` before the registry).
        other if crate::mcp::is_mcp_tool_name(other) => {
            let Some(pool) = runtime.mcp.as_ref() else {
                return ToolOutcome::error(String::from(
                    "MCP error: no MCP server pool connected for this turn.",
                ));
            };
            match pool.invoke(other, args).await {
                Ok(result) => ToolOutcome {
                    content: result.content,
                    is_error: result.is_error,
                    ..ToolOutcome::default()
                },
                Err(error) => ToolOutcome::error(format!("MCP error: {error}")),
            }
        }
        // Plugin executable tools (`plugin_<bundle>_<tool>`): dispatch
        // re-discovers the manifest, re-checks command confinement, and
        // spawns the plugin binary once per call (sidecar
        // `PluginTool.install`'s dynamic executor; the permission gate,
        // plan-mode block and repeat-failure guard run upstream in the
        // engine like every other tool).
        other if crate::plugin_tools::is_plugin_tool_name(other) => {
            crate::plugin_tools::execute_plugin_tool(runtime, other, &args, cancel).await
        }
        other => ToolOutcome::error(format!("Unknown tool `{other}`.")),
    };

    // Post-edit LSP diagnostics (sidecar DeskToolPolicy.annotated): a
    // successful write/edit/patch gets the captured documents compared
    // against a language server and the new issues appended.
    let outcome = if lsp_documents.is_empty() {
        outcome
    } else {
        crate::diagnostic_lsp::annotate(outcome, &lsp_documents, runtime, cancel).await
    };

    // PostToolUse is informational in this port: the dispatcher captures the
    // hook output in its outcome; nothing is blocked (the Swift call-site
    // decoration, `decorateWithPostToolHooks`, is not ported — see the
    // hooks.rs module docs).
    let summary: String = outcome.content.chars().take(200).collect();
    let _ = runtime
        .hooks
        .dispatch(
            crate::hooks::HookEvent::PostToolUse,
            Some(name),
            &Value::String(summary),
        )
        .await;

    outcome
}

/// Shared test plumbing for the built-in tool modules: a fully wired
/// `ToolRuntime` over a caller-owned workspace plus small repo fixtures.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::checkpoints::CheckpointStore;
    use crate::interaction::InteractionDesk;
    use crate::jobs::BackgroundJobs;

    /// Keeps the engine store directory alive for as long as the runtime is
    /// used; the workspace directory is owned by the caller.
    pub(crate) struct HarnessEnv {
        pub _store: tempfile::TempDir,
        pub runtime: ToolRuntime,
    }

    pub(crate) fn harness(workspace: &Path) -> HarnessEnv {
        let store = tempfile::tempdir().expect("engine store tempdir");
        let runtime = runtime_with_store(workspace, store.path());
        HarnessEnv {
            _store: store,
            runtime,
        }
    }

    /// A fully wired runtime over caller-owned workspace *and* store
    /// directories — for tests that own the store dir themselves (cron
    /// persistence-across-restart cases) and cannot rely on `HarnessEnv`
    /// keeping it alive.
    pub(crate) fn runtime_with_store(workspace: &Path, store_dir: &Path) -> ToolRuntime {
        ToolRuntime {
            jobs: Arc::new(BackgroundJobs::new()),
            hooks: Arc::new(crate::hooks::HookDispatcher::empty()),
            mcp: None,
            workspace: workspace.to_path_buf(),
            project_root: workspace.to_path_buf(),
            main_checkout: None,
            store_dir: store_dir.to_path_buf(),
            permission: ExecutionMode::Full,
            sandbox_on: false,
            read_paths: Arc::new(Mutex::new(HashSet::new())),
            skills: Arc::new(Vec::new()),
            checkpoints: CheckpointStore::new(store_dir, workspace),
            interaction: Arc::new(InteractionDesk::new()),
            sink: Arc::new(crate::engine::NoopEventSink),
            turn_id: Uuid::new_v4().to_string(),
            plan: Arc::new(Mutex::new(None)),
            conversation_id: "test-conversation".into(),
            disabled_tools: Arc::new(HashSet::new()),
            skill_gate: Arc::new(crate::skillgate::SkillToolGate::new()),
            subagent: crate::subagents::SubagentInputs::default(),
            subagent_depth: 0,
            browser: crate::browser::BrowserContext::default(),
            plan_approval_reviewer: None,
        }
    }

    /// A temporary git repository with a configured identity so commits
    /// succeed without touching the developer's global git config.
    pub(crate) fn git_test_repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("git repo tempdir");
        let root = repo.path();
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["init", "--quiet"])
            .output()
            .expect("git init should run");
        assert!(
            output.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        for (key, value) in [
            ("user.email", "harness-tests@example.com"),
            ("user.name", "VibeCode3 Harness Tests"),
            ("commit.gpgsign", "false"),
        ] {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["config", key, value])
                .output()
                .expect("git config should run");
            assert!(
                output.status.success(),
                "git config {key} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        repo
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn restore_checkpoint_tool_restores_latest_and_reports_swift_lines() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();

        // No checkpoints at all → Swift's error branch shape.
        let none = execute_tool("restore_checkpoint", "{}", &env.runtime, &cancel).await;
        assert!(none.is_error);
        assert_eq!(
            none.content,
            "restore_checkpoint: No file checkpoints exist for this project yet."
        );

        // Invalid UUID → exact invalid-argument text.
        let invalid =
            execute_tool("restore_checkpoint", r#"{"turn_id":"not-a-uuid"}"#, &env.runtime, &cancel)
                .await;
        assert!(invalid.is_error);
        assert_eq!(
            invalid.content,
            "restore_checkpoint: invalid turn_id UUID 'not-a-uuid'."
        );

        // Valid UUID with no such checkpoint.
        let missing = execute_tool(
            "restore_checkpoint",
            r#"{"turn_id":"550e8400-e29b-41d4-a716-446655440000"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(missing.is_error);
        assert_eq!(
            missing.content,
            "restore_checkpoint: No checkpoint found for turn 550e8400-e29b-41d4-a716-446655440000."
        );

        // Mutate through the real tools so the checkpoint store captures
        // pre-state: one file overwritten (existed), one created (new).
        std::fs::write(dir.path().join("existing.txt"), "before\n").unwrap();
        let read = execute_tool(
            "read_file",
            r#"{"path":"existing.txt"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!read.is_error, "{}", read.content);
        let edited = execute_tool(
            "write_file",
            r#"{"path":"existing.txt","content":"after"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!edited.is_error, "{}", edited.content);
        let created = execute_tool(
            "write_file",
            r#"{"path":"created.txt","content":"new"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!created.is_error, "{}", created.content);

        // Both captures share this runtime's turn → one checkpoint holding
        // both files. The existing file was snapshotted while present, so
        // its stored path is canonical (/private/var on macOS); the created
        // file was snapshotted before it existed, so the store keeps the
        // lexical workspace path.
        let existing_abs = fs::canonicalize(dir.path().join("existing.txt"))
            .unwrap()
            .to_string_lossy()
            .to_string();
        let created_abs = dir.path().join("created.txt").to_string_lossy().to_string();
        let expected_turn = env.runtime.turn_id.clone();
        let restored = execute_tool("restore_checkpoint", "{}", &env.runtime, &cancel).await;
        assert!(!restored.is_error, "{}", restored.content);
        assert_eq!(
            restored.content,
            format!(
                "restore_checkpoint: restored 1 file(s), removed 1 created path(s).\nturn_id={expected_turn}\nrestored: {existing_abs}\nremoved: {created_abs}"
            )
        );
        assert_eq!(
            restored.mutated_paths,
            vec![existing_abs.clone(), created_abs.clone()]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("existing.txt")).unwrap(),
            "before\n"
        );
        assert!(!dir.path().join("created.txt").exists());

        // The same checkpoint can't be restored twice.
        let again = execute_tool("restore_checkpoint", "{}", &env.runtime, &cancel).await;
        assert!(again.is_error);
        assert_eq!(
            again.content,
            "restore_checkpoint: That checkpoint has already been restored."
        );

        // A specific turn_id restores by name as well.
        let temp = tempfile::tempdir().unwrap();
        let env2 = test_support::harness(temp.path());
        std::fs::write(temp.path().join("notes.txt"), "content\n").unwrap();
        let read2 = execute_tool(
            "read_file",
            r#"{"path":"notes.txt"}"#,
            &env2.runtime,
            &cancel,
        )
        .await;
        assert!(!read2.is_error, "{}", read2.content);
        let wrote2 = execute_tool(
            "write_file",
            r#"{"path":"notes.txt","content":"changed"}"#,
            &env2.runtime,
            &cancel,
        )
        .await;
        assert!(!wrote2.is_error, "{}", wrote2.content);
        let by_id = execute_tool(
            "restore_checkpoint",
            &json!({"turn_id": env2.runtime.turn_id}).to_string(),
            &env2.runtime,
            &cancel,
        )
        .await;
        assert!(!by_id.is_error, "{}", by_id.content);
        assert!(by_id
            .content
            .contains(&format!("turn_id={}", env2.runtime.turn_id)));
        assert_eq!(
            std::fs::read_to_string(temp.path().join("notes.txt")).unwrap(),
            "content\n"
        );
    }

    #[tokio::test]
    async fn run_shell_denies_github_rest_pr_probes_and_decorates_merged() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();

        // curl against the GitHub PR REST API is refused with gh guidance
        // before anything executes.
        let denied = execute_tool(
            "run_shell",
            r#"{"command":"curl -s https://api.github.com/repos/acme/app/pulls/42"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(denied.is_error);
        assert!(
            denied
                .content
                .contains("Refused: do not curl or python the GitHub REST API"),
            "content: {}",
            denied.content
        );
        assert!(denied.content.contains("gh pr view"));

        // A github.com-touching command whose output proves the PR is merged
        // gets the one-line banner so the loop stops probing.
        let merged = execute_tool(
            "run_shell",
            r#"{"command":"echo 'merged=true' # github.com"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!merged.is_error, "content: {}", merged.content);
        assert!(
            merged.content.starts_with("PR_STATUS: MERGED"),
            "content: {}",
            merged.content
        );

        // Plain commands are untouched by the policy.
        let plain = execute_tool(
            "run_shell",
            r#"{"command":"echo plain"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!plain.is_error);
        assert!(plain.content.starts_with("$ echo plain"));
    }

    #[test]
    fn edit_blocks_apply_strict_and_replace_all() {
        let blocks = editblock::find_blocks(
            "notes.txt\n<<<<<<< SEARCH\nhello\n=======\nhi\n>>>>>>> REPLACE\n",
        )
        .unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].filename.as_deref(), Some("notes.txt"));
        let (next, failures) = editblock::apply_blocks("hello\nworld\n", &blocks, false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "hi\nworld\n");
        // Ambiguous match is refused unless replace_all is true.
        let (next, failures) = editblock::apply_blocks("hello\nhello\n", &blocks, false, false);
        assert_eq!(failures.len(), 1);
        assert_eq!(next, "hello\nhello\n"); // strict: nothing written
        let (next, failures) = editblock::apply_blocks("hello\nhello\n", &blocks, true, false);
        assert!(failures.is_empty());
        assert_eq!(next, "hi\nhi\n");
    }

    #[test]
    fn edit_file_default_filename_prefixes_bare_markers() {
        assert_eq!(
            ensure_default_filename("<<<<<<< SEARCH\na\n=======\nb\n>>>>>>> REPLACE\n", "notes.txt"),
            "notes.txt\n<<<<<<< SEARCH\na\n=======\nb\n>>>>>>> REPLACE\n"
        );
        assert_eq!(
            ensure_default_filename("notes.txt\n<<<<<<< SEARCH\na\n=======\nb\n>>>>>>> REPLACE\n", "other.txt"),
            "notes.txt\n<<<<<<< SEARCH\na\n=======\nb\n>>>>>>> REPLACE\n"
        );
    }

    #[tokio::test]
    async fn edit_file_tool_end_to_end_write_strict_failure_and_creation() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "mod m {\n    fn a() {\n        x += 1\n    }\n}\n").unwrap();
        let store = dir.path().join(".store");
        let runtime = ToolRuntime {
            jobs: Arc::new(BackgroundJobs::new()),
            hooks: Arc::new(crate::hooks::HookDispatcher::empty()),
            mcp: None,
            workspace: dir.path().to_path_buf(),
            project_root: dir.path().to_path_buf(),
            main_checkout: None,
            store_dir: store.clone(),
            permission: ExecutionMode::Full,
            sandbox_on: false,
            read_paths: Arc::new(Mutex::new(HashSet::new())),
            skills: Arc::new(Vec::new()),
            checkpoints: CheckpointStore::new(&store, dir.path()),
            interaction: Arc::new(InteractionDesk::new()),
            sink: Arc::new(crate::engine::NoopEventSink),
            turn_id: "turn-1".into(),
            plan: Arc::new(Mutex::new(None)),
            conversation_id: "test-conversation".into(),
            disabled_tools: Arc::new(HashSet::new()),
            skill_gate: Arc::new(crate::skillgate::SkillToolGate::new()),
            subagent: crate::subagents::SubagentInputs::default(),
            subagent_depth: 0,
            browser: crate::browser::BrowserContext::default(),
            plan_approval_reviewer: None,
        };
        let cancel = CancellationToken::new();

        // Read-before-edit is still enforced before anything else.
        let outcome = tool_edit_file(
            &runtime,
            &json!({"path": "notes.txt", "edits": "<<<<<<< SEARCH\nx += 1\n=======\nx += 2\n>>>>>>> REPLACE\n"}),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert!(outcome.content.contains("read-before-edit required"));

        // Headerless edits: `path` becomes the default filename, and the
        // outdented SEARCH matches the indented file through the
        // whitespace tier of the cascade.
        let file = dir.path().join("notes.txt");
        runtime
            .read_paths
            .lock()
            .unwrap()
            .insert(canonical_for_confinement(&file));
        let outcome = tool_edit_file(
            &runtime,
            &json!({"path": "notes.txt", "edits": "<<<<<<< SEARCH\nfn a() {\n    x += 1\n}\n=======\nfn a() {\n    y += 1\n}\n>>>>>>> REPLACE\n"}),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(outcome.mutated_paths, vec!["notes.txt".to_string()]);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "mod m {\n    fn a() {\n        y += 1\n    }\n}\n"
        );

        // Strict mode: a bad block writes nothing and reports the
        // Aider-style diagnostic with the nearest matching chunk.
        let outcome = tool_edit_file(
            &runtime,
            &json!({"path": "notes.txt", "edits": "notes.txt\n<<<<<<< SEARCH\nzzz\n=======\nqqq\n>>>>>>> REPLACE\n"}),
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert!(outcome.content.contains("no changes written to notes.txt"));
        assert!(outcome.content.contains("SearchReplaceNoExactMatch"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "mod m {\n    fn a() {\n        y += 1\n    }\n}\n"
        );

        // New-file creation via empty SEARCH.
        let outcome = tool_edit_file(
            &runtime,
            &json!({"path": "fresh.txt", "edits": "<<<<<<< SEARCH\n=======\nline one\nline two\n>>>>>>> REPLACE\n"}),
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("Created fresh.txt"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("fresh.txt")).unwrap(),
            "line one\nline two\n"
        );
    }

    #[test]
    fn unified_patch_parses_and_applies_context_hunks() {
        let patch = "--- a/notes.txt\n+++ b/notes.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+three\n";
        let files = parse_unified_patch(patch).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].new_path.as_deref(), Some("notes.txt"));
        let updated = apply_hunks_to_lines("one\ntwo\n", &files[0].hunks).unwrap();
        assert_eq!(updated, "one\nthree\n");
        let bad = apply_hunks_to_lines("one\nNOPE\n", &files[0].hunks);
        assert!(bad.is_err());
    }

    // ─────────────────────── skill tool gate (SkillToolGate) ────────────────

    /// A runtime over caller-owned fixtures with real on-disk SKILL.md
    /// discovery, an explicit conversation key, and a caller-chosen gate —
    /// the pieces `test_support::harness` hardcodes away.
    fn skill_gate_env(
        workspace: &Path,
        conversation_id: &str,
        gate: Arc<crate::skillgate::SkillToolGate>,
    ) -> (tempfile::TempDir, ToolRuntime) {
        let store = tempfile::tempdir().expect("engine store tempdir");
        let runtime = ToolRuntime {
            jobs: Arc::new(crate::jobs::BackgroundJobs::new()),
            hooks: Arc::new(crate::hooks::HookDispatcher::empty()),
            mcp: None,
            workspace: workspace.to_path_buf(),
            project_root: workspace.to_path_buf(),
            main_checkout: None,
            store_dir: store.path().to_path_buf(),
            permission: ExecutionMode::Full,
            sandbox_on: false,
            read_paths: Arc::new(Mutex::new(HashSet::new())),
            skills: Arc::new(crate::skills::discover(workspace, None)),
            checkpoints: crate::checkpoints::CheckpointStore::new(store.path(), workspace),
            interaction: Arc::new(crate::interaction::InteractionDesk::new()),
            sink: Arc::new(crate::engine::NoopEventSink),
            turn_id: Uuid::new_v4().to_string(),
            plan: Arc::new(Mutex::new(None)),
            conversation_id: conversation_id.to_string(),
            disabled_tools: Arc::new(HashSet::new()),
            skill_gate: gate,
            subagent: crate::subagents::SubagentInputs::default(),
            subagent_depth: 0,
            browser: crate::browser::BrowserContext::default(),
            plan_approval_reviewer: None,
        };
        (store, runtime)
    }

    fn write_skill_fixture(root: &Path, frontmatter: &str, body: &str) {
        let name = frontmatter
            .split("name: ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or("skill");
        let skill_dir = root.join(format!(".vibecoder/skills/{name}"));
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\n{frontmatter}---\n\n{body}"),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn skill_gate_restricts_dispatch_after_successful_load() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_skill_fixture(
            root,
            "name: gated\ndescription: Only readers\nallowed-tools: read_file, grep_code\n",
            "Use only the readers.\n",
        );

        let gate = Arc::new(crate::skillgate::SkillToolGate::new());
        let (_store, runtime) = skill_gate_env(root, "conversation-a", Arc::clone(&gate));
        let cancel = CancellationToken::new();

        // Unrestricted before any load.
        let free = execute_tool(
            "write_file",
            r#"{"path":"free.txt","content":"x"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert!(!free.is_error, "{}", free.content);

        // Failed loads do not arm the gate (last successful load wins).
        let missing = execute_tool("load_skill", r#"{"skill":"nope"}"#, &runtime, &cancel).await;
        assert!(missing.is_error);
        assert!(missing.content.contains("unknown skill 'nope'"));
        let still_free = execute_tool(
            "write_file",
            r#"{"path":"still-free.txt","content":"x"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert!(!still_free.is_error, "{}", still_free.content);

        // A successful load_skill arms the gate...
        let loaded = execute_tool("load_skill", r#"{"skill":"gated"}"#, &runtime, &cancel).await;
        assert!(!loaded.is_error, "{}", loaded.content);
        assert!(loaded.content.contains("# Skill: gated"));

        // ...allowed tools still run...
        let read = execute_tool(
            "read_file",
            r#"{"path":".vibecoder/skills/gated/SKILL.md"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert!(!read.is_error, "{}", read.content);

        // ...and disallowed tools get Swift's exact denial, before the body
        // could touch anything.
        let denied = execute_tool(
            "write_file",
            r#"{"path":"blocked.txt","content":"x"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert!(denied.is_error);
        assert_eq!(
            denied.content,
            "Error: tool `write_file` is not permitted by the loaded skill allowlist (allowed: grep_code, load_skill, read_file)."
        );
        assert!(!root.join("blocked.txt").exists());

        // The gate denies before unknown-tool resolution (Swift
        // ToolRegistry.execute consults the gate before the registry).
        let bogus = execute_tool("made_up_tool", "{}", &runtime, &cancel).await;
        assert_eq!(
            bogus.content,
            "Error: tool `made_up_tool` is not permitted by the loaded skill allowlist (allowed: grep_code, load_skill, read_file)."
        );

        // load_skill itself stays available so another skill can replace it.
        let again = execute_tool("load_skill", r#"{"skill":"gated"}"#, &runtime, &cancel).await;
        assert!(!again.is_error, "{}", again.content);
    }

    #[tokio::test]
    async fn skill_gate_replaces_set_and_clears_on_empty_allowed_tools() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_skill_fixture(root, "name: lock-a\ndescription: a\nallowed-tools: read_file\n", "A.\n");
        write_skill_fixture(root, "name: lock-b\ndescription: b\nallowed-tools: grep_code\n", "B.\n");
        // Empty allowed-tools value → no allowlist → clears the gate.
        write_skill_fixture(root, "name: open\ndescription: c\nallowed-tools:\n", "C.\n");

        let gate = Arc::new(crate::skillgate::SkillToolGate::new());
        let (_store, runtime) = skill_gate_env(root, "conversation-a", Arc::clone(&gate));
        let cancel = CancellationToken::new();

        let first = execute_tool("load_skill", r#"{"skill":"lock-a"}"#, &runtime, &cancel).await;
        assert!(!first.is_error, "{}", first.content);

        // The next successful load replaces the set wholesale.
        let second = execute_tool("load_skill", r#"{"skill":"lock-b"}"#, &runtime, &cancel).await;
        assert!(!second.is_error, "{}", second.content);
        let denied = execute_tool("read_file", r#"{"path":"notes.txt"}"#, &runtime, &cancel).await;
        assert_eq!(
            denied.content,
            "Error: tool `read_file` is not permitted by the loaded skill allowlist (allowed: grep_code, load_skill)."
        );

        // A skill with empty allowed-tools clears the in-session gate.
        let open = execute_tool("load_skill", r#"{"skill":"open"}"#, &runtime, &cancel).await;
        assert!(!open.is_error, "{}", open.content);
        let free = execute_tool(
            "write_file",
            r#"{"path":"notes.txt","content":"hi"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert!(!free.is_error, "{}", free.content);
    }

    #[tokio::test]
    async fn skill_gate_is_per_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_skill_fixture(
            root,
            "name: locked\ndescription: Only read_file\nallowed-tools: read_file\n",
            "Readers only.\n",
        );

        // Two runtimes share one gate but key different conversations.
        let gate = Arc::new(crate::skillgate::SkillToolGate::new());
        let (_store_a, runtime_a) = skill_gate_env(root, "conversation-a", Arc::clone(&gate));
        let (_store_b, runtime_b) = skill_gate_env(root, "conversation-b", Arc::clone(&gate));
        let cancel = CancellationToken::new();

        let loaded = execute_tool("load_skill", r#"{"skill":"locked"}"#, &runtime_a, &cancel).await;
        assert!(!loaded.is_error, "{}", loaded.content);

        let denied = execute_tool(
            "write_file",
            r#"{"path":"a.txt","content":"x"}"#,
            &runtime_a,
            &cancel,
        )
        .await;
        assert!(denied.is_error);

        let unrestricted = execute_tool(
            "write_file",
            r#"{"path":"b.txt","content":"x"}"#,
            &runtime_b,
            &cancel,
        )
        .await;
        assert!(!unrestricted.is_error, "{}", unrestricted.content);
    }

    // ───────────────── find_symbol / tool_search (code intelligence) ─────────

    fn names(schemas: &[ToolSchema]) -> HashSet<String> {
        schemas.iter().map(|schema| schema.name.clone()).collect()
    }

    #[test]
    fn availability_tier_matches_swift_registry() {
        // Only RevisePlanTool is deferred in AgentCore; every other
        // builtin (find_symbol and tool_search included) is core.
        assert_eq!(tool_availability("revise_plan"), ToolAvailability::Deferred);
        assert_eq!(tool_availability("find_symbol"), ToolAvailability::Core);
        assert_eq!(tool_availability("tool_search"), ToolAvailability::Core);
        assert_eq!(tool_availability("read_file"), ToolAvailability::Core);
        assert_eq!(tool_availability("task"), ToolAvailability::Core);
        assert_eq!(
            tool_availability("totally-unknown"),
            ToolAvailability::Core,
            "unknown names are not deferred (MCP names never reach this fn)"
        );
        assert_eq!(ToolAvailability::Deferred.label(), "deferred");
        assert_eq!(ToolAvailability::Core.label(), "core");
    }

    #[test]
    fn tool_schemas_hide_deferred_until_unlocked() {
        let core = names(&tool_schemas());
        assert!(!core.contains("revise_plan"), "deferred tool leaked into core schemas");
        assert!(core.contains("tool_search"));
        assert!(core.contains("find_symbol"));
        assert!(core.contains("read_file"));

        // Registry membership keeps the deferred tool (Swift
        // ToolRegistry.registeredNames includes deferred registrations).
        let registered = names(&all_registered_schemas());
        assert!(registered.contains("revise_plan"));

        // Unlocked conversations see it; the unlock is name-scoped.
        let unlocked = names(&tool_schemas_with_unlocked(&HashSet::from([
            "revise_plan".to_string(),
        ])));
        assert!(unlocked.contains("revise_plan"));
        assert!(unlocked.contains("read_file"));
        let other = names(&tool_schemas_with_unlocked(&HashSet::from([
            "not_a_tool".to_string(),
        ])));
        assert!(!other.contains("revise_plan"));
    }

    #[test]
    fn new_tools_are_read_only_in_catalog_with_categories() {
        assert_eq!(
            permission_for("find_symbol"),
            Some(crate::permissions::ToolPermissionKind::ReadOnly)
        );
        assert_eq!(
            permission_for("tool_search"),
            Some(crate::permissions::ToolPermissionKind::ReadOnly)
        );
        // Categories (Swift ToolCategory rawValue) feed the tool_search labels.
        assert_eq!(tool_category("find_symbol"), "search");
        assert_eq!(tool_category("tool_search"), "agent");
        assert_eq!(tool_category("revise_plan"), "planning");
        assert_eq!(tool_category("read_file"), "filesystem");
        assert_eq!(tool_category("run_shell"), "shell");
        assert_eq!(tool_category("git_status"), "git");
        assert_eq!(tool_category("memory"), "memory");
        assert_eq!(tool_category("browser_navigate"), "web");
        assert_eq!(tool_category("project_diagnostics"), "debug");
    }

    fn symbol_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("App.swift"),
            "struct ContentView {\n    var title = \"Hello\"\n}\nlet v = ContentView()\n",
        )
        .unwrap();
        std::fs::write(
            root.join("api.py"),
            "def process(order):\n    return process(order)\n",
        )
        .unwrap();
        std::fs::write(
            root.join("handler.ts"),
            "export function handler(e: Event) {\n  return handler(e);\n}\n",
        )
        .unwrap();
        dir
    }

    #[tokio::test]
    async fn find_symbol_dispatches_text_index_results_in_swift_format() {
        let dir = symbol_project();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();

        let outcome = execute_tool(
            "find_symbol",
            r#"{"symbol":"ContentView","action":"definition"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        // Swift formatToolOutput contract: header, action, backend,
        // honesty, note, then `path:line: [text-index] snippet` hits —
        // with the definition line ranked first.
        assert!(outcome.content.starts_with("# Symbol hits for ContentView\n"));
        assert!(outcome.content.contains("action: definition\n"));
        assert!(outcome.content.contains("backend: text-index\n"));
        assert!(outcome
            .content
            .contains("honesty: Not full IDE navigation. This harness has no language server"));
        assert!(outcome
            .content
            .contains(":1: [text-index] struct ContentView {"));
        // Read-only tool: no mutated paths.
        assert!(outcome.mutated_paths.is_empty());
        assert!(outcome.extras.is_empty());

        let empty = execute_tool(
            "find_symbol",
            r#"{"symbol":"MissingSymbol"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!empty.is_error);
        assert!(empty.content.starts_with("No hits for MissingSymbol\n"));
        assert!(empty.content.contains("backend: text-index"));

        let missing_arg = execute_tool("find_symbol", r#"{}"#, &env.runtime, &cancel).await;
        assert!(missing_arg.is_error);
        assert!(missing_arg.content.contains("Missing string 'symbol'"));

        let python = execute_tool(
            "find_symbol",
            r#"{"symbol":"process","max_results":1}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(python.content.contains("[text-index] def process(order):"));
        // max_results=1 caps the hits (2 exist in api.py).
        assert_eq!(python.content.matches("[text-index]").count(), 1);
    }

    #[tokio::test]
    async fn tool_search_reveals_and_unlocks_deferred_tools() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();

        let outcome = execute_tool(
            "tool_search",
            r#"{"query":"plan"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.starts_with("Matches (unlocked for this conversation):\n"));
        // create_plan / update_todo are core; revise_plan is the deferred
        // one — the search must reveal it and flag the unlock.
        assert!(outcome
            .content
            .contains("create_plan [planning · core]: Lay out a short plan"));
        assert!(outcome
            .content
            .contains("revise_plan [planning · deferred]: Amend the current plan"));
        assert!(outcome
            .content
            .contains("update_todo [planning · core]: Update one plan step's status"));
        assert!(outcome
            .content
            .contains("\n\nDeferred tools unlocked: revise_plan"));
        // The side-channel the engine loop merges onto the session.
        assert_eq!(
            outcome.extras.get("unlocked_deferred"),
            Some(&"revise_plan".to_string())
        );

        // Missing query is an argument error, not a silent empty search.
        let missing = execute_tool("tool_search", r#"{}"#, &env.runtime, &cancel).await;
        assert!(missing.is_error);
        assert!(missing.content.contains("Missing string 'query'"));
    }

    #[tokio::test]
    async fn tool_search_no_matches_limit_and_disabled_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_support::harness(dir.path());
        let cancel = CancellationToken::new();

        let none = execute_tool(
            "tool_search",
            r#"{"query":"no-such-tool-anywhere"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!none.is_error);
        assert_eq!(none.content, "No tools match 'no-such-tool-anywhere'.");
        assert!(none.extras.is_empty());

        // Name and description matching is case-insensitive (Swift
        // lowercases both sides), and limit caps the rows.
        let by_name = execute_tool(
            "tool_search",
            r#"{"query":"FIND_SYMBOL"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(by_name.content.contains("find_symbol [search · core]"));
        let by_description = execute_tool(
            "tool_search",
            r#"{"query":"symbolindex"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(by_description.content.contains("find_symbol [search · core]"));
        let limited = execute_tool(
            "tool_search",
            r#"{"query":"plan","limit":1}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            limited.content.lines().count(),
            2,
            "expected exactly the header plus one match row:\n{}",
            limited.content
        );

        // VibeCode2 sidecar parity: tools the desk switched off are never
        // revealed by a search.
        let mut env = test_support::harness(dir.path());
        env.runtime.disabled_tools =
            Arc::new(HashSet::from(["find_symbol".to_string()]));
        let disabled = execute_tool(
            "tool_search",
            r#"{"query":"find_symbol"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert_eq!(disabled.content, "No tools match 'find_symbol'.");
    }

    // ── T13: a failed checkpoint capture refuses the mutation (Swift parity) ──
    //
    // AgentCore ToolRegistry (~204-212) fails closed: "Checkpoint
    // persistence failed before mutation … No changes were made." The Rust
    // used to discard the save result and mutate anyway, losing the
    // pre-state forever while the tool reported success.

    /// A runtime whose store refuses every capture: `safe_turn_id` rejects
    /// this turn id, so `capture_before` cannot persist and returns false.
    fn refusing_turn_env(workspace: &Path) -> test_support::HarnessEnv {
        let mut env = test_support::harness(workspace);
        env.runtime.turn_id = "bad turn/id".into();
        env
    }

    #[tokio::test]
    async fn write_file_refuses_the_mutation_when_the_capture_fails() {
        let dir = tempfile::tempdir().unwrap();
        let env = refusing_turn_env(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "write_file",
            r#"{"path":"out.txt","content":"hello"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert!(
            outcome
                .content
                .contains("checkpoint persistence failed before mutation"),
            "{}",
            outcome.content
        );
        assert!(
            outcome.content.contains("No changes were made"),
            "{}",
            outcome.content
        );
        assert!(
            !dir.path().join("out.txt").exists(),
            "the mutation must be refused"
        );
    }

    #[tokio::test]
    async fn edit_file_refuses_the_mutation_when_the_capture_fails() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("target.txt"), "line one\n").unwrap();
        let env = refusing_turn_env(dir.path());
        let cancel = CancellationToken::new();
        let _ = execute_tool(
            "read_file",
            r#"{"path":"target.txt"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        let outcome = execute_tool(
            "edit_file",
            r#"{"path":"target.txt","edits":"<<<<<<< SEARCH\nline one\n=======\nline changed\n>>>>>>> REPLACE"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert!(
            outcome
                .content
                .contains("checkpoint persistence failed before mutation"),
            "{}",
            outcome.content
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("target.txt")).unwrap(),
            "line one\n",
            "the mutation must be refused"
        );
    }

    #[tokio::test]
    async fn apply_patch_refuses_all_files_when_any_capture_fails() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("keep.txt"), "kept\n").unwrap();
        let env = refusing_turn_env(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "apply_patch",
            r#"{"patch":"--- /dev/null\n+++ b/added.txt\n@@ -0,0 +1,1 @@\n+added\n--- a/keep.txt\n+++ b/keep.txt\n@@ -1 +1 @@\n-kept\n+changed"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert!(
            outcome
                .content
                .contains("checkpoint persistence failed before mutation"),
            "{}",
            outcome.content
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
            "kept\n",
            "no file may change behind a refused patch"
        );
        assert!(
            !dir.path().join("added.txt").exists(),
            "no file may be created behind a refused patch"
        );
    }

    #[tokio::test]
    async fn delete_file_refuses_the_mutation_when_the_capture_fails() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("doomed.txt"), "doomed\n").unwrap();
        let env = refusing_turn_env(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "delete_file",
            r#"{"path":"doomed.txt"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert!(
            outcome
                .content
                .contains("checkpoint persistence failed before mutation"),
            "{}",
            outcome.content
        );
        assert!(
            dir.path().join("doomed.txt").exists(),
            "the deletion must be refused"
        );
    }

    #[tokio::test]
    async fn move_file_refuses_the_mutation_when_the_capture_fails() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("source.txt"), "content\n").unwrap();
        let env = refusing_turn_env(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "move_file",
            r#"{"source":"source.txt","destination":"moved.txt"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert!(
            outcome
                .content
                .contains("checkpoint persistence failed before mutation"),
            "{}",
            outcome.content
        );
        assert!(
            dir.path().join("source.txt").exists(),
            "the move must be refused"
        );
        assert!(!dir.path().join("moved.txt").exists());
    }

    #[tokio::test]
    async fn create_directory_refuses_the_mutation_when_the_capture_fails() {
        let dir = tempfile::tempdir().unwrap();
        let env = refusing_turn_env(dir.path());
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "create_directory",
            r#"{"path":"nested/dir"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert!(
            outcome
                .content
                .contains("checkpoint persistence failed before mutation"),
            "{}",
            outcome.content
        );
        assert!(
            !dir.path().join("nested").exists(),
            "the directory creation must be refused"
        );
    }
}
