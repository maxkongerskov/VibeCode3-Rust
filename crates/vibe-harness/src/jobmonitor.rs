//! `monitor_jobs` — port of AgentCore `MonitorJobsTool` + `JobMonitor`.
//!
//! Read-only listing of in-app background shell/subagent jobs. Honest by
//! design: not a Grok-style monitor product — no arbitrary process watch,
//! no multi-host streams; only jobs this session's tools registered.

use serde_json::Value;

use crate::jobs::{JobSnapshot, JobStatus};
use crate::tools::{arg_bool, ToolOutcome, ToolRuntime};

pub(crate) async fn tool_monitor_jobs(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let running_only = arg_bool(args, "running_only", true);
    let scoped = arg_bool(args, "conversation_scoped", true);
    let mut entries = if scoped {
        runtime
            .jobs
            .list_snapshots_for_conversation(&runtime.conversation_id)
    } else {
        runtime.jobs.list_snapshots()
    };
    if running_only {
        entries.retain(|snapshot| snapshot.status == JobStatus::Running);
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    ToolOutcome::ok(format_list(&entries, now_ms))
}

/// Swift `JobMonitor.formatList` — human-readable multi-line status. Empty
/// list → an honest empty line (not silence, not product oversell).
pub(crate) fn format_list(entries: &[JobSnapshot], now_ms: u64) -> String {
    const MAX_OUTPUT_CHARS: usize = 160;
    if entries.is_empty() {
        return "Background jobs: none running\n(In-app shell/subagent list only — not a full Grok-style monitor.)".into();
    }

    let count = entries.len();
    let running = entries
        .iter()
        .filter(|snapshot| snapshot.status == JobStatus::Running)
        .count();
    let mut lines = vec![
        format!("Background jobs: {count} listed ({running} running)"),
        "(In-app process list — not a Grok monitor event stream.)".to_string(),
    ];
    for (index, snapshot) in entries.iter().enumerate() {
        let elapsed = format_elapsed(now_ms.saturating_sub(snapshot.started_at_ms) / 1000);
        let short_id: String = snapshot.id.chars().take(8).collect();
        lines.push(format!(
            "{}. {} · {} · {} · id {}",
            index + 1,
            friendly_kind(snapshot),
            friendly_status(snapshot),
            elapsed,
            short_id.to_lowercase()
        ));
        let command = truncate_visible(&snapshot.command, 72);
        if !command.is_empty() {
            lines.push(format!("   {command}"));
        }
        let preview = truncate_visible(&snapshot.output, MAX_OUTPUT_CHARS);
        if !preview.is_empty() {
            lines.push(format!("   … {preview}"));
        }
    }
    lines.join("\n")
}

/// Swift `friendlyKind` / `friendlyStatus` (the timed-out state maps onto
/// failed in this port's job model; killed prints as "stopped").
fn friendly_kind(snapshot: &JobSnapshot) -> &'static str {
    match snapshot.kind {
        crate::jobs::JobKind::Shell => "Shell",
        crate::jobs::JobKind::Subagent => "Subagent",
    }
}

fn friendly_status(snapshot: &JobSnapshot) -> &'static str {
    match snapshot.status {
        JobStatus::Running => "running",
        JobStatus::Completed => "completed",
        JobStatus::Failed => "failed",
        JobStatus::Killed => "stopped",
    }
}

/// Swift `formatElapsed`: `12s`, `3m 05s`, `1h 02m`.
pub(crate) fn format_elapsed(seconds: u64) -> String {
    if seconds < 60 {
        return format!("{seconds}s");
    }
    if seconds < 3600 {
        let minutes = seconds / 60;
        let rest = seconds % 60;
        return format!("{minutes}m {rest:02}s");
    }
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    format!("{hours}h {minutes:02}m")
}

