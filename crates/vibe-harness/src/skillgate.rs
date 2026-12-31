//! In-session tool allowlist after a successful `load_skill`.
//!
//! Port of AgentCore's `SkillToolGate` actor. Product rule: last successful
//! `load_skill` wins; not durable across relaunch. Keyed by conversation id
//! (the engine session id — the same identity the Swift actor draws from
//! `ToolContext.conversationID`; subagent children inherit their parent's
//! key). In-memory only: nothing is written to the conversation JSON or the
//! store.
//!
//! The Swift actor is a process-global singleton (`SkillToolGate.shared`)
//! consulted by `ToolRegistry.execute`; [`SkillToolGate::shared`] mirrors
//! that for the engine, while [`SkillToolGate::new`] gives tests a hermetic
//! per-test instance instead of the shared process state.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// Always permitted while a skill allowlist is active so another skill can
/// replace the gate (Swift `SkillToolGate.loadSkillName`).
pub const LOAD_SKILL_NAME: &str = "load_skill";

/// Per-conversation gate state (Swift `allowlistByConversation` +
/// `invokedByConversation`).
#[derive(Default)]
struct GateState {
    /// conversation id → allowlist. Missing key = unrestricted.
    /// Stored set always includes [`LOAD_SKILL_NAME`].
    allowlist_by_conversation: HashMap<String, HashSet<String>>,
    /// conversation id → successfully loaded skill names (ordered, deduped).
    /// Swift G4: feeds the compaction restoration package (`invoked_skills`).
    invoked_by_conversation: HashMap<String, Vec<String>>,
}

/// Restricts subsequent tool executions after a skill with a non-empty
/// `allowed-tools` list is loaded. Empty allowlist = no extra restriction.
///
/// Persistence (`ConversationStore.delete` in Swift; the Tauri
/// `workspace:session:delete` arm here) must call [`SkillToolGate::clear`].
/// This type cannot own that call. A process relaunch or `clear` leaves the
/// conversation unrestricted until the next successful `load_skill`.
pub struct SkillToolGate {
    state: Mutex<GateState>,
}

