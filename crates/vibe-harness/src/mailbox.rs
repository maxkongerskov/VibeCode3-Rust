//! `send_message` — port of AgentCore `SendMessageTool` + `AgentMailbox`.
//!
//! Parent → child inbox (`agent_<uuid>`). This tool only writes: messages
//! queue in the shared mailbox (with optional JSON-per-agent disk
//! persistence), and a completed target is flagged for background resume.
//! A wave-2 subagent runner drains the inbox; nothing here reads it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::tools::{arg_opt_str, ToolOutcome, ToolRuntime};

/// Swift `AgentMailbox.extrasResumeKey` — set on tool results that asked a
/// completed agent to resume in the background.
pub const EXTRAS_RESUME_KEY: &str = "mailbox_resume";

pub const MAX_TO_LENGTH: usize = 200;
pub const MAX_SUMMARY_LENGTH: usize = 200;
pub const MAX_MESSAGE_LENGTH: usize = 20_000;

/// One queued note from a parent (or another agent) to `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessage {
    pub id: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub summary: String,
    pub message: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendResult {
    pub message: AgentMessage,
    /// True when the target was already marked completed (resume requested).
    pub resume_requested: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentMailboxState {
    pub messages: Vec<AgentMessage>,
    pub completed: bool,
    pub resume_requested: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedBox {
    #[serde(rename = "agentId")]
    agent_id: String,
    messages: Vec<AgentMessage>,
    completed: bool,
    #[serde(rename = "resumeRequested")]
    resume_requested: bool,
}

#[derive(Default)]
struct Inner {
    boxes: HashMap<String, PersistedBox>,
    disk_root: Option<PathBuf>,
}

/// Inter-agent inbox. Thread-safe via an internal mutex (Swift: actor).
#[derive(Default)]
pub struct AgentMailbox {
    inner: Mutex<Inner>,
}

static SHARED: OnceLock<AgentMailbox> = OnceLock::new();

/// Swift `AgentMailbox.shared` — the process-wide inbox the tool writes to.
pub fn shared_mailbox() -> &'static AgentMailbox {
    SHARED.get_or_init(AgentMailbox::new)
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Swift `UUID(uuidString:)` only accepts the canonical 8-4-4-4-12 hyphenated
/// form; mirror that before auto-prefixing bare UUIDs with `agent_`.
fn is_canonical_uuid(text: &str) -> bool {
    text.len() == 36
        && [8usize, 13, 18, 23]
            .iter()
            .all(|index| text.as_bytes()[*index] == b'-')
        && Uuid::parse_str(text).is_ok()
}

/// Swift `AgentMailbox.normalizeAgentId`: trim; prefix a bare UUID with
/// `agent_`.
pub fn normalize_agent_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if is_canonical_uuid(trimmed) {
        return format!("agent_{}", trimmed.to_lowercase());
    }
    trimmed.to_string()
}

/// Swift `AgentMailbox.makeAgentId`: `agent_` + lowercased UUID.
pub fn make_agent_id() -> String {
    format!("agent_{}", Uuid::new_v4())
}

/// Swift's on-disk file name: alphanumerics plus `_`, `-`, `.` survive;
/// everything else collapses to `_`.
fn file_name_for(agent_id: &str) -> String {
    let sanitized: String = agent_id
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{sanitized}.json")
}

impl AgentMailbox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_disk_root(root: PathBuf) -> Self {
        let mailbox = Self::new();
        mailbox.set_disk_root(root);
        mailbox
    }

    /// Enable or move optional JSON persistence (`<root>/<agentId>.json`).
    /// Disk boxes merge over in-memory state, like Swift.
    pub fn set_disk_root(&self, root: PathBuf) {
        let mut inner = self.lock();
        inner.disk_root = Some(root.clone());
        for (agent_id, loaded) in Self::load_all(&root) {
            inner.boxes.insert(agent_id, loaded);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A poisoned mailbox lock means a concurrent writer panicked mid-
        // update; recover with fresh state rather than poisoning every tool
        // call afterwards.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queue a message. If the target is marked completed, sets the resume
    /// flag on the box.
    pub fn send(&self, to: &str, summary: &str, message: &str, from: Option<&str>) -> SendResult {
        let agent_id = normalize_agent_id(to);
        let item = AgentMessage {
            id: Uuid::new_v4().to_string(),
            to: agent_id.clone(),
            from: from.and_then(non_empty),
            summary: summary.trim().to_string(),
            message: message.to_string(),
            created_at: now_iso(),
        };
        let mut inner = self.lock();
        let disk_root = inner.disk_root.clone();
        let entry = inner
            .boxes
            .entry(agent_id.clone())
            .or_insert_with(|| PersistedBox {
                agent_id: agent_id.clone(),
                messages: Vec::new(),
                completed: false,
                resume_requested: false,
            });
        entry.messages.push(item.clone());
        if entry.completed {
            entry.resume_requested = true;
        }
        let resume_requested = entry.resume_requested;
        let box_state = entry.clone();
        drop(inner);
        Self::write_box(&disk_root, &box_state);
        SendResult {
            message: item,
            resume_requested,
        }
    }

    /// Pop and return pending messages (completion / resume flags stay).
    pub fn drain(&self, agent_id: &str) -> Vec<AgentMessage> {
        let id = normalize_agent_id(agent_id);
        let mut inner = self.lock();
        let disk_root = inner.disk_root.clone();
        let Some(entry) = inner.boxes.get_mut(&id) else {
            return Vec::new();
        };
        if entry.messages.is_empty() {
            return Vec::new();
        }
        let out = std::mem::take(&mut entry.messages);
        let box_state = entry.clone();
        drop(inner);
        Self::write_box(&disk_root, &box_state);
        out
    }

    pub fn peek(&self, agent_id: &str) -> Vec<AgentMessage> {
        self.state(agent_id).messages
    }

    pub fn state(&self, agent_id: &str) -> AgentMailboxState {
        let id = normalize_agent_id(agent_id);
        let inner = self.lock();
        inner
            .boxes
            .get(&id)
            .map(|entry| AgentMailboxState {
                messages: entry.messages.clone(),
                completed: entry.completed,
                resume_requested: entry.resume_requested,
            })
            .unwrap_or_default()
    }

    pub fn resume_requested(&self, agent_id: &str) -> bool {
        self.state(agent_id).resume_requested
    }

    pub fn is_completed(&self, agent_id: &str) -> bool {
        self.state(agent_id).completed
    }

    pub fn mark_completed(&self, agent_id: &str) {
        self.set_completed(agent_id, true);
    }

    pub fn mark_running(&self, agent_id: &str) {
        self.set_completed(agent_id, false);
        self.clear_resume_requested(agent_id);
    }

    pub fn set_completed(&self, agent_id: &str, completed: bool) {
        let id = normalize_agent_id(agent_id);
        let mut inner = self.lock();
        let disk_root = inner.disk_root.clone();
        let entry = inner
            .boxes
            .entry(id.clone())
            .or_insert_with(|| PersistedBox {
                agent_id: id.clone(),
                messages: Vec::new(),
                completed: false,
                resume_requested: false,
            });
        entry.completed = completed;
        let box_state = entry.clone();
        drop(inner);
        Self::write_box(&disk_root, &box_state);
    }

    pub fn clear_resume_requested(&self, agent_id: &str) {
        let id = normalize_agent_id(agent_id);
        let mut inner = self.lock();
        let disk_root = inner.disk_root.clone();
        let Some(entry) = inner.boxes.get_mut(&id) else {
            return;
        };
        if !entry.resume_requested {
            return;
        }
        entry.resume_requested = false;
        let box_state = entry.clone();
        drop(inner);
        Self::write_box(&disk_root, &box_state);
    }

    /// Return and clear the resume flag (a wave-2 spawn consumes it).
    pub fn consume_resume_request(&self, agent_id: &str) -> bool {
        let id = normalize_agent_id(agent_id);
        let mut inner = self.lock();
        let disk_root = inner.disk_root.clone();
        let Some(entry) = inner.boxes.get_mut(&id) else {
            return false;
        };
        if !entry.resume_requested {
            return false;
        }
        entry.resume_requested = false;
        let box_state = entry.clone();
        drop(inner);
        Self::write_box(&disk_root, &box_state);
        true
    }

    /// Drop all in-memory boxes and any persisted JSON files.
    pub fn reset(&self) {
        let mut inner = self.lock();
        let disk_root = inner.disk_root.clone();
        inner.boxes.clear();
        drop(inner);
        if let Some(root) = disk_root {
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
        }
    }

    fn load_all(root: &PathBuf) -> HashMap<String, PersistedBox> {
        let mut out = HashMap::new();
        let Ok(entries) = std::fs::read_dir(root) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(persisted) = serde_json::from_str::<PersistedBox>(&text) else {
                continue;
            };
            out.insert(persisted.agent_id.clone(), persisted);
        }
        out
    }

    fn write_box(disk_root: &Option<PathBuf>, box_state: &PersistedBox) {
        let Some(root) = disk_root else {
            return;
        };
        let Ok(text) = serde_json::to_string_pretty(box_state) else {
            return;
        };
        if std::fs::create_dir_all(root).is_err() {
            return;
        }
        let path = root.join(file_name_for(&box_state.agent_id));
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, format!("{text}\n")).is_err() {
            return;
        }
        let _ = std::fs::rename(&tmp, &path);
    }
}

