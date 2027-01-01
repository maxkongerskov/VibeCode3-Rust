//! Approval, question and patch-review interactions.
//!
//! The engine pauses on a oneshot channel while the host shows a row/card. The
//! protocol commands (`approval.decision`, `question.answer`, `patch.decision`)
//! resolve the matching request id. Cancellation settles every waiter with a
//! fail-closed default so a stopped turn never continues on an unanswered ask.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vibe_protocol::{ApprovalDecision, EventMessage, PatchDecision};

use crate::engine::EventSink;

/// How long an approval row may sit unanswered before the wait settles
/// fail-closed (W6). Bounded because a detached background subagent has
/// no cancel token — only kill_task — so an unanswered Ask would
/// otherwise hang the job, and the turn, forever.
pub const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(600);

/// The settle of one approval wait. `TimedOut` is Deny in effect (the call
/// does not run) but is reported honestly as an expiry — never as a user
/// denial (W6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalSettle {
    Decision(ApprovalDecision),
    /// The idle window expired with no answer.
    TimedOut,
}

#[derive(Default)]
pub struct InteractionDesk {
    approvals: Mutex<HashMap<String, oneshot::Sender<ApprovalDecision>>>,
    questions: Mutex<HashMap<String, oneshot::Sender<String>>>,
    patches: Mutex<HashMap<String, oneshot::Sender<PatchDecision>>>,
    /// Idle approval window override (`None` = `DEFAULT_APPROVAL_TIMEOUT`).
    approval_timeout: Mutex<Option<Duration>>,
}

pub struct ApprovalPrompt<'a> {
    pub tool_name: &'a str,
    pub reason: &'a str,
    pub command: Option<String>,
    pub detail: &'a str,
    pub project_root: &'a Path,
    pub worktree_root: Option<&'a Path>,
    /// Swift `ProtocolV0.ApprovalRequestedEvent.permissionRequestAlreadyEvaluated`:
    /// true when the engine already decided the permission (the sidecar's
    /// browser mutation rows set it — permission was decided by the
    /// project's browsing switch, so the desk must not re-evaluate it).
    pub permission_request_already_evaluated: bool,
}

impl InteractionDesk {
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the idle approval timeout (tests use short windows).
    pub fn set_approval_timeout(&self, timeout: Duration) {
        if let Ok(mut slot) = self.approval_timeout.lock() {
            *slot = Some(timeout);
        }
    }

    /// The effective idle approval window (W6).
    fn approval_timeout(&self) -> Duration {
        match self.approval_timeout.lock() {
            Ok(slot) => slot.unwrap_or(DEFAULT_APPROVAL_TIMEOUT),
            // A poisoned override lock must never disable the bound — the
            // default window still applies.
            Err(_) => DEFAULT_APPROVAL_TIMEOUT,
        }
    }

    pub async fn wait_approval(
        &self,
        sink: &dyn EventSink,
        cancel: &CancellationToken,
        prompt: ApprovalPrompt<'_>,
    ) -> ApprovalSettle {
        let id = Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        if let Ok(mut map) = self.approvals.lock() {
            map.insert(id.clone(), sender);
        }
        sink.emit(EventMessage::ApprovalRequested {
            id: id.clone(),
            tool_name: prompt.tool_name.to_string(),
            reason: prompt.reason.to_string(),
            command: prompt.command.clone(),
            detail: prompt.detail.to_string(),
            project_root: Some(prompt.project_root.to_string_lossy().to_string()),
            worktree_root: prompt
                .worktree_root
                .map(|path| path.to_string_lossy().to_string()),
            permission_request_already_evaluated: prompt.permission_request_already_evaluated,
        });
        let timeout = self.approval_timeout();
        let settle = tokio::select! {
            _ = cancel.cancelled() => ApprovalSettle::Decision(ApprovalDecision::Deny),
            result = receiver => ApprovalSettle::Decision(result.unwrap_or(ApprovalDecision::Deny)),
            // W6: the wait is bounded. Nobody answering (e.g. a detached
            // background subagent whose only stop is kill_task) settles
            // deny fail-closed instead of hanging as a live job forever.
            _ = tokio::time::sleep(timeout) => ApprovalSettle::TimedOut,
        };
        if let Ok(mut map) = self.approvals.lock() {
            map.remove(&id);
        }
        // The expiry is reported honestly: an explicit event says the
        // approval timed out, and the row settles deny — it never gets
        // recorded as the user denying a call they never saw.
        if matches!(settle, ApprovalSettle::TimedOut) {
            sink.emit(EventMessage::Info {
                message: format!(
                    "Approval for '{}' timed out after {}s with no answer — denied (fail-closed).",
                    prompt.tool_name, timeout.as_secs(),
                ),
            });
        }
        let decision = match settle {
            ApprovalSettle::Decision(decision) => decision,
            ApprovalSettle::TimedOut => ApprovalDecision::Deny,
        };
        sink.emit(EventMessage::ApprovalSettled {
            id,
            decision,
        });
        settle
    }

