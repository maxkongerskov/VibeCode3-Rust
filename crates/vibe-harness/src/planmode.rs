//! Plan-mode tools (AgentCore PlanModeTools parity).
//!
//! Port of `Sources/AgentCore/Tools/Builtins/PlanModeTools.swift`:
//! `enter_plan_mode` asks the host to switch the loop into Plan mode and
//! `exit_plan_mode` presents the finished plan for approval. Neither tool
//! mutates the execution mode itself — the mode switch is an *extra* on the
//! tool result that the loop integrator (or the host, via `mode.set`)
//! applies, exactly like Swift's `requestExecutionMode` extras. The VibeCode2
//! sidecar never wires those extras to its own mode state (the mode chip
//! stays user-driven there), so the harness likewise carries them on the
//! outcome without acting on them. The sidecar also configures no
//! `planApprovalReviewer`, so parity means a missing reviewer auto-approves.
//!
//! On approval the tool records the plan twice, like Swift: into the
//! conversation's plan slot (Swift `PlanStore.shared.setPlan`; here the
//! engine's per-conversation plan behind `ToolRuntime::plan`, shared with
//! `create_plan` / `update_todo` / `revise_plan`) and best-effort into the
//! session plan file `<workspace>/.agentos/plans/<conversation>/plan.md`
//! (Swift `ToolContext.sessionPlanFileURL`, defaulting to
//! `ToolAuthorization.sessionPlanURL`).

use std::fs;
use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

use crate::tools::{arg_str, Plan, PlanStatus, PlanStep, ToolOutcome, ToolRuntime};

/// Swift `PlanModeToolExtras` — result extras the loop integrator reads.
pub const REQUEST_EXECUTION_MODE: &str = "request_execution_mode";
pub const PLAN_APPROVED: &str = "plan_approved";

/// Swift `PlanApprovalReviewer`: optional host gate for `exit_plan_mode`.
/// `None` (the default, matching the VibeCode2 sidecar) auto-approves.
#[async_trait]
pub trait PlanApprovalReviewer: Send + Sync {
    async fn approve(&self, plan: &str) -> bool;
}

/// Swift `EnterPlanModeTool.enteredPlanModeContent` — mentions the
/// read-only gate.
const ENTERED_PLAN_MODE_CONTENT: &str = "\
Entered plan mode. You should now focus on exploring the codebase and designing an implementation approach.

In plan mode, you should:
1. Thoroughly explore the codebase to understand existing patterns
2. Identify similar features and architectural approaches
3. Consider multiple approaches and their trade-offs
4. Use ask_user if you need to clarify the approach
5. Design a concrete implementation strategy
6. When ready, use exit_plan_mode to present your plan for approval

Remember: DO NOT write or edit any files yet. This is a read-only exploration and planning phase. Do not run mutating shell commands.";

const PLAN_REQUIRED: &str =
    "Error: `plan` is required — pass the complete implementation plan for approval.";

/// `enter_plan_mode` — Swift `EnterPlanModeTool.execute`: constant result
/// plus the `request_execution_mode: "plan"` extra.
pub fn tool_enter_plan_mode() -> ToolOutcome {
    let mut outcome = ToolOutcome::ok(ENTERED_PLAN_MODE_CONTENT);
    outcome
        .extras
        .insert(REQUEST_EXECUTION_MODE.into(), "plan".into());
    outcome
}