// ───────────────────────────── the tool entry ──────────────────────────────

pub(crate) async fn tool_send_message(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let to = arg_opt_str(args, "to").map(str::trim).unwrap_or("");
    let summary = arg_opt_str(args, "summary").map(str::trim).unwrap_or("");
    let message = arg_opt_str(args, "message").map(str::trim).unwrap_or("");

    if to.is_empty() {
        return ToolOutcome::error("send_message: 'to' (agent id) is required.");
    }
    if to.chars().count() > MAX_TO_LENGTH {
        return ToolOutcome::error(format!(
            "send_message: 'to' exceeds {MAX_TO_LENGTH} characters."
        ));
    }
    if summary.is_empty() {
        return ToolOutcome::error("send_message: 'summary' is required (5-10 words).");
    }
    if summary.chars().count() > MAX_SUMMARY_LENGTH {
        return ToolOutcome::error(format!(
            "send_message: 'summary' exceeds {MAX_SUMMARY_LENGTH} characters."
        ));
    }
    if message.is_empty() {
        return ToolOutcome::error("send_message: 'message' is required.");
    }
    if message.chars().count() > MAX_MESSAGE_LENGTH {
        return ToolOutcome::error(format!(
            "send_message: 'message' exceeds {MAX_MESSAGE_LENGTH} characters."
        ));
    }

    // Swift: `context.conversationID.uuidString.lowercased()` — the current
    // conversation is the sender.
    let from = non_empty(&runtime.conversation_id.to_lowercase());
    let sent = shared_mailbox().send(to, summary, message, from.as_deref());
    let delivery = if sent.resume_requested {
        "resumed_background"
    } else {
        "queued"
    };
    let mut lines = vec![
        format!("Message queued for {}.", sent.message.to),
        format!("delivery: {delivery}"),
        format!("summary: {summary}"),
    ];
    if sent.resume_requested {
        lines.push("Completed agent marked for background resume.".into());
    }
    let mut outcome = ToolOutcome::ok(lines.join("\n"));
    if sent.resume_requested {
        outcome
            .extras
            .insert(EXTRAS_RESUME_KEY.into(), "true".into());
    }
    outcome
}