    /// True while any approval/question/patch row is still open. A
    /// poisoned map lock fails closed (busy) so eviction never assumes
    /// a pending row is gone. Settled/timed-out rows are removed, so
    /// only live waits count.
    pub fn has_pending(&self) -> bool {
        // Each map has a distinct sender type; check them individually.
        // A poisoned lock fails closed (busy) so eviction never assumes
        // a pending row is gone.
        let approvals_pending = match self.approvals.lock() {
            Ok(guard) => !guard.is_empty(),
            Err(_) => true,
        };
        let questions_pending = match self.questions.lock() {
            Ok(guard) => !guard.is_empty(),
            Err(_) => true,
        };
        let patches_pending = match self.patches.lock() {
            Ok(guard) => !guard.is_empty(),
            Err(_) => true,
        };
        approvals_pending || questions_pending || patches_pending
    }

    pub fn resolve_approval(&self, id: &str, decision: ApprovalDecision) -> bool {
        let sender = self
            .approvals
            .lock()
            .ok()
            .and_then(|mut map| map.remove(id));
        match sender {
            Some(sender) => sender.send(decision).is_ok(),
            None => false,
        }
    }

    pub async fn ask_question(
        &self,
        sink: &dyn EventSink,
        cancel: &CancellationToken,
        question: &str,
        options: Vec<String>,
    ) -> Option<String> {
        let id = Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        if let Ok(mut map) = self.questions.lock() {
            map.insert(id.clone(), sender);
        }
        sink.emit(EventMessage::QuestionAsked {
            id: id.clone(),
            question: question.to_string(),
            options,
        });
        let answer = tokio::select! {
            // biased: when cancel and an answer are both ready, cancel
            // wins deterministically (T12) instead of tokio picking at
            // random between "cancelled" and "dismissed".
            biased;
            _ = cancel.cancelled() => None,
            result = receiver => result.ok(),
        };
        if let Ok(mut map) = self.questions.lock() {
            map.remove(&id);
        }
        answer
    }

    pub fn answer_question(&self, id: &str, answer: String) -> bool {
        let sender = self
            .questions
            .lock()
            .ok()
            .and_then(|mut map| map.remove(id));
        match sender {
            Some(sender) => sender.send(answer).is_ok(),
            None => false,
        }
    }

    pub async fn review_patch(
        &self,
        sink: &dyn EventSink,
        cancel: &CancellationToken,
        path: &str,
        diff: &str,
    ) -> PatchDecision {
        let id = Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        if let Ok(mut map) = self.patches.lock() {
            map.insert(id.clone(), sender);
        }
        sink.emit(EventMessage::PatchRequested {
            id: id.clone(),
            path: path.to_string(),
            diff: diff.to_string(),
            file_count: 1,
        });
        let decision = tokio::select! {
            _ = cancel.cancelled() => PatchDecision::RejectAll,
            result = receiver => result.unwrap_or(PatchDecision::RejectAll),
        };
        if let Ok(mut map) = self.patches.lock() {
            map.remove(&id);
        }
        sink.emit(EventMessage::PatchSettled {
            id,
            decision,
        });
        decision
    }

    pub fn decide_patch(&self, id: &str, decision: PatchDecision) -> bool {
        let sender = self
            .patches
            .lock()
            .ok()
            .and_then(|mut map| map.remove(id));
        match sender {
            Some(sender) => sender.send(decision).is_ok(),
            None => false,
        }
    }

    /// Resolve every outstanding request fail-closed (turn cancelled / closed).
    pub fn cancel_all(&self) {
        if let Ok(mut map) = self.approvals.lock() {
            for (_, sender) in map.drain() {
                let _ = sender.send(ApprovalDecision::Deny);
            }
        }
        // Questions are settled by dropping the sender: the receiver then
        // yields None deterministically, which tools.rs reports as
        // "cancelled before the user answered" — never as a user dismissal
        // that lets the turn continue (T12). Approvals/patches settle with
        // explicit fail-closed decisions, as before.
        if let Ok(mut map) = self.questions.lock() {
            map.clear();
        }
        if let Ok(mut map) = self.patches.lock() {
            for (_, sender) in map.drain() {
                let _ = sender.send(PatchDecision::RejectAll);
            }
        }
    }
}

fn diff_lines(before: &str, after: &str) -> Vec<(char, String)> {
    let before = before.replace("\r\n", "\n");
    let after = after.replace("\r\n", "\n");
    let mut a: Vec<&str> = before.split('\n').collect();
    let mut b: Vec<&str> = after.split('\n').collect();
    if a.last() == Some(&"") {
        a.pop();
    }
    if b.last() == Some(&"") {
        b.pop();
    }
    if a.len() > 350 || b.len() > 350 {
        let mut out: Vec<(char, String)> = a.into_iter().map(|line| ('-', line.to_string())).collect();
        out.extend(b.into_iter().map(|line| ('+', line.to_string())));
        return out;
    }
    let width = b.len() + 1;
    let mut table = vec![0u32; (a.len() + 1) * width];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            table[i * width + j] = if a[i] == b[j] {
                table[(i + 1) * width + j + 1] + 1
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            out.push((' ', a[i].to_string()));
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            out.push(('-', a[i].to_string()));
            i += 1;
        } else {
            out.push(('+', b[j].to_string()));
            j += 1;
        }
    }
    while i < a.len() {
        out.push(('-', a[i].to_string()));
        i += 1;
    }
    while j < b.len() {
        out.push(('+', b[j].to_string()));
        j += 1;
    }
    out
}

