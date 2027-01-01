//! Background job manager for the Rust harness.
//!
//! Port of AgentCore's `BackgroundJobManager`: shell jobs spawned by
//! `run_shell {background:true}` and subagent jobs registered by the task
//! tool. Snapshots expose live output while running; completions wake the
//! engine through `background.job.completed` events.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use uuid::Uuid;
use vibe_protocol::EventMessage;

use crate::engine::EventSink;

pub const MAX_CONCURRENT: usize = 8;
const MAX_PENDING_COMPLETIONS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Shell,
    Subagent,
}

impl JobKind {
    pub fn label(self) -> &'static str {
        match self {
            JobKind::Shell => "shell",
            JobKind::Subagent => "subagent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Completed,
    Failed,
    Killed,
}

impl JobStatus {
    pub fn label(self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Completed => "completed",
            JobStatus::Failed => "failed",
            JobStatus::Killed => "killed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobSnapshot {
    pub id: String,
    pub kind: JobKind,
    pub status: JobStatus,
    pub command: String,
    pub output: String,
    pub exit_code: Option<i64>,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    /// Owning conversation (Swift `BackgroundJobSnapshot.conversationID`);
    /// tagged by the spawning tool from the runtime's conversation id.
    pub conversation_id: Option<String>,
}

impl JobSnapshot {
    fn to_value(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind.label(),
            "status": self.status.label(),
            "command": self.command,
            "outputPreview": self.output.chars().take(2000).collect::<String>(),
            "output": self.output,
            "exitCode": self.exit_code,
            "startedAt": iso8601(self.started_at_ms),
            "finishedAt": self.finished_at_ms.map(iso8601),
            "conversationId": self.conversation_id,
        })
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn iso8601(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|time| time.to_rfc3339())
        .unwrap_or_default()
}

struct Job {
    snapshot: JobSnapshot,
    live_output: Arc<Mutex<String>>,
    child: Option<Child>,
    cancel_requested: Arc<Mutex<bool>>,
}

/// Live view of a job: running jobs expose their partial output.
fn live_snapshot(job: &Job) -> JobSnapshot {
    let mut snapshot = job.snapshot.clone();
    if snapshot.status == JobStatus::Running {
        if let Ok(live) = job.live_output.lock() {
            if !live.is_empty() {
                snapshot.output = live.clone();
            }
        }
    }
    snapshot
}

#[derive(Default)]
pub struct BackgroundJobs {
    jobs: Mutex<HashMap<String, Job>>,
    /// Conversation-id → completion events not yet drained (push-style auto-wake).
    pending: Mutex<Vec<Value>>,
    wake_sink: Mutex<Option<Arc<dyn EventSink>>>,
}

impl BackgroundJobs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach the event sink used to auto-wake the host when a job completes.
    pub fn set_wake_sink(&self, sink: Arc<dyn EventSink>) {
        if let Ok(mut guard) = self.wake_sink.lock() {
            *guard = Some(sink);
        }
    }

    fn running_count(&self) -> usize {
        self.jobs
            .lock()
            .map(|jobs| jobs.values().filter(|job| job.snapshot.status == JobStatus::Running).count())
            .unwrap_or(0)
    }

    /// True while any background job is still running. A poisoned jobs
    /// lock fails closed (busy) so eviction never assumes a job is done.
    pub fn has_running(&self) -> bool {
        match self.jobs.lock() {
            Ok(jobs) => jobs.values().any(|job| job.snapshot.status == JobStatus::Running),
            Err(_) => true,
        }
    }

    /// Spawn a background shell job. Output is captured live; the process is
    /// killed when the timeout expires.
    pub fn start_shell(
        self: &Arc<Self>,
        command: String,
        working_directory: &std::path::Path,
        timeout_secs: u64,
    ) -> Result<String, String> {
        if self.running_count() >= MAX_CONCURRENT {
            return Err(format!("Too many background jobs (max {MAX_CONCURRENT})"));
        }
        let mut child = Command::new("/bin/zsh")
            .arg("-c")
            .arg(&command)
            .current_dir(working_directory)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| error.to_string())?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let live_output = Arc::new(Mutex::new(String::new()));
        let id = Uuid::new_v4().to_string();
        let started = now_ms();

