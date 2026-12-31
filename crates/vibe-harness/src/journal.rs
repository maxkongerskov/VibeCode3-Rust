//! Durable per-turn recovery journal for the Rust harness.
//!
//! Layout mirrors VibeCode2's desktop recovery directory so deleting a chat also
//! removes its recovery data:
//!   `<store>/recovery-<sha256(sessionId)>/turns/latest`
//!   `<store>/recovery-<sha256(sessionId)>/turns/<turnId>.jsonl`
//!   `<store>/recovery-<sha256(sessionId)>/turns/<turnId>.snapshot.json`
//!
//! A turn is resumable only from the last safe point, only when the conversation
//! snapshot matches its SHA-256, the session scope matches, no effects or
//! decisions happened after that safe point, and the process that owned the
//! journal is gone. Any uncertainty fails closed and asks for human inspection.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::conversation::{ChatMessage, Role};

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let tmp = path.with_extension(format!("{}.{}.tmp", path.extension().and_then(|e| e.to_str()).unwrap_or("tmp"), std::process::id()));
    fs::write(&tmp, bytes).map_err(|error| error.to_string())?;
    fs::rename(&tmp, path).map_err(|error| error.to_string())
}

pub fn session_turns_dir(store_dir: &Path, session_id: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    let key = hex::encode(hasher.finalize());
    store_dir.join(format!("recovery-{key}")).join("turns")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SnapshotFile {
    messages: Vec<ChatMessage>,
    iteration: u64,
}

#[derive(Debug)]
pub struct TurnJournal {
    turn_id: String,
    directory: PathBuf,
    path: PathBuf,
    snapshot_path: PathBuf,
    /// Swift `incomplete`: one failed critical append poisons the journal
    /// for the rest of the turn. A lost `tool.start`/decision row must not
    /// be recoverable by logging a later safe point — resume would replay
    /// a stale snapshot after real effects — so the stale snapshot is
    /// deleted and further rows are refused.
    poisoned: std::sync::atomic::AtomicBool,
}

impl TurnJournal {
    /// Durable poison boundary row: its presence in a journal file refuses
    /// resume even in a later process that cannot see the in-memory flag.
    const CORRUPTED_EVENT: &'static str = "journal.corrupted";

    pub fn create(
        store_dir: &Path,
        session_id: &str,
        turn_id: &str,
        scope: &str,
        input_text: &str,
        permission: &str,
    ) -> Result<Self, String> {
        let directory = session_turns_dir(store_dir, session_id);
        fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        let path = directory.join(format!("{turn_id}.jsonl"));
        let snapshot_path = directory.join(format!("{turn_id}.snapshot.json"));
        let journal = Self {
            turn_id: turn_id.to_string(),
            directory,
            path,
            snapshot_path,
            poisoned: std::sync::atomic::AtomicBool::new(false),
        };
        journal.append(json!({
            "event": "turn.start",
            "turnId": turn_id,
            "sessionId": session_id,
            "pid": std::process::id(),
            "permission": permission,
            "inputDigest": sha256_hex(input_text.as_bytes()),
            "scope": scope,
            "at": now_ms()
        }))?;
        atomic_write(&journal.directory.join("latest"), turn_id.as_bytes())?;
        Ok(journal)
    }

    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    /// Attach to an existing journal file without writing a new turn.start row.
    pub fn existing(store_dir: &Path, session_id: &str, turn_id: &str) -> Option<Self> {
        if turn_id.is_empty() || turn_id.contains('/') || turn_id.contains("..") {
            return None;
        }
        let directory = session_turns_dir(store_dir, session_id);
        let path = directory.join(format!("{turn_id}.jsonl"));
        if !path.exists() {
            return None;
        }
        let snapshot_path = directory.join(format!("{turn_id}.snapshot.json"));
        Some(Self {
            turn_id: turn_id.to_string(),
            directory,
            path,
            snapshot_path,
            poisoned: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn append(&self, row: Value) -> Result<(), String> {
        let line = serde_json::to_string(&row).map_err(|error| error.to_string())?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|error| error.to_string())?;
        file.write_all(format!("{line}\n").as_bytes())
            .map_err(|error| error.to_string())?;
        let _ = file.sync_data();
        Ok(())
    }

    /// True once a critical append has failed (or a safe point could not
    /// be written): the journal refuses further rows and its snapshot is
    /// gone, so this turn can never be offered for resume.
    pub fn poisoned(&self) -> bool {
        self.poisoned.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Poison the journal (Swift `incomplete = true` + snapshot discard):
    /// append the durable `journal.corrupted` boundary row (best effort —
    /// if even this fails, the deleted snapshot alone blocks resume) and
    /// delete the stale safe-point snapshot.
    fn poison(&self, reason: &str) {
        self.poisoned
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = self.append(json!({
            "event": Self::CORRUPTED_EVENT,
            "turnId": self.turn_id,
            "reason": reason,
            "at": now_ms()
        }));
        let _ = fs::remove_file(&self.snapshot_path);
    }

    /// Append a row whose loss cannot be recovered later (tool effects,
    /// decisions, safe points). A failure poisons the journal — Swift:
    /// "A missed tool or decision cannot be recovered by logging a later
    /// safe point" — and once poisoned every further append is refused
    /// while the snapshot stays deleted.
    fn append_critical(&self, row: Value) -> Result<(), String> {
        if self.poisoned() {
            let _ = fs::remove_file(&self.snapshot_path);
            return Err("journal is corrupted; further recovery rows are refused".into());
        }
        if let Err(error) = self.append(row) {
            self.poison(&error);
            return Err(error);
        }
        Ok(())
    }

    pub fn write_safe_point(&self, messages: &[ChatMessage], iteration: u64) -> bool {
        if self.poisoned() {
            let _ = fs::remove_file(&self.snapshot_path);
            return false;
        }
        let snapshot = SnapshotFile {
            messages: messages.to_vec(),
            iteration,
        };
        let Ok(bytes) = serde_json::to_vec(&snapshot) else {
            self.poison("safe-point snapshot could not be serialized");
            return false;
        };
        if atomic_write(&self.snapshot_path, &bytes).is_err() {
            // Swift poisons on `safe_point.failed` too and discards the
            // stale snapshot; the marker row lands best-effort.
            let _ = self.append(json!({
                "event": "safe_point.failed",
                "turnId": self.turn_id,
                "iteration": iteration,
                "at": now_ms()
            }));
            self.poison("safe-point snapshot write failed");
            return false;
        }
        let digest = sha256_hex(&bytes);
        let filename = self
            .snapshot_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("snapshot.json");
        let ok = self
            .append_critical(json!({
                "event": "safe_point",
                "turnId": self.turn_id,
                "iteration": iteration,
                "snapshot": filename,
                "snapshotSha256": digest,
                "at": now_ms()
            }))
            .is_ok();
        if !ok {
            let _ = fs::remove_file(&self.snapshot_path);
        }
        ok
    }

    pub fn record_approval_requested(&self, id: &str, tool: &str) {
        let _ = self.append_critical(json!({
            "event": "approval.requested",
            "turnId": self.turn_id,
            "id": id,
            "tool": tool,
            "at": now_ms()
        }));
    }

    pub fn record_approval_settled(&self, id: &str, decision: &str) {
        let _ = self.append_critical(json!({
            "event": "approval.settled",
            "turnId": self.turn_id,
            "id": id,
            "decision": decision,
            "at": now_ms()
        }));
    }

    pub fn record_patch_requested(&self, id: &str, path: &str, file_count: usize) {
        let _ = self.append_critical(json!({
            "event": "patch.requested",
            "turnId": self.turn_id,
            "id": id,
            "path": path,
            "fileCount": file_count,
            "at": now_ms()
        }));
    }

    pub fn record_patch_settled(&self, id: &str, decision: &str) {
        let _ = self.append_critical(json!({
            "event": "patch.settled",
            "turnId": self.turn_id,
            "id": id,
            "decision": decision,
            "at": now_ms()
        }));
    }

    pub fn record_tool_started(&self, id: &str, tool: &str) {
        let _ = self.append_critical(json!({
            "event": "tool.start",
            "turnId": self.turn_id,
            "callId": id,
            "tool": tool,
            "at": now_ms()
        }));
    }

    pub fn record_tool_result(&self, id: &str, tool: &str, is_error: bool, mutated_paths: &[String]) {
        let _ = self.append_critical(json!({
            "event": "tool.result",
            "turnId": self.turn_id,
            "callId": id,
            "tool": tool,
            "isError": is_error,
            "mutatedPaths": mutated_paths,
            "at": now_ms()
        }));
    }

    pub fn block_resume(&self) {
        let _ = self.append_critical(json!({
            "event": "resume.blocked",
            "turnId": self.turn_id,
            "at": now_ms()
        }));
    }

    pub fn mark_resumed(&self, new_turn_id: &str) -> bool {
        let ok = self
            .append_critical(json!({
                "event": "turn.resumed",
                "turnId": self.turn_id,
                "resumedBy": new_turn_id,
                "at": now_ms()
            }))
            .is_ok();
        let _ = fs::remove_file(&self.snapshot_path);
        ok
    }

    pub fn finish(&self, reason: &str, outcome: &str) {
        let _ = self.append_critical(json!({
            "event": "turn.finish",
            "turnId": self.turn_id,
            "reason": reason,
            "outcome": outcome,
            "at": now_ms()
        }));
        let _ = fs::remove_file(&self.snapshot_path);
        // Finished desktop turns do not keep a second full copy of the conversation.
    }
}

/// Mark the latest journal's resume path blocked (used when the user restores a
/// checkpoint or compacts manually, making an older crash point stale).
pub fn block_latest_resume(store_dir: &Path, session_id: &str) {
    let directory = session_turns_dir(store_dir, session_id);
    let Some(turn_id) = latest_turn_id(&directory) else { return };
    if let Some(journal) = TurnJournal::existing(store_dir, session_id, &turn_id) {
        journal.block_resume();
    }
}

#[derive(Debug, Clone)]
pub struct ResumableSafePoint {
    pub turn_id: String,
    pub session_id: String,
    pub messages: Vec<ChatMessage>,
    pub iteration: u64,
    pub journal_bytes: usize,
}

fn parse_rows(text: &str) -> Option<Vec<Value>> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed).ok()?;
        if !value.is_object() {
            return None;
        }
        rows.push(value);
    }
    Some(rows)
}

fn latest_turn_id(directory: &Path) -> Option<String> {
    let marker = directory.join("latest");
    if let Ok(text) = fs::read_to_string(&marker) {
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    None
}

/// Reconcile a journal left by a dead process: rewrite any partial tail and
/// append an explicit `turn.interrupted` boundary. Never touches a journal owned
/// by the current live process.
pub fn reconcile_unfinished(store_dir: &Path, session_id: &str) {
    let directory = session_turns_dir(store_dir, session_id);
    let Some(turn_id) = latest_turn_id(&directory) else {
        return;
    };
    let path = directory.join(format!("{turn_id}.jsonl"));
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    let rows: Vec<Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(Value::is_object)
        .collect();
    if rows.is_empty() {
        return;
    }
    let names: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.get("event").and_then(Value::as_str))
        .collect();
    if names.contains(&"turn.finish")
        || names.contains(&"turn.interrupted")
        || names.contains(&"turn.resumed")
        || names.contains(&"journal.corrupted")
    {
        return;
    }
    let pid = rows
        .first()
        .and_then(|row| row.get("pid"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if pid == std::process::id() as u64 {
        return;
    }
    let mut output = String::new();
    for row in &rows {
        if let Ok(line) = serde_json::to_string(row) {
            output.push_str(&line);
            output.push('\n');
        }
    }
    let interrupted = json!({
        "event": "turn.interrupted",
        "turnId": turn_id,
        "reconciledByPid": std::process::id(),
        "files": [],
        "at": now_ms()
    });
    if let Ok(line) = serde_json::to_string(&interrupted) {
        output.push_str(&line);
        output.push('\n');
    }
    let _ = atomic_write(&path, output.as_bytes());
}

/// Find the latest resumable safe point for this session. `expected_turn_id`
/// (desktop recovery) must match the latest journal marker and be explicitly
/// provided by the caller.
pub fn resumable(
    store_dir: &Path,
    session_id: &str,
    scope: &str,
    expected_turn_id: Option<&str>,
) -> Option<ResumableSafePoint> {
    let directory = session_turns_dir(store_dir, session_id);
    let latest = latest_turn_id(&directory);
    let turn_id = match expected_turn_id {
        Some(id) => {
            if latest.as_deref().is_some_and(|marker| marker != id) {
                return None;
            }
            id.to_string()
        }
        None => latest?,
    };
    if turn_id.is_empty() || turn_id.contains('/') || turn_id.contains("..") {
        return None;
    }
    let path = directory.join(format!("{turn_id}.jsonl"));
    let text = fs::read_to_string(&path).ok()?;
    let rows = parse_rows(&text)?;
    if rows.is_empty() || text.lines().filter(|line| !line.trim().is_empty()).count() != rows.len() {
        return None;
    }
    let first = rows.first()?;
    if first.get("event").and_then(Value::as_str) != Some("turn.start") {
        return None;
    }
    if first.get("sessionId").and_then(Value::as_str) != Some(session_id)
        || first.get("turnId").and_then(Value::as_str) != Some(turn_id.as_str())
    {
        return None;
    }
    if first.get("scope").and_then(Value::as_str) != Some(scope) {
        return None;
    }
    let names: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.get("event").and_then(Value::as_str))
        .collect();
    if names.contains(&"turn.finish")
        || names.contains(&"turn.resumed")
        || names.contains(&"resume.blocked")
        || names.contains(&"journal.corrupted")
    {
        return None;
    }
    let safe_index = names.iter().rposition(|name| *name == "safe_point")?;
    // Only an explicit interruption may follow the last safe point. Any tool
    // dispatch, approval, patch decision or other effect invalidates resume.
    if names[safe_index + 1..]
        .iter()
        .any(|name| *name != "turn.interrupted" && *name != "turn.loop_finished")
    {
        return None;
    }
    if names.last().copied() != Some("turn.interrupted") {
        // In-process safe point (still running) is not resumable.
        return None;
    }
    let point = rows.get(safe_index)?;
    let snapshot_name = point.get("snapshot").and_then(Value::as_str)?;
    if snapshot_name.contains('/') || snapshot_name.contains("..") {
        return None;
    }
    let snapshot_path = directory.join(snapshot_name);
    let bytes = fs::read(&snapshot_path).ok()?;
    let expected_digest = point.get("snapshotSha256").and_then(Value::as_str)?;
    if sha256_hex(&bytes) != expected_digest {
        return None;
    }
    let snapshot: SnapshotFile = serde_json::from_slice(&bytes).ok()?;
    if Some(snapshot.iteration) != point.get("iteration").and_then(Value::as_u64) {
        return None;
    }
    if snapshot.messages.is_empty() {
        return None;
    }
    match snapshot.messages.last().map(|message| message.role) {
        Some(Role::User) | Some(Role::Tool) => {}
        _ => return None,
    }
    Some(ResumableSafePoint {
        turn_id,
        session_id: session_id.to_string(),
        messages: snapshot.messages,
        iteration: snapshot.iteration,
        journal_bytes: text.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_point_resumes_after_dead_process_reconcile() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path();
        let session_id = "s-journal-test";
        // Simulate a journal left by a dead process with a valid safe point.
        let directory = session_turns_dir(store, session_id);
        fs::create_dir_all(&directory).unwrap();
        let messages = vec![ChatMessage::user("continue this task")];
        let snapshot = SnapshotFile {
            messages: messages.clone(),
            iteration: 2,
        };
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        let snapshot_name = "t-1.snapshot.json";
        fs::write(directory.join(snapshot_name), &bytes).unwrap();
        let scope = "scope-1";
        let rows = [
            json!({"event":"turn.start","turnId":"t-1","sessionId":session_id,"pid":999999,"permission":"approve","inputDigest":"x","scope":scope}),
            json!({"event":"safe_point","turnId":"t-1","iteration":2,"snapshot":snapshot_name,"snapshotSha256":sha256_hex(&bytes)}),
        ];
        let text = rows.iter().map(|row| format!("{row}\n")).collect::<String>();
        fs::write(directory.join("t-1.jsonl"), text).unwrap();
        fs::write(directory.join("latest"), "t-1").unwrap();

        // Before reconcile there is no explicit interruption boundary yet.
        assert!(resumable(store, session_id, scope, Some("t-1")).is_none());
        reconcile_unfinished(store, session_id);
        let found = resumable(store, session_id, scope, Some("t-1")).unwrap();
        assert_eq!(found.messages, messages);
        assert_eq!(found.iteration, 2);
        // Wrong scope or turn id fails closed.
        assert!(resumable(store, session_id, "other-scope", Some("t-1")).is_none());
        assert!(resumable(store, session_id, scope, Some("t-2")).is_none());
        // Tampering with the snapshot invalidates resume.
        fs::write(directory.join(snapshot_name), b"{\"messages\":[],\"iteration\":2}").unwrap();
        assert!(resumable(store, session_id, scope, Some("t-1")).is_none());
    }

    #[test]
    fn effects_after_safe_point_and_finished_turns_are_not_resumable() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path();
        let session_id = "s-journal-effects";
        let directory = session_turns_dir(store, session_id);
        fs::create_dir_all(&directory).unwrap();
        let snapshot = SnapshotFile {
            messages: vec![ChatMessage::user("hello")],
            iteration: 1,
        };
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        fs::write(directory.join("t-2.snapshot.json"), &bytes).unwrap();
        let shadow = sha256_hex(&bytes);
        let build = |extra: &[Value]| {
            let mut rows = vec![
                json!({"event":"turn.start","turnId":"t-2","sessionId":session_id,"pid":999999,"permission":"approve","inputDigest":"x","scope":"s"}),
                json!({"event":"safe_point","turnId":"t-2","iteration":1,"snapshot":"t-2.snapshot.json","snapshotSha256":shadow}),
            ];
            rows.extend(extra.iter().cloned());
            rows.iter().map(|row| format!("{row}\n")).collect::<String>()
        };
        fs::write(directory.join("latest"), "t-2").unwrap();
        fs::write(directory.join("t-2.jsonl"), build(&[json!({"event":"turn.interrupted"})])).unwrap();
        assert!(resumable(store, session_id, "s", Some("t-2")).is_some());
        fs::write(
            directory.join("t-2.jsonl"),
            build(&[json!({"event":"tool.start","callId":"c1","tool":"run_shell"}), json!({"event":"turn.interrupted"})]),
        )
        .unwrap();
        assert!(resumable(store, session_id, "s", Some("t-2")).is_none());
        fs::write(
            directory.join("t-2.jsonl"),
            build(&[json!({"event":"turn.interrupted"}), json!({"event":"resume.blocked"})]),
        )
        .unwrap();
        assert!(resumable(store, session_id, "s", Some("t-2")).is_none());
        fs::write(
            directory.join("t-2.jsonl"),
            build(&[json!({"event":"turn.interrupted"}), json!({"event":"turn.finish","reason":"cancelled"})]),
        )
        .unwrap();
        assert!(resumable(store, session_id, "s", Some("t-2")).is_none());
    }

    // ── T9: failed critical appends poison the journal (Swift `incomplete`) ──

    #[test]
    fn poison_appends_durable_marker_and_deletes_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path();
        let session_id = "s-journal-poison-marker";
        let journal =
            TurnJournal::create(store, session_id, "t-poison", "s", "input", "approve").unwrap();
        let messages = vec![ChatMessage::user("hello")];
        assert!(journal.write_safe_point(&messages, 1));
        assert!(journal.snapshot_path.exists());

        journal.poison("simulated append failure");
        assert!(journal.poisoned());
        // The stale safe-point snapshot is gone — resume can never replay it.
        assert!(!journal.snapshot_path.exists());
        // The durable boundary row landed in the file, so a later process
        // that cannot see the in-memory flag still refuses resume.
        let text = fs::read_to_string(&journal.path).unwrap();
        assert!(
            text.contains("journal.corrupted"),
            "poison must append the durable marker: {text}"
        );
        assert!(text.contains("simulated append failure"));
        assert!(resumable(store, session_id, "s", Some("t-poison")).is_none());
    }

    #[test]
    fn failed_tool_row_append_poisons_and_refuses_later_rows() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let store = temp.path();
        let session_id = "s-journal-poison-rows";
        let journal =
            TurnJournal::create(store, session_id, "t-poison2", "s", "input", "approve").unwrap();
        let messages = vec![ChatMessage::user("hello")];
        assert!(journal.write_safe_point(&messages, 1));
        assert!(journal.snapshot_path.exists());

        // Force the next append to fail: a read-only journal file.
        let mut permissions = fs::metadata(&journal.path).unwrap().permissions();
        permissions.set_mode(0o444);
        fs::set_permissions(&journal.path, permissions).unwrap();

        // The tool runs and mutates, but its `tool.start` row is lost —
        // the journal poisons instead of silently losing the row.
        journal.record_tool_started("c1", "run_shell");
        assert!(
            journal.poisoned(),
            "a failed critical append must poison the journal"
        );
        // …the stale snapshot is deleted…
        assert!(!journal.snapshot_path.exists());
        // …and every later row and safe point is refused.
        let rows_before = fs::read_to_string(&journal.path).unwrap().lines().count();
        journal.record_tool_result("c1", "run_shell", false, &[]);
        assert!(!journal.write_safe_point(&messages, 2));
        let rows_after = fs::read_to_string(&journal.path).unwrap().lines().count();
        assert_eq!(
            rows_before, rows_after,
            "a poisoned journal must refuse further rows"
        );

        // Even a new safe point cannot re-arm resume after real effects.
        assert!(resumable(store, session_id, "s", Some("t-poison2")).is_none());
    }

    #[test]
    fn corrupted_marker_refuses_resume_across_processes() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path();
        let session_id = "s-journal-corrupted";
        let directory = session_turns_dir(store, session_id);
        fs::create_dir_all(&directory).unwrap();
        let snapshot = SnapshotFile {
            messages: vec![ChatMessage::user("hello")],
            iteration: 1,
        };
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        fs::write(directory.join("t-3.snapshot.json"), &bytes).unwrap();
        let shadow = sha256_hex(&bytes);
        let rows = [
            json!({"event":"turn.start","turnId":"t-3","sessionId":session_id,"pid":999999,"permission":"approve","inputDigest":"x","scope":"s"}),
            json!({"event":"safe_point","turnId":"t-3","iteration":1,"snapshot":"t-3.snapshot.json","snapshotSha256":shadow}),
            json!({"event":"tool.start","turnId":"t-3","callId":"c1","tool":"run_shell"}),
            json!({"event":"journal.corrupted","turnId":"t-3","reason":"disk full"}),
            json!({"event":"turn.interrupted"}),
        ];
        let text = rows
            .iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>();
        fs::write(directory.join("t-3.jsonl"), text).unwrap();
        fs::write(directory.join("latest"), "t-3").unwrap();

        // The durable marker refuses resume even though the snapshot file
        // still exists and digests correctly.
        assert!(resumable(store, session_id, "s", Some("t-3")).is_none());
        // Reconcile leaves a corrupted journal untouched instead of
        // rewriting it.
        reconcile_unfinished(store, session_id);
        let after = fs::read_to_string(directory.join("t-3.jsonl")).unwrap();
        assert!(
            !after.contains("reconciledByPid"),
            "reconcile must not rewrite a corrupted journal"
        );
    }
}
