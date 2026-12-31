//! Conversation compaction for the Rust harness.
//!
//! Matches the boundary model used by VibeCode2/AgentCore: a `[Compacted: ...]`
//! system message marks the start of the active context, older messages stay in
//! the persisted transcript for history/rewind, and only messages from the last
//! boundary onward are sent to the model. Summaries come from the session's own
//! model with no tools, failing open to a deterministic extractive summary.

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vibe_protocol::BackendConfig;

use crate::backend::{stream_completion, ChatRequest};
use crate::conversation::{ChatMessage, Role};

pub const COMPACTED_PREFIX: &str = "[Compacted: ";
pub const MAX_RETENTION_TOKENS: usize = 15_000;

/// First index of the active context: the last `[Compacted: ...]` marker, or 0.
pub fn active_start(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .rposition(|message| message.role == Role::System && message.content.starts_with(COMPACTED_PREFIX))
        .unwrap_or(0)
}

pub fn active_messages(messages: &[ChatMessage]) -> &[ChatMessage] {
    &messages[active_start(messages)..]
}

pub fn estimate_message_tokens(message: &ChatMessage) -> usize {
    let mut chars = message.content.chars().count() + 24;
    for call in &message.tool_calls {
        chars += call.name.chars().count() + call.arguments.chars().count() + 24;
    }
    if let Some(reasoning) = &message.reasoning_content {
        chars += reasoning.chars().count();
    }
    (chars / 4).max(1)
}

pub fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

pub fn trigger_tokens(context_window: i64) -> usize {
    let window = context_window.max(2048) as usize;
    let percent = if window <= 16_384 { 70 } else { 80 };
    (window * percent / 100).max(1)
}

pub fn prepare_tokens(context_window: i64) -> usize {
    (trigger_tokens(context_window) * 60 / 100).max(1)
}

pub fn retention_tokens(context_window: i64) -> usize {
    let window = context_window.max(2048) as usize;
    (window / 3).clamp(512, MAX_RETENTION_TOKENS)
}

/// How much the active context may grow past a held summary's summarized
/// prefix before that summary is stale (Swift `CompactionPolicy
/// .maxGrowthTokens`: 45% of the trigger).
pub fn max_growth_tokens(context_window: i64) -> usize {
    (trigger_tokens(context_window) * 45 / 100).max(1)
}

/// A summary generated ahead of time and held until compaction is due
/// (Swift `HeldCompactionSummary`). The Rust session state is per-session,
/// so the Swift `sessionId` member is implicit here.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldCompactionSummary {
    /// Id of the first message of the active context at generation time
    /// (`None` when the conversation had no active messages).
    pub active_start_id: Option<String>,
    /// The summarized prefix's message count — the future cut index into
    /// the active slice.
    pub prefix_count: usize,
    /// Id of the prefix's last message — the fingerprint that must still
    /// match when the summary is swapped in.
    pub prefix_last_id: String,
    /// The pre-generated summary text.
    pub summary: String,
    /// Messages the compaction boundary will drop (= `prefix_count`).
    pub dropped_count: usize,
}

impl HeldCompactionSummary {
    /// The held summary may be swapped in without re-summarizing only when
    /// its prefix is still the conversation's prefix: same active-start
    /// message, prefix intact (same last message id), at least one newer
    /// message, and growth since the summary stayed within the budget
    /// (Swift `applyBackgroundCompactionIfDue`'s held-summary guard).
    pub fn is_valid_for(&self, messages: &[ChatMessage], context_window: i64) -> bool {
        if self.prefix_count == 0 {
            return false;
        }
        // W11: `dropped_count` is dead weight unless it agrees with the
        // prefix it describes (the swap-in cuts at `prefix_count`); a
        // mismatch means the held record is corrupt — never swap it in.
        if self.dropped_count != self.prefix_count {
            return false;
        }
        let active = active_messages(messages);
        if active.len() <= self.prefix_count {
            return false;
        }
        if active.first().map(|message| message.id.as_str()) != self.active_start_id.as_deref() {
            return false;
        }
        if active[self.prefix_count - 1].id != self.prefix_last_id {
            return false;
        }
        estimate_tokens(&active[self.prefix_count..]) <= max_growth_tokens(context_window)
    }
}