        {
            let mut jobs = self.jobs.lock().map_err(|_| "job state unavailable".to_string())?;
            jobs.insert(
                id.clone(),
                Job {
                    snapshot: JobSnapshot {
                        id: id.clone(),
                        kind: JobKind::Shell,
                        status: JobStatus::Running,
                        command: command.clone(),
                        output: String::new(),
                        exit_code: None,
                        started_at_ms: started,
                        finished_at_ms: None,
                        conversation_id: None,
                    },
                    live_output: Arc::clone(&live_output),
                    child: Some(child),
                    cancel_requested: Arc::new(Mutex::new(false)),
                },
            );
        }

        let manager = Arc::clone(self);
        let job_id = id.clone();
        let live_clone = Arc::clone(&live_output);
        tokio::spawn(async move {
            let mut out_buf = Vec::new();
            let mut err_buf = Vec::new();
            let mut stdout_stream = stdout;
            let mut stderr_stream = stderr;
            let read_out = async {
                if let Some(stream) = stdout_stream.as_mut() {
                    stream.read_to_end(&mut out_buf).await
                } else {
                    Ok(0)
                }
            };
            let read_err = async {
                if let Some(stream) = stderr_stream.as_mut() {
                    stream.read_to_end(&mut err_buf).await
                } else {
                    Ok(0)
                }
            };
            let mut child_slot: Option<Child> = {
                let mut jobs = match manager.jobs.lock() {
                    Ok(jobs) => jobs,
                    Err(_) => return,
                };
                jobs.get_mut(&job_id).and_then(|job| job.child.take())
            };
            let mut timed_out = false;
            let wait = async {
                let (out_result, err_result, status) = tokio::join!(read_out, read_err, async {
                    match child_slot.as_mut() {
                        Some(child) => child.wait().await,
                        None => Ok(std::process::ExitStatus::default()),
                    }
                });
                let _ = (out_result, err_result);
                status.ok()
            };
            match tokio::time::timeout(Duration::from_secs(timeout_secs), wait).await {
                Ok(_) => {}
                Err(_) => {
                    timed_out = true;
                    if let Some(child) = child_slot.as_mut() {
                        let _ = child.start_kill();
                    }
                    let _ = child_slot.as_mut().map(|child| child.wait());
                }
            }
            let mut combined = String::from_utf8_lossy(&out_buf).to_string();
            if !err_buf.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str("--- stderr ---\n");
                combined.push_str(&String::from_utf8_lossy(&err_buf));
            }
            if timed_out {
                combined.push_str(&format!(
                    "\n--- note ---\nBackground command timed out after {timeout_secs}s and was stopped."
                ));
            }
            let _ = live_clone.lock().map(|mut live| {
                live.push_str(&combined);
            });
            let exit_code = async {
                match child_slot.as_mut() {
                    Some(child) => child
                        .wait()
                        .await
                        .ok()
                        .and_then(|status| status.code())
                        .map(i64::from),
                    None => None,
                }
            }
            .await
            .or_else(|| if timed_out { Some(124) } else { None });
            manager.finish_shell(&job_id, combined, exit_code, timed_out);
        });
        let _ = &command;
        Ok(id)
    }

    fn finish_shell(&self, id: &str, output: String, exit_code: Option<i64>, timed_out: bool) {
        let completion = {
            let Ok(mut jobs) = self.jobs.lock() else { return };
            let Some(job) = jobs.get_mut(id) else { return };
            let status = match (exit_code, timed_out) {
                (Some(0), _) => JobStatus::Completed,
                (Some(130), _) => JobStatus::Killed,
                (Some(_), _) => JobStatus::Failed,
                (None, true) => JobStatus::Failed,
                (None, false) => JobStatus::Completed,
            };
            job.snapshot.status = status;
            job.snapshot.output = output;
            job.snapshot.exit_code = exit_code;
            job.snapshot.finished_at_ms = Some(now_ms());
            job.snapshot.clone()
        };
        self.publish_completion(completion);
    }

    /// Adopt an already-spawned shell child (e.g. run_shell's sandboxed child).
    /// Output is captured live; the job settles when the process exits or the
    /// timeout expires.
    pub fn adopt_shell(
        self: &Arc<Self>,
        id: String,
        command: String,
        mut child: Child,
        timeout_secs: u64,
    ) {
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let live_output = Arc::new(Mutex::new(String::new()));
        let started = now_ms();
        {
            let Ok(mut jobs) = self.jobs.lock() else { return };
            jobs.insert(
                id.clone(),
                Job {
                    snapshot: JobSnapshot {
                        id: id.clone(),
                        kind: JobKind::Shell,
                        status: JobStatus::Running,
                        command: command.clone(),
                        output: String::new(),
                        exit_code: None,
                        started_at_ms: started,
                        finished_at_ms: None,
                        conversation_id: None,
                    },
                    live_output: Arc::clone(&live_output),
                    child: Some(child),
                    cancel_requested: Arc::new(Mutex::new(false)),
                },
            );
        }
        let manager = Arc::clone(self);
        let job_id = id;
        let live_clone = Arc::clone(&live_output);
        tokio::spawn(async move {
            let mut out_buf = Vec::new();
            let mut err_buf = Vec::new();
            let mut stdout_stream = stdout;
            let mut stderr_stream = stderr;
            let read_out = async {
                if let Some(stream) = stdout_stream.as_mut() {
                    stream.read_to_end(&mut out_buf).await
                } else {
                    Ok(0)
                }
            };
            let read_err = async {
                if let Some(stream) = stderr_stream.as_mut() {
                    stream.read_to_end(&mut err_buf).await
                } else {
                    Ok(0)
                }
            };
            let mut child_slot: Option<Child> = {
                let mut jobs = match manager.jobs.lock() {
                    Ok(jobs) => jobs,
                    Err(_) => return,
                };
                jobs.get_mut(&job_id).and_then(|job| job.child.take())
            };
            let mut timed_out = false;
            let wait = async {
                let (out_result, err_result, status) = tokio::join!(read_out, read_err, async {
                    match child_slot.as_mut() {
                        Some(child) => child.wait().await,
                        None => Ok(std::process::ExitStatus::default()),
                    }
                });
                let _ = (out_result, err_result);
                status.ok()
            };
            match tokio::time::timeout(Duration::from_secs(timeout_secs), wait).await {
                Ok(_) => {}
                Err(_) => {
                    timed_out = true;
                    if let Some(child) = child_slot.as_mut() {
                        let _ = child.start_kill();
                    }
                    let _ = child_slot.as_mut().map(|child| child.wait());
                }
            }
            let mut combined = String::from_utf8_lossy(&out_buf).to_string();
            if !err_buf.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str("--- stderr ---\n");
                combined.push_str(&String::from_utf8_lossy(&err_buf));
            }
            if timed_out {
                combined.push_str(&format!(
                    "\n--- note ---\nBackground command timed out after {timeout_secs}s and was stopped."
                ));
            }
            let _ = live_clone.lock().map(|mut live| live.push_str(&combined));
            let exit_code = async {
                match child_slot.as_mut() {
                    Some(child) => child
                        .wait()
                        .await
                        .ok()
                        .and_then(|status| status.code())
                        .map(i64::from),
                    None => None,
                }
            }
            .await
            .or_else(|| if timed_out { Some(124) } else { None });
            manager.finish_shell(&job_id, combined, exit_code, timed_out);
        });
    }

    /// Register a subagent job and return its id immediately.
    pub fn register_subagent(&self, description: &str) -> Result<String, String> {
        if self.running_count() >= MAX_CONCURRENT {
            return Err(format!("Too many background jobs (max {MAX_CONCURRENT})"));
        }
        let id = Uuid::new_v4().to_string();
        let mut jobs = self.jobs.lock().map_err(|_| "job state unavailable".to_string())?;
        jobs.insert(
            id.clone(),
            Job {
                snapshot: JobSnapshot {
                    id: id.clone(),
                    kind: JobKind::Subagent,
                    status: JobStatus::Running,
                    command: description.to_string(),
                    output: String::new(),
                    exit_code: None,
                    started_at_ms: now_ms(),
                    finished_at_ms: None,
                    conversation_id: None,
                },
                live_output: Arc::new(Mutex::new(String::new())),
                child: None,
                cancel_requested: Arc::new(Mutex::new(false)),
            },
        );
        Ok(id)
    }

    /// Complete a subagent job with its summary output.
    pub fn complete_subagent(&self, id: &str, output: String, failed: bool) -> bool {
        let completion = {
            let Ok(mut jobs) = self.jobs.lock() else { return false };
            let Some(job) = jobs.get_mut(id) else { return false };
            if job.snapshot.status != JobStatus::Running {
                return false;
            }
            let cancelled = job.cancel_requested.lock().map(|flag| *flag).unwrap_or(false);
            job.snapshot.status = if cancelled {
                JobStatus::Killed
            } else if failed {
                JobStatus::Failed
            } else {
                JobStatus::Completed
            };
            job.snapshot.output = if cancelled {
                format!("{output}\n[killed]")
            } else {
                output
            };
            job.snapshot.exit_code = Some(if failed || cancelled { 1 } else { 0 });
            job.snapshot.finished_at_ms = Some(now_ms());
            job.snapshot.clone()
        };
        self.publish_completion(completion);
        true
    }

    /// Live snapshot (running jobs expose partial output).
    pub fn snapshot(&self, id: &str) -> Option<Value> {
        let jobs = self.jobs.lock().ok()?;
        let job = jobs.get(id)?;
        let mut snapshot = job.snapshot.clone();
        if snapshot.status == JobStatus::Running {
            if let Ok(live) = job.live_output.lock() {
                if !live.is_empty() {
                    snapshot.output = live.clone();
                }
            }
        }
        Some(snapshot.to_value())
    }

    pub fn list(&self) -> Vec<Value> {
        let Ok(jobs) = self.jobs.lock() else { return Vec::new() };
        let mut out: Vec<Value> = jobs
            .values()
            .map(|job| {
                let mut snapshot = job.snapshot.clone();
                if snapshot.status == JobStatus::Running {
                    if let Ok(live) = job.live_output.lock() {
                        if !live.is_empty() {
                            snapshot.output = live.clone();
                        }
                    }
                }
                snapshot.to_value()
            })
            .collect();
        out.sort_by(|a, b| a["startedAt"].as_str().cmp(&b["startedAt"].as_str()));
        out
    }

    /// Raw snapshots (live output merged for running jobs), oldest first —
    /// the read side for the `monitor_jobs` formatter.
    pub fn list_snapshots(&self) -> Vec<JobSnapshot> {
        let Ok(jobs) = self.jobs.lock() else { return Vec::new() };
        let mut out: Vec<JobSnapshot> = jobs.values().map(live_snapshot).collect();
        out.sort_by_key(|snapshot| snapshot.started_at_ms);
        out
    }

    /// Snapshots tagged with a conversation id (Swift
    /// `BackgroundJobManager.list(conversationID:)`).
    pub fn list_snapshots_for_conversation(&self, conversation_id: &str) -> Vec<JobSnapshot> {
        self.list_snapshots()
            .into_iter()
            .filter(|snapshot| snapshot.conversation_id.as_deref() == Some(conversation_id))
            .collect()
    }

    /// Tag a job with the conversation that spawned it (the spawning tool
    /// calls this right after adopt/register, before the job can finish).
    pub fn tag_conversation(&self, id: &str, conversation_id: &str) {
        if let Ok(mut jobs) = self.jobs.lock() {
            if let Some(job) = jobs.get_mut(id) {
                job.snapshot.conversation_id = Some(conversation_id.to_string());
            }
        }
    }

    /// Wait for one job to settle, returning partial output on timeout.
    pub async fn wait(&self, id: &str, timeout_ms: u64) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let settled = self
                .jobs
                .lock()
                .ok()
                .and_then(|jobs| {
                    jobs.get(id).map(|job| {
                        let mut snapshot = job.snapshot.clone();
                        if snapshot.status == JobStatus::Running {
                            if let Ok(live) = job.live_output.lock() {
                                if !live.is_empty() {
                                    snapshot.output = live.clone();
                                }
                            }
                        }
                        snapshot
                    })
                })
                .map(|snapshot| snapshot.status != JobStatus::Running)
                .unwrap_or(true);
            if settled {
                return self.snapshot(id);
            }
            if tokio::time::Instant::now() >= deadline {
                return self.snapshot(id);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    /// Kill one job. Returns false when the id is unknown or already settled.
    pub fn kill(&self, id: &str) -> bool {
        let completion = {
            let Ok(mut jobs) = self.jobs.lock() else { return false };
            let Some(job) = jobs.get_mut(id) else { return false };
            if job.snapshot.status != JobStatus::Running {
                return false;
            }
            if let Ok(mut flag) = job.cancel_requested.lock() {
                *flag = true;
            }
            if let Some(child) = job.child.as_mut() {
                let _ = child.start_kill();
            }
            let prior_output = job.snapshot.output.clone();
            let mut output = prior_output;
            if !output.trim_end().ends_with("[killed]") {
                output.push_str("\n[killed]");
            }
            job.snapshot.status = JobStatus::Killed;
            job.snapshot.output = output;
            job.snapshot.exit_code = Some(-9);
            job.snapshot.finished_at_ms = Some(now_ms());
            job.snapshot.clone()
        };
        self.publish_completion(completion);
        true
    }

    fn publish_completion(&self, snapshot: JobSnapshot) {
        let event = EventMessage::BackgroundJobCompleted {
            task_id: snapshot.id.clone(),
            kind: snapshot.kind.label().to_string(),
            status: snapshot.status.label().to_string(),
            summary: format!(
                "{} job {} — {}",
                snapshot.kind.label(),
                snapshot.status.label(),
                snapshot.command
            ),
            conversation_id: None,
        };
        if let Ok(sink) = self.wake_sink.lock() {
            if let Some(sink) = sink.as_ref() {
                sink.emit(event);
            }
        }
        if let Ok(mut pending) = self.pending.lock() {
            pending.push(json!({
                "id": snapshot.id,
                "status": snapshot.status.label(),
                "kind": snapshot.kind.label(),
                "command": snapshot.command,
                "summary": format!("{} job finished", snapshot.kind.label()),
            }));
            let overflow = pending.len().saturating_sub(MAX_PENDING_COMPLETIONS);
            if overflow > 0 {
                pending.drain(..overflow);
            }
        }
    }

    /// Drain pending completion records (host-side journaling).
    pub fn take_pending_completions(&self) -> Vec<Value> {
        self.pending
            .lock()
            .map(|mut pending| std::mem::take(&mut *pending))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NoopEventSink;

    #[tokio::test]
    async fn shell_jobs_capture_output_and_complete() {
        let manager = Arc::new(BackgroundJobs::new());
        manager.set_wake_sink(Arc::new(NoopEventSink));
        let temp = tempfile::tempdir().unwrap();
        let id = manager
            .start_shell("echo hello && echo done".into(), temp.path(), 30)
            .unwrap();
        let settled = manager.wait(&id, 5000).await.unwrap();
        assert_eq!(settled["status"], "completed");
        assert!(settled["output"].as_str().unwrap().contains("hello"));
        assert!(settled["output"].as_str().unwrap().contains("done"));
        let list = manager.list();
        assert_eq!(list.len(), 1);
        // Completed job is no longer killable; unknown ids fail.
        assert!(!manager.kill(&id));
        assert!(!manager.kill("missing"));
        assert!(!manager.complete_subagent(&id, "x".into(), false));
        let pending = manager.take_pending_completions();
        assert_eq!(pending.len(), 1);
    }

    #[tokio::test]
    async fn subagent_jobs_complete_or_get_killed() {
        let manager = Arc::new(BackgroundJobs::new());
        manager.set_wake_sink(Arc::new(NoopEventSink));
        let id = manager.register_subagent("explore the tree").unwrap();
        let running = manager.snapshot(&id).unwrap();
        assert_eq!(running["status"], "running");
        assert_eq!(running["kind"], "subagent");
        manager.complete_subagent(&id, "found 3 files".into(), false);
        let done = manager.snapshot(&id).unwrap();
        assert_eq!(done["status"], "completed");
        assert!(done["output"].as_str().unwrap().contains("found 3 files"));

        let id2 = manager.register_subagent("second").unwrap();
        assert!(manager.kill(&id2));
        let killed = manager.snapshot(&id2).unwrap();
        assert_eq!(killed["status"], "killed");
        assert!(killed["output"].as_str().unwrap().contains("[killed]"));
        // Killing twice or completing a killed job is a no-op.
        assert!(!manager.kill(&id2));
        assert!(!manager.complete_subagent(&id2, "late".into(), true));
    }
}