/// `exit_plan_mode` — Swift `ExitPlanModeTool.execute`: require the plan,
/// run the approval reviewer when one is configured, then record the plan.
pub async fn tool_exit_plan_mode(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let plan = match arg_str(args, "plan") {
        Ok(value) => value.trim().to_string(),
        Err(_) => return ToolOutcome::error(PLAN_REQUIRED),
    };
    if plan.is_empty() {
        return ToolOutcome::error(PLAN_REQUIRED);
    }

    // Swift: `var approved = true; if let reviewer … await reviewer.approve`.
    // A declined plan is NOT a tool error — the model stays in plan mode
    // with an empty extras map.
    let mut approved = true;
    if let Some(reviewer) = runtime.plan_approval_reviewer.as_ref() {
        approved = reviewer.approve(&plan).await;
    }
    if !approved {
        return ToolOutcome::ok(
            "The plan was not approved. Stay in plan mode and revise the plan before calling exit_plan_mode again.",
        );
    }

    persist_approved_plan(runtime, &plan);

    let mut outcome = ToolOutcome::ok(format!(
        "The plan was recorded. Start implementing.\n\n{plan}"
    ));
    outcome
        .extras
        .insert(REQUEST_EXECUTION_MODE.into(), "build".into());
    outcome.extras.insert(PLAN_APPROVED.into(), "true".into());
    outcome
}

/// Swift `persistApprovedPlan` — best-effort; a failure must not hide the
/// plan from the model (Swift logs a diagnostics warning and moves on).
fn persist_approved_plan(runtime: &ToolRuntime, plan: &str) {
    // Swift `PlanStore.shared.setPlan(Plan.make(goal: text, todoTexts:
    // ["Implement approved plan"]), …)` — one pending todo.
    let structured = Plan {
        goal: plan.to_string(),
        steps: vec![PlanStep {
            id: 1,
            text: "Implement approved plan".into(),
            status: PlanStatus::Pending,
            result: None,
        }],
    };
    if let Ok(mut slot) = runtime.plan.lock() {
        *slot = Some(structured);
    }

    // Swift `context.sessionPlanFileURL` — the canonical per-conversation
    // plan file under the working directory.
    let path = session_plan_file(runtime);
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let _ = fs::write(&path, plan);
}

/// Swift `ToolAuthorization.sessionPlanURL`:
/// `<workingDirectory>/.agentos/plans/<conversationID>/plan.md`, rooted at
/// the usable workspace (worktree when isolation is on).
fn session_plan_file(runtime: &ToolRuntime) -> PathBuf {
    runtime
        .workspace
        .join(".agentos")
        .join("plans")
        .join(&runtime.conversation_id)
        .join("plan.md")
}

/// Install a fixed-verdict reviewer (tests; mirrors the host installing a
/// reviewer closure in Swift `AgentRunBootstrap`).
pub fn fixed_reviewer(approves: bool) -> Arc<dyn PlanApprovalReviewer> {
    Arc::new(FixedReviewer(approves))
}

struct FixedReviewer(bool);