/// Pick a safe cut point in `active` returning `(cut_index, dropped_count)`.
/// The prefix becomes the summary; the suffix stays verbatim. Cuts never split
/// an assistant tool-call message from its tool results.
pub fn safe_cut_index(
    active: &[ChatMessage],
    keep_recent: usize,
    retention_budget_tokens: usize,
) -> Option<usize> {
    let len = active.len();
    if len <= 2 {
        return None;
    }
    let keep = keep_recent.max(1).min(len.saturating_sub(1));
    let mut cut = len - keep;
    let mut suffix_tokens: usize = active[cut..].iter().map(estimate_message_tokens).sum();
    while cut > 1 && suffix_tokens < retention_budget_tokens {
        cut -= 1;
        suffix_tokens += estimate_message_tokens(&active[cut]);
    }
    let valid = |candidate: usize| -> bool {
        if candidate == 0 || candidate >= len {
            return false;
        }
        // Never leave a tool result orphaned at the start of the kept suffix.
        if active[candidate].role == Role::Tool {
            return false;
        }
        // Never end the summarized prefix on an assistant tool_calls message
        // whose tool results live in the kept suffix.
        let previous = &active[candidate - 1];
        if previous.role == Role::Assistant && !previous.tool_calls.is_empty() {
            return false;
        }
        true
    };
    // Prefer a user-message boundary (keeping more recent context) when one is
    // available and valid; never leave a tool result orphaned.
    if valid(cut) && active[cut].role == Role::User {
        return Some(cut);
    }
    for candidate in (1..cut).rev() {
        if valid(candidate) && active[candidate].role == Role::User {
            return Some(candidate);
        }
    }
    for candidate in cut..len {
        if valid(candidate) && active[candidate].role == Role::User {
            return Some(candidate);
        }
    }
    if valid(cut) {
        return Some(cut);
    }
    for candidate in (1..len).rev() {
        if valid(candidate) {
            return Some(candidate);
        }
    }
    None
}

fn clip_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Deterministic fail-open summary used when the model summarizer errors or
/// returns nothing. It never invents state; it only extracts what messages say.
pub fn extractive_summary(messages: &[ChatMessage]) -> String {
    let mut goals: Vec<String> = Vec::new();
    let mut work: Vec<String> = Vec::new();
    let mut tools: Vec<String> = Vec::new();
    let mut commands: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for message in messages {
        if message.is_wire_only_system_reminder() {
            continue;
        }
        let content = one_line(&message.content);
        match message.role {
            Role::User => {
                if !content.is_empty() && goals.len() < 8 {
                    goals.push(format!("- {}", clip_chars(&content, 360)));
                }
            }
            Role::Assistant => {
                for call in &message.tool_calls {
                    let args: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
                    let path = args
                        .get("path")
                        .or_else(|| args.get("file_path"))
                        .and_then(Value::as_str);
                    let command = args.get("command").and_then(Value::as_str);
                    if let Some(command) = command {
                        if commands.len() < 12 {
                            commands.push(format!("- `{}`: {}", call.name, clip_chars(&one_line(command), 240)));
                        }
                    }
                    let entry = match path {
                        Some(path) => format!("- `{}` {}", call.name, clip_chars(path, 240)),
                        None => format!("- `{}`", call.name),
                    };
                    if tools.len() < 16 && !tools.contains(&entry) {
                        tools.push(entry);
                    }
                }
                if !content.is_empty() && !content.starts_with("[Compacted: ") && work.len() < 10 {
                    work.push(format!("- {}", clip_chars(&content, 420)));
                }
            }
            Role::Tool => {
                if !content.is_empty()
                    && (content.to_lowercase().contains("error")
                        || content.starts_with("Tool error")
                        || content.contains("exit 1")
                        || content.contains("denied"))
                    && errors.len() < 8
                {
                    errors.push(format!("- {}", clip_chars(&content, 320)));
                }
            }
            Role::System => {}
        }
    }
    if goals.is_empty() && work.is_empty() && tools.is_empty() {
        return "Earlier conversation contained no extractable user requests, decisions or tool results.".into();
    }
    let mut out = String::new();
    let mut section = |title: &str, items: &[String]| {
        if items.is_empty() {
            return;
        }
        out.push_str(&format!("## {title}\n"));
        for item in items {
            out.push_str(item);
            out.push('\n');
        }
        out.push('\n');
    };
    section("User objective / requests", &goals);
    section("Work completed or stated", &work);
    section("Files and tools touched", &tools);
    section("Commands run", &commands);
    section("Errors / blockers seen", &errors);
    out.push_str("## Continuation\n");
    out.push_str("- Continue from the current workspace state; verify before claiming completion.\n");
    out.trim().to_string()
}