impl SkillToolGate {
    /// Fresh isolated gate (Swift's public `init()`).
    pub fn new() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
        }
    }

    /// Process-shared gate (Swift `SkillToolGate.shared`).
    pub fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<SkillToolGate>> = OnceLock::new();
        SHARED.get_or_init(|| Arc::new(Self::new())).clone()
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        // A poisoned lock only means another thread panicked mid-update;
        // recover the state instead of failing every subsequent dispatch.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Replace the gate for this conversation (last successful `load_skill`
    /// wins). Empty / whitespace-only `allowed_tools` clears the restriction.
    /// Always unions [`LOAD_SKILL_NAME`] so a later skill can replace the
    /// gate. `skill_name` (G4, additive) records the invoked-skill name for
    /// the restoration package regardless of allowlist outcome.
    pub fn record(
        &self,
        allowed_tools: &[String],
        conversation_id: &str,
        skill_name: Option<&str>,
    ) {
        let mut state = self.lock();
        if let Some(skill_name) = skill_name {
            let name = skill_name.trim();
            if !name.is_empty() {
                let invoked = state
                    .invoked_by_conversation
                    .entry(conversation_id.to_string())
                    .or_default();
                if !invoked.iter().any(|existing| existing == name) {
                    invoked.push(name.to_string());
                }
            }
        }
        match crate::skills::session_tool_allowlist(allowed_tools) {
            None => {
                state.allowlist_by_conversation.remove(conversation_id);
            }
            Some(mut allowed) => {
                allowed.insert(LOAD_SKILL_NAME.to_string());
                state
                    .allowlist_by_conversation
                    .insert(conversation_id.to_string(), allowed);
            }
        }
    }

    /// G4: skill names successfully loaded this conversation (ordered).
    pub fn invoked_skill_names(&self, conversation_id: &str) -> Vec<String> {
        self.lock()
            .invoked_by_conversation
            .get(conversation_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Allowlist in force for this conversation, if any (includes
    /// `load_skill`).
    pub fn allowlist(&self, conversation_id: &str) -> Option<HashSet<String>> {
        self.lock()
            .allowlist_by_conversation
            .get(conversation_id)
            .cloned()
    }

    /// Denial message when the tool must not run; `None` when unrestricted
    /// or allowed. `disabled_tool_names` always wins over a skill allowlist.
    pub fn denial_result(
        &self,
        tool_name: &str,
        conversation_id: &str,
        disabled_tool_names: &HashSet<String>,
    ) -> Option<String> {
        let state = self.lock();
        let allowed = state.allowlist_by_conversation.get(conversation_id)?;
        if disabled_tool_names.contains(tool_name) {
            return Some(format!(
                "Error: tool `{tool_name}` is disabled in Settings → Tools and cannot run even if a loaded skill lists it."
            ));
        }
        if allowed.contains(tool_name) {
            return None;
        }
        let mut listed: Vec<&str> = allowed.iter().map(String::as_str).collect();
        listed.sort_unstable();
        Some(format!(
            "Error: tool `{tool_name}` is not permitted by the loaded skill allowlist (allowed: {}).",
            listed.join(", ")
        ))
    }

    /// Drop the in-session gate for this conversation. Call from conversation
    /// delete (the Tauri `workspace:session:delete` arm). Does not write or
    /// read conversation JSON.
    pub fn clear(&self, conversation_id: &str) {
        let mut state = self.lock();
        state.allowlist_by_conversation.remove(conversation_id);
        state.invoked_by_conversation.remove(conversation_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const C1: &str = "conversation-1";
    const C2: &str = "conversation-2";

    fn tools(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn disabled(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn record_unions_load_skill_and_denies_unlisted_tools() {
        let gate = SkillToolGate::new();
        gate.record(&tools(&["read_file", "grep_code"]), C1, Some("demo"));

        // The stored set always keeps load_skill available so another skill
        // can replace the gate.
        assert_eq!(
            gate.allowlist(C1).unwrap(),
            ["read_file", "grep_code", LOAD_SKILL_NAME]
                .iter()
                .map(|name| name.to_string())
                .collect::<HashSet<_>>()
        );
        assert_eq!(gate.denial_result("read_file", C1, &disabled(&[])), None);
        assert_eq!(gate.denial_result("load_skill", C1, &disabled(&[])), None);
        assert_eq!(
            gate.denial_result("write_file", C1, &disabled(&[])),
            Some(
                "Error: tool `write_file` is not permitted by the loaded skill allowlist (allowed: grep_code, load_skill, read_file)."
                    .to_string()
            )
        );
        // Unrestricted conversations are untouched.
        assert_eq!(gate.denial_result("write_file", C2, &disabled(&[])), None);
        assert_eq!(gate.allowlist(C2), None);
    }

    #[test]
    fn empty_allowed_tools_clears_previous_gate() {
        let gate = SkillToolGate::new();
        gate.record(&tools(&["read_file"]), C1, Some("locked"));
        assert!(gate.denial_result("write_file", C1, &disabled(&[])).is_some());

        // Empty list (or only blank entries → no allowlist) clears.
        gate.record(&[], C1, Some("open"));
        assert_eq!(gate.allowlist(C1), None);
        assert_eq!(gate.denial_result("write_file", C1, &disabled(&[])), None);

        // Whitespace-only entries behave like empty (Swift trims, skips).
        gate.record(&tools(&["read_file"]), C1, None);
        assert!(gate.denial_result("write_file", C1, &disabled(&[])).is_some());
        gate.record(&tools(&["   "]), C1, None);
        assert_eq!(gate.allowlist(C1), None);
    }

    #[test]
    fn next_successful_load_replaces_the_set() {
        let gate = SkillToolGate::new();
        gate.record(&tools(&["read_file"]), C1, Some("first"));
        gate.record(&tools(&["grep_code"]), C1, Some("second"));

        assert_eq!(
            gate.denial_result("read_file", C1, &disabled(&[])),
            Some(
                "Error: tool `read_file` is not permitted by the loaded skill allowlist (allowed: grep_code, load_skill)."
                    .to_string()
            )
        );
        assert_eq!(gate.denial_result("grep_code", C1, &disabled(&[])), None);
    }

    #[test]
    fn disabled_tools_win_over_the_allowlist() {
        let gate = SkillToolGate::new();
        gate.record(&tools(&["read_file"]), C1, Some("demo"));
        assert_eq!(
            gate.denial_result("read_file", C1, &disabled(&["read_file"])),
            Some(
                "Error: tool `read_file` is disabled in Settings → Tools and cannot run even if a loaded skill lists it."
                    .to_string()
            )
        );
        // The disabled check runs before the allowlist check (Swift order),
        // so a disabled out-of-allowlist name gets the disabled message.
        assert_eq!(
            gate.denial_result("write_file", C1, &disabled(&["write_file"])),
            Some(
                "Error: tool `write_file` is disabled in Settings → Tools and cannot run even if a loaded skill lists it."
                    .to_string()
            )
        );
    }

    #[test]
    fn conversations_are_isolated() {
        let gate = SkillToolGate::new();
        gate.record(&tools(&["read_file"]), C1, Some("demo"));
        gate.record(&tools(&["grep_code"]), C2, Some("other"));

        assert_eq!(gate.denial_result("grep_code", C1, &disabled(&[])),
            Some("Error: tool `grep_code` is not permitted by the loaded skill allowlist (allowed: load_skill, read_file).".to_string()));
        assert_eq!(gate.denial_result("read_file", C2, &disabled(&[])),
            Some("Error: tool `read_file` is not permitted by the loaded skill allowlist (allowed: grep_code, load_skill).".to_string()));
    }

    #[test]
    fn invoked_skill_names_are_ordered_and_deduped() {
        let gate = SkillToolGate::new();
        gate.record(&[], C1, Some("alpha"));
        gate.record(&[], C1, Some("beta"));
        gate.record(&[], C1, Some("alpha"));
        // Blank names are not recorded (Swift trims and skips empty).
        gate.record(&[], C1, Some("   "));
        assert_eq!(gate.invoked_skill_names(C1), tools(&["alpha", "beta"]));
        // Recording happens regardless of the allowlist outcome, per key.
        gate.record(&tools(&["read_file"]), C2, Some("solo"));
        assert_eq!(gate.invoked_skill_names(C2), tools(&["solo"]));
    }

    #[test]
    fn clear_drops_gate_and_invoked_registry() {
        let gate = SkillToolGate::new();
        gate.record(&tools(&["read_file"]), C1, Some("demo"));
        gate.clear(C1);
        assert_eq!(gate.allowlist(C1), None);
        assert!(gate.invoked_skill_names(C1).is_empty());
        // Other conversations keep their state.
        gate.record(&tools(&["read_file"]), C2, Some("demo"));
        gate.clear(C1);
        assert!(gate.allowlist(C2).is_some());
    }
}
