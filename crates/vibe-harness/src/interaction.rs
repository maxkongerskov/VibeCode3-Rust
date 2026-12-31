//! Approval, question and patch-review interactions.
//!
//! The engine pauses on a oneshot channel while the host shows a row/card. The
//! protocol commands (`approval.decision`, `question.answer`, `patch.decision`)
//! resolve the matching request id. Cancellation settles every waiter with a
//! fail-closed default so a stopped turn never continues on an unanswered ask.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vibe_protocol::{ApprovalDecision, EventMessage, PatchDecision};

use crate::engine::EventSink;

#[derive(Default)]
pub struct InteractionDesk {
    approvals: Mutex<HashMap<String, oneshot::Sender<ApprovalDecision>>>,
    questions: Mutex<HashMap<String, oneshot::Sender<String>>>,
    patches: Mutex<HashMap<String, oneshot::Sender<PatchDecision>>>,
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

    pub async fn wait_approval(
        &self,
        sink: &dyn EventSink,
        cancel: &CancellationToken,
        prompt: ApprovalPrompt<'_>,
    ) -> ApprovalDecision {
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
        let decision = tokio::select! {
            _ = cancel.cancelled() => ApprovalDecision::Deny,
            result = receiver => result.unwrap_or(ApprovalDecision::Deny),
        };
        if let Ok(mut map) = self.approvals.lock() {
            map.remove(&id);
        }
        sink.emit(EventMessage::ApprovalSettled {
            id,
            decision,
        });
        decision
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
        if let Ok(mut map) = self.questions.lock() {
            for (_, sender) in map.drain() {
                let _ = sender.send(String::new());
            }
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
}