pub fn unified_diff_preview(path: &str, before: &str, after: &str) -> String {
    let lines = diff_lines(before, after);
    let old_count = lines.iter().filter(|(kind, _)| *kind != '+').count();
    let new_count = lines.iter().filter(|(kind, _)| *kind != '-').count();
    let mut out = vec![
        format!("--- a/{path}"),
        format!("+++ b/{path}"),
        format!("@@ -1,{old_count} +1,{new_count} @@"),
    ];
    out.extend(lines.into_iter().map(|(kind, text)| format!("{kind}{text}")));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_preview_reports_changed_lines() {
        let diff = unified_diff_preview("a.txt", "one\ntwo\n", "one\nthree\n");
        assert!(diff.contains("--- a/a.txt"));
        assert!(diff.contains("-two"));
        assert!(diff.contains("+three"));
        assert!(diff.contains(" one"));
    }

    struct CollectingSink(Mutex<Vec<EventMessage>>);
    impl EventSink for CollectingSink {
        fn emit(&self, event: EventMessage) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[tokio::test]
    async fn unanswered_approval_settles_within_a_bound() {
        // W6: wait_approval used to select only over cancel + the
        // receiver. With nobody answering (a detached background
        // subagent has no cancel token — only kill_task) the row hung
        // forever. The wait must be bounded and settle fail-closed with
        // an honest expiry event.
        let desk = InteractionDesk::new();
        desk.set_approval_timeout(Duration::from_millis(50));
        let sink = CollectingSink(Mutex::new(Vec::new()));
        let cancel = CancellationToken::new();
        let prompt = ApprovalPrompt {
            tool_name: "run_shell",
            reason: "Ask for approval — confirm run_shell",
            command: Some("echo hi".into()),
            detail: "test",
            project_root: Path::new("/tmp"),
            worktree_root: None,
            permission_request_already_evaluated: false,
        };
        let settle = desk.wait_approval(&sink, &cancel, prompt).await;
        assert_eq!(settle, ApprovalSettle::TimedOut, "the idle window must expire");

        let events = sink.0.lock().unwrap().clone();
        let id = events
            .iter()
            .find_map(|event| match event {
                EventMessage::ApprovalRequested { id, tool_name, .. } if tool_name == "run_shell" => {
                    Some(id.clone())
                }
                _ => None,
            })
            .expect("approval.requested row");
        // Honest expiry: an Info event says the approval timed out, and
        // the row settles deny — never as a user denial.
        assert!(
            events.iter().any(|event| matches!(
                event,
                EventMessage::Info { message } if message.contains("timed out")
            )),
            "the timeout must raise an explicit expiry event: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            EventMessage::ApprovalSettled { id: settled, decision: ApprovalDecision::Deny }
                if settled == &id
        )));
        // The row is gone: a late answer cannot resurrect it.
        assert!(!desk.resolve_approval(&id, ApprovalDecision::Once));
    }

    #[tokio::test]
    async fn answered_approval_returns_the_user_decision_within_the_bound() {
        // The bound must not break the answered path: a decision that
        // arrives while the row is open settles it verbatim.
        let desk = InteractionDesk::new();
        desk.set_approval_timeout(Duration::from_secs(30));
        let sink = CollectingSink(Mutex::new(Vec::new()));
        let cancel = CancellationToken::new();
        let prompt = ApprovalPrompt {
            tool_name: "run_shell",
            reason: "Ask for approval — confirm run_shell",
            command: Some("echo hi".into()),
            detail: "test",
            project_root: Path::new("/tmp"),
            worktree_root: None,
            permission_request_already_evaluated: false,
        };
        let (settle, ()) = tokio::join!(
            desk.wait_approval(&sink, &cancel, prompt),
            async {
                let id = loop {
                    if let Some(id) = sink.0.lock().unwrap().iter().find_map(|event| match event {
                        EventMessage::ApprovalRequested { id, tool_name, .. }
                            if tool_name == "run_shell" =>
                        {
                            Some(id.clone())
                        }
                        _ => None,
                    }) {
                        break id;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                };
                desk.resolve_approval(&id, ApprovalDecision::Always);
            },
        );
        assert_eq!(
            settle,
            ApprovalSettle::Decision(ApprovalDecision::Always),
            "an answered approval settles with the user's decision"
        );
    }
}