/// Render the earlier conversation for the summarizer prompt, bounded while
/// keeping both the start and the most recent part.
pub fn render_transcript(messages: &[ChatMessage], max_chars: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for message in messages {
        if message.is_wire_only_system_reminder() {
            continue;
        }
        let role = match message.role {
            Role::System => "SYSTEM",
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            Role::Tool => "TOOL",
        };
        if message.role == Role::Assistant && !message.tool_calls.is_empty() {
            let calls = message
                .tool_calls
                .iter()
                .map(|call| format!("{}({})", call.name, clip_chars(&call.arguments, 400)))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("[{role} tool calls] {calls}"));
        }
        let content = message.content.trim();
        if !content.is_empty() {
            lines.push(format!("[{role}] {}", clip_chars(content, 1600)));
        }
    }
    let joined = lines.join("\n");
    let count = joined.chars().count();
    if count <= max_chars {
        return joined;
    }
    let half = (max_chars / 2).max(1);
    let start: String = joined.chars().take(half).collect();
    let tail: String = joined.chars().skip(count - half).collect();
    format!("{start}\n…[middle omitted for size]…\n{tail}")
}

pub async fn summarize_with_model(
    client: &reqwest::Client,
    backend: &BackendConfig,
    model_id: &str,
    context_window: i64,
    messages: &[ChatMessage],
) -> Option<String> {
    let context = context_window.max(2048);
    let max_chars = (context * 2).clamp(4000, 60_000) as usize;
    let transcript = render_transcript(messages, max_chars);
    let system = "# VibeCode3 compaction summary\nYou are summarizing an earlier coding-agent conversation so work can continue after context compaction.\nRespond with plain text only. Do not call tools. Preserve the user's objective, requirements, decisions, files and paths, commands, verification results, errors, blockers, pending tasks and next step. Never invent anything not present.";
    let user = format!("Summarize the following earlier conversation:\n\n{transcript}");
    let mut request = ChatRequest::new(
        model_id,
        system,
        vec![ChatMessage::user(user)],
        Vec::new(),
    );
    request.temperature = 0.2;
    request.top_p = 0.9;
    request.max_tokens = Some((context / 8).clamp(512, 2048) as u32);
    let cancel = CancellationToken::new();
    let mut ignore = |_delta: crate::backend::StreamDelta| {};
    match stream_completion(client, backend, &request, &cancel, &mut ignore).await {
        Ok(completion) => {
            let summary = completion.content.trim();
            if summary.is_empty() {
                None
            } else {
                Some(summary.to_string())
            }
        }
        Err(_) => None,
    }
}

pub struct CompactionResult {
    pub messages: Vec<ChatMessage>,
    pub summary: String,
    pub summary_preview: String,
    pub dropped: usize,
    pub boundary_message_id: String,
}

/// Apply a compaction summary to a full conversation history. `cut` is an index
/// into the active slice; older messages stay in the array for history while
/// the new `[Compacted: ...]` system message becomes the active boundary.
///
/// W11: an out-of-range `cut` (a rewind between compute and apply) is a
/// corrupt boundary, not something to clamp — clamping would summarize the
/// entire active context. The call is refused: the history is returned
/// unchanged and nothing drops, so a stale cut can never silently rewrite
/// the conversation.
pub fn apply_compaction(
    messages: &[ChatMessage],
    cut: usize,
    summary_text: &str,
) -> CompactionResult {
    let start = active_start(messages);
    let active_len = messages.len().saturating_sub(start);
    if cut > active_len {
        return CompactionResult {
            messages: messages.to_vec(),
            summary: summary_text.to_string(),
            summary_preview: summary_text.chars().take(240).collect(),
            dropped: 0,
            boundary_message_id: String::new(),
        };
    }
    let mut boundary = ChatMessage::system(format!("{COMPACTED_PREFIX}{summary_text}]"));
    boundary.id = Uuid::new_v4().to_string();
    let mut next = Vec::with_capacity(messages.len() + 1);
    next.extend(messages[..start + cut].iter().cloned());
    next.push(boundary.clone());
    next.extend(messages[start + cut..].iter().cloned());
    let preview: String = summary_text.chars().take(240).collect();
    CompactionResult {
        messages: next,
        summary: summary_text.to_string(),
        summary_preview: preview,
        dropped: cut,
        boundary_message_id: boundary.id,
    }
}

