//! Durable background-job history for one chat.
//!
//! Port of the sidecar's `JobHistory.swift`: terminal jobs (status, output,
//! exit code, timestamps) persist under the workspace's `.vibecoder/jobs/`
//! directory so the Jobs surface reopens them after a process restart, with
//! "running" rows repaired to `failed` + an interrupted note on session start.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::jobs::JobStatus;

const MAX_RECORDS: usize = 100;
const MAX_OUTPUT_CHARS: usize = 65_536;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeskJobRecord {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub command: String,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

fn sanitize_session_id(session_id: &str) -> String {
    session_id
        .replace('/', "_")
        .replace(':', "_")
}

fn file_url(project_root: &Path, session_id: &str) -> PathBuf {
    project_root
        .join(".vibecoder")
        .join("jobs")
        .join(format!("{}.json", sanitize_session_id(session_id)))
}

/// Terminal-job rows persisted for this chat (newest-started first, capped).
pub fn load(project_root: &Path, session_id: &str) -> Vec<DeskJobRecord> {
    let Ok(text) = fs::read_to_string(file_url(project_root, session_id)) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Persist the record list (sorted newest-started first, capped at 100).
pub fn save(records: &[DeskJobRecord], project_root: &Path, session_id: &str) -> bool {
    let mut sorted = records.to_vec();
    sorted.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    sorted.truncate(MAX_RECORDS);
    let Ok(bytes) = serde_json::to_vec_pretty(&sorted) else {
        return false;
    };
    let path = file_url(project_root, session_id);
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if fs::write(&tmp, bytes).is_err() {
        return false;
    }
    fs::rename(&tmp, &path).is_ok()
}

/// Repair rows left "running" by a dead process: status → `failed`, an
/// interrupted note appended, finishedAt backfilled. Returns the repaired list
/// and whether anything changed (caller persists on change).
pub fn repair_running(records: Vec<DeskJobRecord>, now_iso: &str) -> (Vec<DeskJobRecord>, bool) {
    let mut repaired = false;
    let mut out = Vec::with_capacity(records.len());
    for mut record in records {
        if record.status == JobStatus::Running.label().to_string() {
            record.status = "failed".into();
            record.output.push_str("\n[interrupted when VibeCode3 closed]");
            record.finished_at = record.finished_at.clone().or_else(|| Some(now_iso.to_string()));
            repaired = true;
        }
        out.push(record);
    }
    (out, repaired)
}

/// Snapshot a live job value (from `BackgroundJobs::list`) into a record.
pub fn record_from_snapshot(snapshot: &Value) -> Option<DeskJobRecord> {
    let object = snapshot.as_object()?;
    let id = object.get("id")?.as_str()?.to_string();
    let output = object
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .rev()
        .take(MAX_OUTPUT_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>();
    Some(DeskJobRecord {
        id,
        kind: object.get("kind")?.as_str()?.to_string(),
        status: object.get("status")?.as_str()?.to_string(),
        command: object.get("command")?.as_str()?.to_string(),
        output,
        exit_code: object.get("exitCode").and_then(Value::as_i64),
        started_at: object.get("startedAt")?.as_str()?.to_string(),
        finished_at: object.get("finishedAt").and_then(Value::as_str).map(str::to_string),
    })
}

/// Protocol `BackgroundJobInfo` shape for the Jobs IPC surface (includes the
/// 500-char output preview plus the full output, like the sidecar).
pub fn job_info(record: &DeskJobRecord) -> Value {
    let preview: String = record
        .output
        .chars()
        .rev()
        .take(500)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let mut map = Map::new();
    map.insert("id".into(), json!(record.id));
    map.insert("kind".into(), json!(record.kind));
    map.insert("status".into(), json!(record.status));
    map.insert("command".into(), json!(record.command));
    map.insert("outputPreview".into(), json!(preview));
    map.insert("startedAt".into(), json!(record.started_at));
    if let Some(exit_code) = record.exit_code {
        map.insert("exitCode".into(), json!(exit_code));
    }
    if let Some(finished_at) = &record.finished_at {
        map.insert("finishedAt".into(), json!(finished_at));
    }
    map.insert("output".into(), json!(record.output));
    Value::Object(map)
}

/// Merge live jobs with history for `jobs.list`: live state wins by id,
/// history-only rows follow (sidecar's `handleJobsList` merge).
pub fn merge_live_with_history(live: &[Value], history: &[DeskJobRecord]) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for job in live {
        if let Some(id) = job.get("id").and_then(Value::as_str) {
            seen.push(id.to_string());
            merged.push(job.clone());
        }
    }
    for record in history {
        if seen.contains(&record.id) {
            continue;
        }
        merged.push(job_info(record));
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_round_trips_caps_and_sorts_newest_first() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let records: Vec<DeskJobRecord> = (0..150)
            .map(|i| DeskJobRecord {
                id: format!("job-{i}"),
                kind: "shell".into(),
                status: "completed".into(),
                command: format!("cmd {i}"),
                output: format!("out {i}"),
                exit_code: Some(0),
                started_at: format!("2026-01-01T00:{:02}:00Z", i % 60),
                finished_at: Some(format!("2026-01-01T00:{:02}:30Z", i % 60)),
            })
            .collect();
        assert!(save(&records, root, "s-x:y/z"));
        let loaded = load(root, "s-x:y/z");
        assert_eq!(loaded.len(), MAX_RECORDS);
        // Newest-started first after the sort+cap.
        assert!(loaded[0].started_at >= loaded[1].started_at);
        // Session-id sanitization lands on disk under .vibecoder/jobs.
        let path = root.join(".vibecoder/jobs/s-x_y_z.json");
        assert!(path.exists());
    }

    #[test]
    fn repair_marks_running_jobs_failed_with_note_and_backfills_finish_time() {
        let running = DeskJobRecord {
            id: "j1".into(),
            kind: "shell".into(),
            status: "running".into(),
            command: "long job".into(),
            output: "partial output".into(),
            exit_code: None,
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: None,
        };
        let done = DeskJobRecord {
            id: "j2".into(),
            status: "completed".into(),
            ..running.clone()
        };
        let (repaired, changed) = repair_running(vec![running, done], "2026-01-02T00:00:00Z");
        assert!(changed);
        assert_eq!(repaired[0].status, "failed");
        assert!(repaired[0].output.contains("[interrupted when VibeCode3 closed]"));
        assert_eq!(repaired[0].finished_at.as_deref(), Some("2026-01-02T00:00:00Z"));
        assert_eq!(repaired[1].status, "completed");
        // No running rows → no change flag.
        let (_, changed) = repair_running(repaired, "x");
        assert!(!changed);
    }

    #[test]
    fn live_jobs_win_over_history_in_jobs_list_merge() {
        let live = vec![json!({
            "id": "j1", "kind": "shell", "status": "running", "command": "c1",
            "output": "live", "startedAt": "t1"
        })];
        let history = vec![
            DeskJobRecord {
                id: "j1".into(),
                kind: "shell".into(),
                status: "completed".into(),
                command: "c1".into(),
                output: "history".into(),
                exit_code: Some(0),
                started_at: "t1".into(),
                finished_at: None,
            },
            DeskJobRecord {
                id: "j2".into(),
                kind: "shell".into(),
                status: "failed".into(),
                command: "c2".into(),
                output: "old".into(),
                exit_code: Some(1),
                started_at: "t0".into(),
                finished_at: Some("t0b".into()),
            },
        ];
        let merged = merge_live_with_history(&live, &history);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["status"], "running", "live state wins for j1");
        assert_eq!(merged[1]["id"], "j2");
        assert_eq!(merged[1]["status"], "failed");
        // History row carries the full output + preview shape.
        assert_eq!(merged[1]["output"], "old");
        assert!(merged[1]["outputPreview"].as_str().is_some());
    }
}