#[async_trait]
impl PlanApprovalReviewer for FixedReviewer {
    async fn approve(&self, _plan: &str) -> bool {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use crate::tools::execute_tool;
    use crate::tools::test_support::runtime_with_store;

    fn cancel() -> CancellationToken {
        CancellationToken::new()
    }

    fn runtime() -> (tempfile::TempDir, ToolRuntime) {
        let workspace = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let runtime = runtime_with_store(workspace.path(), store.path());
        (workspace, runtime)
    }

    #[tokio::test]
    async fn enter_plan_mode_requests_the_plan_execution_mode() {
        let entered = tool_enter_plan_mode();
        assert!(!entered.is_error);
        assert!(entered
            .content
            .starts_with("Entered plan mode. You should now focus on exploring the codebase"));
        assert!(entered
            .content
            .contains("Remember: DO NOT write or edit any files yet."));
        assert_eq!(
            entered
                .extras
                .get(REQUEST_EXECUTION_MODE)
                .map(String::as_str),
            Some("plan")
        );
        assert!(!entered.extras.contains_key(PLAN_APPROVED));
    }

    #[tokio::test]
    async fn exit_plan_mode_requires_a_plan() {
        let (_workspace, runtime) = runtime();
        let missing = execute_tool("exit_plan_mode", "{}", &runtime, &cancel()).await;
        assert_eq!(missing.content, PLAN_REQUIRED);
        assert!(missing.is_error);

        let empty = execute_tool("exit_plan_mode", r#"{"plan":"   "}"#, &runtime, &cancel()).await;
        assert_eq!(empty.content, PLAN_REQUIRED);
        assert!(empty.is_error);
    }

    #[tokio::test]
    async fn exit_plan_mode_without_reviewer_auto_approves() {
        let (workspace, runtime) = runtime();
        // No reviewer configured — Swift's default and the VibeCode2
        // sidecar's: approve without asking.
        let outcome = execute_tool(
            "exit_plan_mode",
            r#"{"plan":"1. Ship it\n2. Relax"}"#,
            &runtime,
            &cancel(),
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            outcome.content,
            "The plan was recorded. Start implementing.\n\n1. Ship it\n2. Relax"
        );
        assert_eq!(
            outcome
                .extras
                .get(REQUEST_EXECUTION_MODE)
                .map(String::as_str),
            Some("build")
        );
        assert_eq!(
            outcome.extras.get(PLAN_APPROVED).map(String::as_str),
            Some("true")
        );

        // The plan was recorded in the conversation slot…
        let plan = runtime.plan.lock().unwrap().clone().unwrap();
        assert_eq!(plan.goal, "1. Ship it\n2. Relax");
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].text, "Implement approved plan");
        assert_eq!(plan.steps[0].status, PlanStatus::Pending);

        // …and in the session plan file.
        let file = workspace
            .path()
            .join(".agentos")
            .join("plans")
            .join(&runtime.conversation_id)
            .join("plan.md");
        assert_eq!(fs::read_to_string(&file).unwrap(), "1. Ship it\n2. Relax");
    }

    #[tokio::test]
    async fn exit_plan_mode_with_reviewer_approval_succeeds() {
        let (_workspace, mut runtime) = runtime();
        runtime.plan_approval_reviewer = Some(fixed_reviewer(true));

        let outcome = execute_tool(
            "exit_plan_mode",
            r#"{"plan":"Refactor the cron store"}"#,
            &runtime,
            &cancel(),
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            outcome.extras.get(PLAN_APPROVED).map(String::as_str),
            Some("true")
        );
        assert!(runtime.plan.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn exit_plan_mode_without_approval_fails_with_the_swift_message() {
        let (_workspace, mut runtime) = runtime();
        runtime.plan_approval_reviewer = Some(fixed_reviewer(false));

        let outcome = execute_tool(
            "exit_plan_mode",
            r#"{"plan":"Something the user rejects"}"#,
            &runtime,
            &cancel(),
        )
        .await;
        // Swift returns this as a normal (non-error) result with no extras:
        // the model stays in plan mode and revises.
        assert!(!outcome.is_error);
        assert_eq!(
            outcome.content,
            "The plan was not approved. Stay in plan mode and revise the plan before calling exit_plan_mode again."
        );
        assert!(outcome.extras.is_empty());
        // Nothing was recorded.
        assert!(runtime.plan.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn reviewer_sees_the_trimmed_plan() {
        struct Capture(std::sync::Mutex<Vec<String>>);
        #[async_trait]
        impl PlanApprovalReviewer for Capture {
            async fn approve(&self, plan: &str) -> bool {
                self.0.lock().unwrap().push(plan.to_string());
                true
            }
        }
        let seen = std::sync::Arc::new(Capture(std::sync::Mutex::new(Vec::new())));
        let (_workspace, mut runtime) = runtime();
        runtime.plan_approval_reviewer = Some(seen.clone());

        let outcome = execute_tool(
            "exit_plan_mode",
            json!({"plan": "  padded plan  "}).to_string().as_str(),
            &runtime,
            &cancel(),
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        let captured = seen.0.lock().unwrap().clone();
        assert_eq!(captured, vec!["padded plan".to_string()]);
        assert_eq!(
            outcome.content,
            "The plan was recorded. Start implementing.\n\npadded plan"
        );
    }
}