/// Summarize older active messages and apply the boundary. Returns `None` when
/// there is not enough active history to compact.
pub async fn compact_history(
    client: &reqwest::Client,
    backend: &BackendConfig,
    model_id: &str,
    context_window: i64,
    messages: &[ChatMessage],
    focus: Option<&str>,
) -> Option<CompactionResult> {
    let active = active_messages(messages);
    let cut = safe_cut_index(active, 6, retention_tokens(context_window))?;
    let prefix = &active[..cut];
    let summary = summarize_with_model(client, backend, model_id, context_window, prefix)
        .await
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| extractive_summary(prefix));
    let summary_text = match focus.map(str::trim).filter(|text| !text.is_empty()) {
        Some(focus) => format!(
            "User asked to preserve: {}\n\n{}",
            clip_chars(focus, 4000),
            summary
        ),
        None => summary,
    };
    Some(apply_compaction(messages, cut, &summary_text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_boundary_limits_context_and_preserves_history() {
        let mut messages = vec![
            ChatMessage::user("old request"),
            ChatMessage::assistant("old answer"),
        ];
        let compacted = apply_compaction(&messages, 1, "summary text");
        assert_eq!(compacted.dropped, 1);
        assert!(compacted.messages[1].content.starts_with("[Compacted: summary text]"));
        // Old prefix stays in the full array; active messages start at the marker.
        assert_eq!(compacted.messages.len(), messages.len() + 1);
        assert!(active_messages(&compacted.messages)[0]
            .content
            .starts_with("[Compacted: "));
        assert_eq!(active_messages(&compacted.messages).len(), 2);
        messages.clear();
    }

    #[test]
    fn cut_never_orphans_tool_results() {
        let tool_call = |id: &str| ChatMessage {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![crate::conversation::ToolCallInvocation {
                id: id.into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
            ..ChatMessage::assistant("")
        };
        let mut messages = vec![
            ChatMessage::user("task 1"),
            tool_call("c1"),
            ChatMessage::tool("c1", "result"),
            ChatMessage::user("task 2"),
            ChatMessage::assistant("answer"),
        ];
        let cut = safe_cut_index(&messages, 1, 0).unwrap();
        assert_eq!(messages[cut].role, Role::User);
        assert_ne!(messages[cut].role, Role::Tool);
        let previous = &messages[cut - 1];
        assert!(!(previous.role == Role::Assistant && !previous.tool_calls.is_empty()));
        let summary = extractive_summary(&messages[..cut]);
        assert!(summary.contains("task 1"));
        let _ = &mut messages;
    }

    #[test]
    fn extractive_summary_is_bounded_and_never_invents() {
        let messages = vec![
            ChatMessage::user("Build the thing"),
            ChatMessage {
                role: Role::Assistant,
                content: String::new(),
                tool_calls: vec![crate::conversation::ToolCallInvocation {
                    id: "c1".into(),
                    name: "run_shell".into(),
                    arguments: "{\"command\":\"npm run check\"}".into(),
                }],
                ..ChatMessage::assistant("")
            },
            ChatMessage::tool("c1", "Tool error: exit 1"),
        ];
        let summary = extractive_summary(&messages);
        assert!(summary.contains("Build the thing"));
        assert!(summary.contains("npm run check"));
        assert!(summary.contains("Errors"));
        assert!(summary.len() < 5000);
    }

    #[test]
    fn compaction_budgets_match_the_swift_policy() {
        // Large windows: trigger at 80%, retention at one third capped to 15k.
        assert_eq!(trigger_tokens(32_768), 26_214);
        assert_eq!(prepare_tokens(32_768), 15_728);
        assert_eq!(retention_tokens(32_768), 10_922);
        assert_eq!(max_growth_tokens(32_768), 11_796);
        // Small windows: trigger at 70%, retention at one third of the
        // (floored 2048-token) window.
        assert_eq!(trigger_tokens(8_192), 5_734);
        assert_eq!(prepare_tokens(8_192), 3_440);
        assert_eq!(retention_tokens(8_192), 2_730);
        assert_eq!(max_growth_tokens(8_192), 2_580);
        // Degenerate windows clamp instead of collapsing to zero.
        assert_eq!(trigger_tokens(1_000), 1_433);
        assert_eq!(prepare_tokens(1_000), 859);
        assert_eq!(retention_tokens(1_000), 682);
        assert_eq!(max_growth_tokens(1_000), 644);
    }

    fn seeded_history(count: usize, chars: usize) -> Vec<ChatMessage> {
        (0..count)
            .map(|index| {
                let role = if index % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                };
                ChatMessage::new(role, "x".repeat(chars))
            })
            .collect()
    }

    #[test]
    fn held_summary_swaps_in_only_while_its_prefix_is_intact() {
        let context = 32_768;
        let history = seeded_history(40, 200);
        let prefix_count = 12;
        let held = HeldCompactionSummary {
            active_start_id: history.first().map(|message| message.id.clone()),
            prefix_count,
            prefix_last_id: history[prefix_count - 1].id.clone(),
            summary: "pre-generated".into(),
            dropped_count: prefix_count,
        };
        // Same prefix, newer messages within the growth budget: reusable.
        let mut messages = history.clone();
        messages.push(ChatMessage::user("new work"));
        assert!(held.is_valid_for(&messages, context));
        // The summary legitimately describes the very history it was cut from.
        assert!(held.is_valid_for(&history, context));

        // A conversation truncated to exactly the summarized prefix (or
        // shorter) has nothing to keep behind a boundary.
        let truncated: Vec<ChatMessage> = history[..prefix_count].to_vec();
        assert!(!held.is_valid_for(&truncated, context));
        // Empty conversations never match.
        assert!(!held.is_valid_for(&[], context));

        // A different active start (e.g. after a fresh compaction boundary
        // or a rewind that dropped the head) invalidates the fingerprint.
        let mut moved = history.clone();
        moved.remove(0);
        moved.push(ChatMessage::user("new work"));
        assert!(!held.is_valid_for(&moved, context));

        // An edited/rewritten prefix breaks the last-message fingerprint.
        let mut edited = history.clone();
        edited[prefix_count - 1] = ChatMessage::assistant("rewritten");
        edited.push(ChatMessage::user("new work"));
        assert!(!held.is_valid_for(&edited, context));

        // Growth past the max-growth budget makes the summary stale; the
        // trigger check then falls back to summarizing fresh.
        let mut grown = history.clone();
        grown.push(ChatMessage::user(
            "y".repeat(max_growth_tokens(context) * 4),
        ));
        assert!(!held.is_valid_for(&grown, context));

        // A compaction boundary before the prefix moves the active start.
        let mut compacted = vec![ChatMessage::system("[Compacted: earlier]")];
        compacted.extend(history.clone());
        compacted.push(ChatMessage::user("new work"));
        assert!(!held.is_valid_for(&compacted, context));
    }

    #[test]
    fn held_summary_with_mismatched_dropped_count_is_discarded() {
        // W11: `dropped_count` is dead weight unless it agrees with
        // `prefix_count` (the swap-in cuts at prefix_count). A summary
        // claiming a different drop count is corrupt and must never be
        // applied — a rewind between compute and apply could otherwise
        // describe a boundary that was never computed.
        let context = 32_768;
        let history = seeded_history(40, 200);
        let prefix_count = 12;
        let held = HeldCompactionSummary {
            active_start_id: history.first().map(|message| message.id.clone()),
            prefix_count,
            prefix_last_id: history[prefix_count - 1].id.clone(),
            summary: "pre-generated".into(),
            dropped_count: prefix_count + 1,
        };
        let mut messages = history.clone();
        messages.push(ChatMessage::user("new work"));
        assert!(
            !held.is_valid_for(&messages, context),
            "a dropped_count/prefix_count mismatch must invalidate the held summary (W11)"
        );
    }

    #[test]
    fn out_of_range_cut_does_not_summarize_everything() {
        // W11: apply_compaction used to silently clamp an out-of-range
        // cut, collapsing the whole active context into the boundary —
        // the exact lie a rewind between compute and apply would produce.
        let messages = seeded_history(6, 50);
        let result = apply_compaction(&messages, 100, "everything");
        assert!(
            active_messages(&result.messages).len() > 1,
            "an out-of-range cut must not collapse the whole active context into the boundary (W11): {:?}",
            active_messages(&result.messages).len()
        );
    }
}