// ─────────────────────────────── tests ─────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::execute_tool;
    use crate::tools::test_support::harness;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn send_message_validates_queues_and_flags_resume() {
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let cancel = CancellationToken::new();

        // Validation errors carry Swift's exact texts.
        for (args, expected) in [
            (
                r#"{"to":"","summary":"s","message":"m"}"#,
                "send_message: 'to' (agent id) is required.",
            ),
            (
                r#"{"summary":"s","message":"m"}"#,
                "send_message: 'to' (agent id) is required.",
            ),
            (
                r#"{"to":"agent_x","summary":"","message":"m"}"#,
                "send_message: 'summary' is required (5-10 words).",
            ),
            (
                r#"{"to":"agent_x","summary":"s","message":""}"#,
                "send_message: 'message' is required.",
            ),
        ] {
            let outcome = execute_tool("send_message", args, &env.runtime, &cancel).await;
            assert!(outcome.is_error, "{args}");
            assert_eq!(outcome.content, expected);
        }
        let outcome = execute_tool(
            "send_message",
            &serde_json::json!({
                "to": "x".repeat(201),
                "summary": "s",
                "message": "m"
            })
            .to_string(),
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            "send_message: 'to' exceeds 200 characters."
        );

        // Fresh agent per test run: the shared mailbox is process-global and
        // tests run in parallel, so never reuse ids across tests.
        let agent_id = make_agent_id();
        let queued = execute_tool(
            "send_message",
            &serde_json::json!({
                "to": agent_id,
                "summary": "status ping",
                "message": "Any progress on the parser?"
            })
            .to_string(),
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!queued.is_error, "{}", queued.content);
        assert_eq!(
            queued.content,
            format!("Message queued for {agent_id}.\ndelivery: queued\nsummary: status ping")
        );
        assert!(queued.extras.is_empty());
        let state = shared_mailbox().state(&agent_id);
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].summary, "status ping");
        assert_eq!(state.messages[0].from.as_deref(), Some("test-conversation"));
        assert!(!state.completed);

        // A completed target flips delivery to a background resume.
        shared_mailbox().mark_completed(&agent_id);
        let resumed = execute_tool(
            "send_message",
            &serde_json::json!({
                "to": agent_id,
                "summary": "second ping",
                "message": "Please continue."
            })
            .to_string(),
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!resumed.is_error, "{}", resumed.content);
        assert_eq!(
            resumed.content,
            format!(
                "Message queued for {agent_id}.\ndelivery: resumed_background\nsummary: second ping\nCompleted agent marked for background resume."
            )
        );
        assert_eq!(
            resumed.extras.get(EXTRAS_RESUME_KEY).map(String::as_str),
            Some("true")
        );
        assert!(shared_mailbox().resume_requested(&agent_id));

        // mark_running clears the resume flag; drain empties the inbox.
        shared_mailbox().mark_running(&agent_id);
        assert!(!shared_mailbox().resume_requested(&agent_id));
        let drained = shared_mailbox().drain(&agent_id);
        assert_eq!(drained.len(), 2);
        assert!(shared_mailbox().peek(&agent_id).is_empty());
        assert!(!shared_mailbox().consume_resume_request(&agent_id));
    }

    #[tokio::test]
    async fn mailbox_persists_to_disk_and_normalizes_ids() {
        let root = tempfile::tempdir().unwrap();
        let mailbox = AgentMailbox::with_disk_root(root.path().to_path_buf());

        // Bare UUIDs are normalized to agent_<uuid> (Swift normalizeAgentId);
        // non-UUID strings pass through trimmed.
        let uuid = Uuid::new_v4();
        let canonical = uuid.to_string();
        let sent = mailbox.send(
            &canonical,
            "disk note",
            "persisted body",
            Some("from-agent"),
        );
        assert_eq!(sent.message.to, format!("agent_{canonical}"));
        assert_eq!(normalize_agent_id(" agent_free_form "), "agent_free_form");
        assert_eq!(normalize_agent_id(&canonical), format!("agent_{canonical}"));

        // A second instance over the same root reloads the queued message.
        let reloaded = AgentMailbox::with_disk_root(root.path().to_path_buf());
        let state = reloaded.state(&format!("agent_{canonical}"));
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].message, "persisted body");
        assert!(!state.completed);

        // Completion + resume flags survive persistence too.
        reloaded.mark_completed(&format!("agent_{canonical}"));
        reloaded.send(&format!("agent_{canonical}"), "again", "body two", None);
        let reloaded = AgentMailbox::with_disk_root(root.path().to_path_buf());
        assert!(reloaded.resume_requested(&format!("agent_{canonical}")));
        assert!(reloaded.consume_resume_request(&format!("agent_{canonical}")));
        assert!(!reloaded.resume_requested(&format!("agent_{canonical}")));

        // drain persists the emptied inbox.
        let drained = reloaded.drain(&format!("agent_{canonical}"));
        assert_eq!(drained.len(), 2);
        let reloaded = AgentMailbox::with_disk_root(root.path().to_path_buf());
        assert!(reloaded.peek(&format!("agent_{canonical}")).is_empty());

        // reset clears memory and disk.
        reloaded.reset();
        assert!(reloaded
            .state(&format!("agent_{canonical}"))
            .messages
            .is_empty());
        let reloaded = AgentMailbox::with_disk_root(root.path().to_path_buf());
        assert!(reloaded
            .state(&format!("agent_{canonical}"))
            .messages
            .is_empty());
    }
}