/// Newlines flattened to spaces, trimmed, then capped with an ellipsis
/// (Swift `truncate(_:max:)`).
fn truncate_visible(text: &str, max: usize) -> String {
    let flattened = text.replace('\n', " ").trim().to_string();
    if flattened.chars().count() <= max {
        return flattened;
    }
    let kept: String = flattened.chars().take(max).collect();
    format!("{kept}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::execute_tool;
    use crate::tools::test_support::harness;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn elapsed_and_truncation_copy_helpers() {
        assert_eq!(format_elapsed(0), "0s");
        assert_eq!(format_elapsed(59), "59s");
        assert_eq!(format_elapsed(60), "1m 00s");
        assert_eq!(format_elapsed(185), "3m 05s");
        assert_eq!(format_elapsed(3720), "1h 02m");
        let long = "x".repeat(80);
        assert_eq!(truncate_visible(&long, 72), format!("{}…", "x".repeat(72)));
        assert_eq!(truncate_visible("a\nb  ", 10), "a b");
    }

    #[tokio::test]
    async fn monitor_jobs_lists_real_background_jobs_with_status_lines() {
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let cancel = CancellationToken::new();

        // No jobs yet → the honest empty listing.
        let empty = execute_tool("monitor_jobs", "{}", &env.runtime, &cancel).await;
        assert!(!empty.is_error, "{}", empty.content);
        assert_eq!(
            empty.content,
            "Background jobs: none running\n(In-app shell/subagent list only — not a full Grok-style monitor.)"
        );

        // Real stdio: a background sleep registers through run_shell and is
        // tagged with this conversation.
        let started = execute_tool(
            "run_shell",
            r#"{"command":"sleep 2","background":true}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!started.is_error, "{}", started.content);
        let task_id = started
            .content
            .lines()
            .find_map(|line| line.strip_prefix("task_id: "))
            .expect("task id")
            .trim()
            .to_string();

        let listed = execute_tool("monitor_jobs", "{}", &env.runtime, &cancel).await;
        assert!(!listed.is_error, "{}", listed.content);
        assert!(
            listed
                .content
                .starts_with("Background jobs: 1 listed (1 running)\n(In-app process list — not a Grok monitor event stream.)\n1. Shell · running · "),
            "content: {}",
            listed.content
        );
        assert!(listed.content.contains("· id "), "{}", listed.content);
        assert!(
            listed.content.contains(&format!("id {}", &task_id[..8])),
            "short id must be the task uuid prefix: {}",
            listed.content
        );
        assert!(listed.content.ends_with("   sleep 2"), "{}", listed.content);

        // conversation_scoped=false lists process-wide jobs (same set here).
        let unscoped = execute_tool(
            "monitor_jobs",
            r#"{"conversation_scoped":false}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(
            unscoped.content.contains("1 listed (1 running)"),
            "{}",
            unscoped.content
        );

        // A different conversation scope sees nothing.
        let mut other = harness(dir.path());
        other.runtime.conversation_id = "other-conversation".into();
        let none = execute_tool("monitor_jobs", "{}", &other.runtime, &cancel).await;
        assert!(
            none.content.starts_with("Background jobs: none running"),
            "{}",
            none.content
        );

        // Stop the job; running_only=true hides it, false shows "stopped".
        let killed = execute_tool(
            "kill_task",
            &json!({"task_id": task_id}).to_string(),
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!killed.is_error, "{}", killed.content);
        let running_only = execute_tool("monitor_jobs", "{}", &env.runtime, &cancel).await;
        assert!(
            running_only
                .content
                .starts_with("Background jobs: none running"),
            "{}",
            running_only.content
        );
        let all_history = execute_tool(
            "monitor_jobs",
            r#"{"running_only":false}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(
            all_history
                .content
                .starts_with("Background jobs: 1 listed (0 running)"),
            "{}",
            all_history.content
        );
        assert!(
            all_history.content.contains("1. Shell · stopped · "),
            "{}",
            all_history.content
        );
    }
}
