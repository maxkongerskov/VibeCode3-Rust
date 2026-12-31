//! Scheduled-automation tools (AgentCore CronTools parity).
//!
//! Port of `Sources/AgentCore/Tools/Builtins/CronTools.swift`: the four
//! model-facing schedule verbs — `cron_create`, `cron_list`,
//! `cron_update`, `cron_delete` — over the same per-task persistence the
//! Swift `ScheduledTaskStore` owns: one JSON file per task at
//! `<store>/scheduledTasks/<UUID>.json`, ISO8601 dates, newest-first load
//! order, corrupt files skipped.
//!
//! Harness adaptation of the store location only: Swift defaults to
//! `~/Library/Application Support/VibeCoder/scheduledTasks` (shared with the
//! Scheduled UI); the Rust harness roots engine-owned state under its store
//! directory like hooks (`<store>/engine/hooks.json`) and memory
//! (`<store>/memory`), so schedules live at `<store>/scheduledTasks`.
//!
//! Permission semantics (Swift `ToolAuthorization`): all four tools register
//! `.mutates`. The three mutations are the "confirm-card family" — Plan mode
//! denies them with the Swift copy, every other non-full mode asks before
//! the tool body runs (the engine's `authorize` + approval row; Swift's
//! `ShellApprovalCoordinator` card) — while `cron_list` is a pure list the
//! Swift authorization pipeline short-circuits to allow even in Plan mode.
//! `permissions.rs` carries those exact gates; the tool bodies re-check Plan
//! mode as defense in depth (Swift `requireConfirmCard` does the same).

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::tools::{arg_i64, arg_str, ToolOutcome, ToolRuntime};

/// Swift `CronToolSupport.maxTasks`.
pub const MAX_TASKS: usize = 20;

/// Swift `CronToolSupport.appOpenNote` — the scheduler is in-process, so
/// schedules fire only while the app is open.
pub const APP_OPEN_NOTE: &str = "Schedules run only while the app is open.";

/// Swift plan-mode denial for schedule mutations
/// (`CronToolSupport.requireConfirmCard`; the copy is shared with
/// `ToolAuthorization.afterPlanApproveAsk`).
pub const PLAN_MODE_BLOCKED: &str = "Plan mode: scheduling is blocked. Switch to Ask after the plan is approved. File edits then wait in the composer.";

// ───────────────────────────── model ─────────────────────────────

/// Swift `TaskFrequency` — rawValues are the wire and store strings and the
/// schema enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskFrequency {
    Manual,
    Hourly,
    Daily,
    Weekdays,
    Weekly,
}

pub const ALL_FREQUENCIES: &[&str] = &["manual", "hourly", "daily", "weekdays", "weekly"];

impl TaskFrequency {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskFrequency::Manual => "manual",
            TaskFrequency::Hourly => "hourly",
            TaskFrequency::Daily => "daily",
            TaskFrequency::Weekdays => "weekdays",
            TaskFrequency::Weekly => "weekly",
        }
    }
}

/// Swift `CronToolSupport.parseFrequency` — trim + lowercase, exact match.
pub fn parse_frequency(raw: &str) -> Option<TaskFrequency> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "manual" => Some(TaskFrequency::Manual),
        "hourly" => Some(TaskFrequency::Hourly),
        "daily" => Some(TaskFrequency::Daily),
        "weekdays" => Some(TaskFrequency::Weekdays),
        "weekly" => Some(TaskFrequency::Weekly),
        _ => None,
    }
}

/// Swift `ScheduledTask` — the persisted JSON shape (camelCase Swift field
/// names). Fields are declared in alphabetical order so the pretty-printed
/// file matches Swift's `.sortedKeys` encoder; optional fields serialize as
/// `null` like Swift's synthesized `Codable`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledTask {
    pub ask_mode: String,
    pub created_at: String,
    pub frequency: TaskFrequency,
    pub id: String,
    pub last_fired_at: Option<String>,
    #[serde(rename = "lastRunConversationID")]
    pub last_run_conversation_id: Option<String>,
    pub long_prompt: String,
    pub name: String,
    pub project_folder: Option<String>,
    pub setup_complete: bool,
    pub short_prompt: String,
    pub task_kind: String,
    pub time_of_day_minutes: Option<i64>,
}

impl ScheduledTask {
    /// New task with Swift's tool-created defaults: fresh UUID (canonical
    /// uppercase string, like `UUID().uuidString`), `askMode: "ask"`, empty
    /// `taskKind`, `setupComplete: true` (Swift CronCreateTool passes all
    /// of these explicitly).
    fn new(
        name: String,
        prompt: String,
        project_folder: Option<String>,
        frequency: TaskFrequency,
        time_of_day_minutes: Option<i64>,
    ) -> Self {
        Self {
            ask_mode: "ask".into(),
            created_at: now_iso8601(),
            frequency,
            id: new_uuid_string(),
            last_fired_at: None,
            last_run_conversation_id: None,
            long_prompt: prompt.clone(),
            name,
            project_folder,
            setup_complete: true,
            short_prompt: prompt,
            task_kind: String::new(),
            time_of_day_minutes,
        }
    }

    /// Swift's `.iso8601` date strategy: every date field must parse, and
    /// `lastRunConversationID` must be a UUID, or the whole file decode
    /// fails.
    fn decodes_like_swift(&self) -> bool {
        if parse_iso8601(&self.created_at).is_none() {
            return false;
        }
        if let Some(fired) = self.last_fired_at.as_deref() {
            if parse_iso8601(fired).is_none() {
                return false;
            }
        }
        if let Some(conversation) = self.last_run_conversation_id.as_deref() {
            if Uuid::parse_str(conversation).is_err() {
                return false;
            }
        }
        true
    }
}

/// ISO8601 UTC with integer seconds — Swift `ISO8601DateFormatter` /
/// `.iso8601` date strategy format.
fn now_iso8601() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse_iso8601(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|stamp| stamp.with_timezone(&Utc))
}

/// Canonical uppercase hyphenated UUID string (Swift `UUID.uuidString`).
fn new_uuid_string() -> String {
    canonical_uuid(&Uuid::new_v4())
}

fn canonical_uuid(uuid: &Uuid) -> String {
    uuid.hyphenated().to_string().to_uppercase()
}

/// Swift `CronToolSupport.parseID` — trim + UUID parse; results echo the
/// canonical uppercase rendering.
pub fn parse_id(raw: &str) -> Option<String> {
    Uuid::parse_str(raw.trim())
        .ok()
        .map(|uuid| canonical_uuid(&uuid))
}

// ───────────────────────────── store ─────────────────────────────

/// JSON-file persistence for scheduled tasks: one file per task at
/// `<directory>/<uuid>.json` (Swift `ScheduledTaskStore`). Scans are
/// stateless here — the Swift tools resolve a fresh store actor per call
/// too, so every invocation re-reads the folder and the file is the truth.
pub struct ScheduledTaskStore {
    directory: PathBuf,
}

impl ScheduledTaskStore {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    /// Default location for the harness: Swift keeps schedules in its
    /// app-support `scheduledTasks` folder; the Rust harness roots
    /// engine-owned state under its store directory.
    pub fn default_for(store_dir: &Path) -> Self {
        Self::new(store_dir.join("scheduledTasks"))
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn file_path(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.json"))
    }

    /// Scan the folder, decode `*.json` task files, skip corrupt ones
    /// (Swift logs through `SessionLog` and keeps loading), newest first.
    pub fn load(&self) -> Vec<ScheduledTask> {
        let _ = fs::create_dir_all(&self.directory);
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return Vec::new();
        };
        let mut tasks = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(task) = serde_json::from_str::<ScheduledTask>(&text) {
                if task.decodes_like_swift() {
                    tasks.push(task);
                }
            }
        }
        tasks.sort_by(|a, b| {
            let a = parse_iso8601(&a.created_at).map(|stamp| stamp.timestamp_millis());
            let b = parse_iso8601(&b.created_at).map(|stamp| stamp.timestamp_millis());
            b.cmp(&a)
        });
        tasks
    }

    /// Atomically persist one task file (Swift `save(_:)` with the
    /// `.atomic` write option).
    pub fn save(&self, task: &ScheduledTask) -> Result<(), String> {
        fs::create_dir_all(&self.directory).map_err(|error| error.to_string())?;
        let json = serde_json::to_string_pretty(task).map_err(|error| error.to_string())?;
        let path = self.file_path(&task.id);
        let tmp = self
            .directory
            .join(format!("{}.{}.tmp", task.id, std::process::id()));
        fs::write(&tmp, json.as_bytes()).map_err(|error| error.to_string())?;
        fs::rename(&tmp, &path).map_err(|error| error.to_string())
    }

    /// Delete one task file; a missing file is fine (Swift `try?`).
    pub fn remove(&self, id: &str) {
        let _ = fs::remove_file(self.file_path(id));
    }
}

/// UUID-value lookup (Swift `task(id:)` compares `UUID`s, so case and
/// input formatting do not matter).
fn find_task<'a>(tasks: &'a [ScheduledTask], id: &str) -> Option<&'a ScheduledTask> {
    tasks.iter().find(|task| task.id.eq_ignore_ascii_case(id))
}

// ───────────────────────── support (CronToolSupport) ─────────────────────────

/// `nil` minutes means "not provided" (or JSON null). Non-nil error is a
/// tool message. Swift `parseTimeOfDayMinutes`.
fn parse_time_of_day_minutes(args: &Value) -> (Option<i64>, Option<String>) {
    match args.get("timeOfDayMinutes") {
        None | Some(Value::Null) => (None, None),
        Some(_) => match arg_i64(args, "timeOfDayMinutes") {
            Some(minutes) if (0..=1439).contains(&minutes) => (Some(minutes), None),
            _ => (
                None,
                Some("Error: timeOfDayMinutes must be an integer from 0 to 1439.".into()),
            ),
        },
    }
}

/// Swift `parseProjectFolder`: absent keeps the default, empty clears to
/// `nil`, otherwise tilde-expand. Relative paths are left as written (Swift
/// only expands `~` here, unlike the harness `resolve_path`).
fn parse_project_folder(raw: Option<&str>, default_folder: Option<String>) -> Option<String> {
    match raw {
        None => default_folder,
        Some(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed == "~" {
                return home_dir();
            }
            if let Some(rest) = trimmed.strip_prefix("~/") {
                return home_dir().map(|home| format!("{home}/{rest}"));
            }
            Some(trimmed.to_string())
        }
    }
}

fn home_dir() -> Option<String> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| home.to_string_lossy().to_string())
}

/// Swift `formatTime`: "—" for no time, else clamped `HH:MM`.
fn format_time(minutes: Option<i64>) -> String {
    let Some(minutes) = minutes else {
        return "—".into();
    };
    let clamped = minutes.clamp(0, 1439);
    format!("{:02}:{:02}", clamped / 60, clamped % 60)
}

fn format_last_fired(task: &ScheduledTask) -> &str {
    task.last_fired_at.as_deref().unwrap_or("never")
}

/// Swift `CronToolSupport.render` — the five-field body shared by create,
/// list and update results.
fn render(task: &ScheduledTask) -> String {
    [
        format!("id: {}", task.id),
        format!("name: {}", task.name),
        format!("frequency: {}", task.frequency.as_str()),
        format!("time: {}", format_time(task.time_of_day_minutes)),
        format!("last_fired: {}", format_last_fired(task)),
    ]
    .join("\n")
}

fn unknown_frequency(raw: &str) -> String {
    format!(
        "Error: unknown frequency '{raw}'. Use one of: manual, hourly, daily, weekdays, weekly."
    )
}

fn invalid_id(raw: &str) -> String {
    format!("Error: invalid schedule id '{raw}'.")
}

fn unknown_id(id: &str) -> String {
    format!("Error: no schedule with id '{id}'. Use cron_list.")
}

/// Plan-mode gate for schedule mutations (Swift `requireConfirmCard`'s
/// plan branch). The engine's `authorize` denies first with the same copy;
/// this keeps direct `execute_tool` dispatch honest too.
fn plan_mode_gate(runtime: &ToolRuntime) -> Option<ToolOutcome> {
    (runtime.permission == vibe_protocol::ExecutionMode::Plan)
        .then(|| ToolOutcome::error(PLAN_MODE_BLOCKED))
}

// ───────────────────────────── tools ─────────────────────────────

/// `cron_create` — Swift `CronCreateTool.execute`, same validation order:
/// name, prompt, frequency, timeOfDayMinutes, limit (20), then persist.
pub fn tool_cron_create(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let name = match arg_str(args, "name") {
        Ok(value) => value.trim().to_string(),
        Err(error) => return ToolOutcome::error(format!("cron_create: {error}")),
    };
    let prompt = match arg_str(args, "prompt") {
        Ok(value) => value.trim().to_string(),
        Err(error) => return ToolOutcome::error(format!("cron_create: {error}")),
    };
    let frequency_raw = match arg_str(args, "frequency") {
        Ok(value) => value.to_string(),
        Err(error) => return ToolOutcome::error(format!("cron_create: {error}")),
    };

    if name.is_empty() {
        return ToolOutcome::error("Error: name must not be empty.");
    }
    if prompt.is_empty() {
        return ToolOutcome::error("Error: prompt must not be empty.");
    }
    let Some(frequency) = parse_frequency(&frequency_raw) else {
        return ToolOutcome::error(unknown_frequency(&frequency_raw));
    };
    let (minutes, time_error) = parse_time_of_day_minutes(args);
    if let Some(message) = time_error {
        return ToolOutcome::error(message);
    }

    let store = ScheduledTaskStore::default_for(&runtime.store_dir);
    if store.load().len() >= MAX_TASKS {
        return ToolOutcome::error("Error: do not retry; schedule limit reached");
    }

    // Swift defaults the folder to `context.usableWorkspaceRoot?.path` —
    // the worktree when isolation is on, else the project root.
    let default_folder = Some(runtime.workspace.to_string_lossy().to_string());
    let project_folder = parse_project_folder(
        args.get("projectFolder").and_then(Value::as_str),
        default_folder,
    );

    // Swift checks Plan mode here (`requireConfirmCard`) after the limit
    // and folder parsing, right before persisting.
    if let Some(blocked) = plan_mode_gate(runtime) {
        return blocked;
    }

    let task = ScheduledTask::new(name, prompt, project_folder, frequency, minutes);
    if let Err(error) = store.save(&task) {
        return ToolOutcome::error(format!("cron_create: could not persist schedule: {error}"));
    }
    ToolOutcome::ok(format!(
        "Created schedule.\n{}\n\n{}",
        render(&task),
        APP_OPEN_NOTE
    ))
}

/// `cron_list` — Swift `CronListTool.execute`.
pub fn tool_cron_list(runtime: &ToolRuntime) -> ToolOutcome {
    let tasks = ScheduledTaskStore::default_for(&runtime.store_dir).load();
    if tasks.is_empty() {
        return ToolOutcome::ok("No scheduled tasks.");
    }
    let body = tasks.iter().map(render).collect::<Vec<_>>().join("\n\n");
    ToolOutcome::ok(format!(
        "{} scheduled task(s). {}\n\n{}",
        tasks.len(),
        APP_OPEN_NOTE,
        body
    ))
}

/// `cron_update` — Swift `CronUpdateTool.execute`: only the passed fields
/// change; the id and run history survive. Presence of `timeOfDayMinutes`
/// (null included) means "change the time" — null clears it.
pub fn tool_cron_update(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let id_raw = match arg_str(args, "id") {
        Ok(value) => value.to_string(),
        Err(error) => return ToolOutcome::error(format!("cron_update: {error}")),
    };
    let Some(id) = parse_id(&id_raw) else {
        return ToolOutcome::error(invalid_id(&id_raw));
    };

    // Swift `stringOptional` — a non-string value counts as absent.
    let name_in = args.get("name").and_then(Value::as_str);
    let prompt_in = args.get("prompt").and_then(Value::as_str);
    let frequency_in = args.get("frequency").and_then(Value::as_str);
    let folder_in = args.get("projectFolder").and_then(Value::as_str);
    let has_time = args.get("timeOfDayMinutes").is_some();

    if name_in.is_none()
        && prompt_in.is_none()
        && frequency_in.is_none()
        && folder_in.is_none()
        && !has_time
    {
        return ToolOutcome::error(
            "Error: nothing to update — pass name, prompt, frequency, timeOfDayMinutes, or projectFolder.",
        );
    }

    let store = ScheduledTaskStore::default_for(&runtime.store_dir);
    let tasks = store.load();
    let Some(task) = find_task(&tasks, &id) else {
        return ToolOutcome::error(unknown_id(&id));
    };
    let mut task = task.clone();

    if let Some(name_in) = name_in {
        let name = name_in.trim().to_string();
        if name.is_empty() {
            return ToolOutcome::error("Error: name must not be empty.");
        }
        task.name = name;
    }
    if let Some(prompt_in) = prompt_in {
        let prompt = prompt_in.trim().to_string();
        if prompt.is_empty() {
            return ToolOutcome::error("Error: prompt must not be empty.");
        }
        task.short_prompt = prompt.clone();
        task.long_prompt = prompt;
    }
    if let Some(frequency_in) = frequency_in {
        let Some(frequency) = parse_frequency(frequency_in) else {
            return ToolOutcome::error(unknown_frequency(frequency_in));
        };
        task.frequency = frequency;
    }
    if has_time {
        let (minutes, time_error) = parse_time_of_day_minutes(args);
        if let Some(message) = time_error {
            return ToolOutcome::error(message);
        }
        task.time_of_day_minutes = minutes;
    }
    if let Some(folder_in) = folder_in {
        task.project_folder = parse_project_folder(Some(folder_in), None);
    }

    // Swift: `requireConfirmCard` runs after field validation, right
    // before `store.update`.
    if let Some(blocked) = plan_mode_gate(runtime) {
        return blocked;
    }

    if let Err(error) = store.save(&task) {
        return ToolOutcome::error(format!("cron_update: could not persist schedule: {error}"));
    }
    ToolOutcome::ok(format!("Updated schedule.\n{}", render(&task)))
}

/// `cron_delete` — Swift `CronDeleteTool.execute`.
pub fn tool_cron_delete(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let id_raw = match arg_str(args, "id") {
        Ok(value) => value.to_string(),
        Err(error) => return ToolOutcome::error(format!("cron_delete: {error}")),
    };
    let Some(id) = parse_id(&id_raw) else {
        return ToolOutcome::error(invalid_id(&id_raw));
    };

    let store = ScheduledTaskStore::default_for(&runtime.store_dir);
    let tasks = store.load();
    let Some(task) = find_task(&tasks, &id) else {
        return ToolOutcome::error(unknown_id(&id));
    };

    // Swift: `requireConfirmCard` runs after the lookup, right before
    // `store.remove`.
    if let Some(blocked) = plan_mode_gate(runtime) {
        return blocked;
    }

    let (name, task_id) = (task.name.clone(), task.id.clone());
    store.remove(&task_id);
    ToolOutcome::ok(format!("Deleted schedule {task_id} ({name})."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use crate::tools::execute_tool;
    use crate::tools::test_support::runtime_with_store;
    use vibe_protocol::ExecutionMode;

    fn cancel() -> CancellationToken {
        CancellationToken::new()
    }

    /// Workspace + store tempdirs owned by the test, wired into a runtime.
    fn runtime() -> (tempfile::TempDir, tempfile::TempDir, ToolRuntime) {
        let workspace = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let runtime = runtime_with_store(workspace.path(), store.path());
        (workspace, store, runtime)
    }

    #[test]
    fn store_writes_swift_shape_one_file_per_task() {
        let store = tempfile::tempdir().unwrap();
        let scheduled = ScheduledTaskStore::default_for(store.path());
        let task = ScheduledTask::new(
            "morning".into(),
            "do the thing".into(),
            Some("/tmp/proj".into()),
            TaskFrequency::Daily,
            Some(540),
        );
        scheduled.save(&task).unwrap();

        let path = scheduled.directory().join(format!("{}.json", task.id));
        let text = fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["id"], serde_json::json!(task.id));
        assert_eq!(value["askMode"], serde_json::json!("ask"));
        assert_eq!(value["frequency"], serde_json::json!("daily"));
        assert_eq!(value["timeOfDayMinutes"], serde_json::json!(540));
        assert_eq!(value["shortPrompt"], serde_json::json!("do the thing"));
        assert_eq!(value["longPrompt"], serde_json::json!("do the thing"));
        assert_eq!(value["projectFolder"], serde_json::json!("/tmp/proj"));
        assert_eq!(value["setupComplete"], serde_json::json!(true));
        assert_eq!(value["taskKind"], serde_json::json!(""));
        assert_eq!(value["lastFiredAt"], serde_json::Value::Null);
        assert_eq!(value["lastRunConversationID"], serde_json::Value::Null);
        assert!(value["createdAt"].as_str().unwrap().ends_with('Z'));

        // Keys are written in Swift's .sortedKeys order.
        let keys: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("  \""))
            .map(|line| {
                let rest = &line[2..];
                let end = rest.find("\":").expect("key line");
                &rest[1..end]
            })
            .collect();
        assert_eq!(
            keys,
            [
                "askMode",
                "createdAt",
                "frequency",
                "id",
                "lastFiredAt",
                "lastRunConversationID",
                "longPrompt",
                "name",
                "projectFolder",
                "setupComplete",
                "shortPrompt",
                "taskKind",
                "timeOfDayMinutes"
            ]
        );

        // One file per task; a fresh store over the same directory reads
        // the same schedule back.
        let reopened = ScheduledTaskStore::default_for(store.path());
        let tasks = reopened.load();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, task.id);

        // Corrupt files are skipped, not fatal (Swift logs and loads on).
        fs::write(reopened.directory().join("not-a-task.json"), "{ nope").unwrap();
        assert_eq!(reopened.load().len(), 1);
    }

    #[test]
    fn store_load_sorts_newest_first_and_skips_bad_dates() {
        let store = tempfile::tempdir().unwrap();
        let scheduled = ScheduledTaskStore::default_for(store.path());
        let mut older =
            ScheduledTask::new("old".into(), "p".into(), None, TaskFrequency::Manual, None);
        older.created_at = "2020-01-01T00:00:00Z".into();
        let mut newer =
            ScheduledTask::new("new".into(), "p".into(), None, TaskFrequency::Manual, None);
        newer.created_at = "2030-01-01T00:00:00Z".into();
        scheduled.save(&older).unwrap();
        scheduled.save(&newer).unwrap();

        let loaded = scheduled.load();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "new");
        assert_eq!(loaded[1].name, "old");

        // A non-ISO createdAt fails Swift's .iso8601 date strategy; the
        // whole file is skipped.
        let mut bad =
            ScheduledTask::new("bad".into(), "p".into(), None, TaskFrequency::Manual, None);
        bad.created_at = "yesterday".into();
        scheduled.save(&bad).unwrap();
        assert_eq!(scheduled.load().len(), 2);
    }

    #[tokio::test]
    async fn cron_create_list_update_delete_round_trip() {
        let (workspace, _store, runtime) = runtime();
        let cancel = cancel();

        let created = execute_tool(
            "cron_create",
            r#"{"name":"every weekday at 9","prompt":"summarize the news","frequency":"daily","timeOfDayMinutes":540}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert!(!created.is_error, "{}", created.content);
        assert!(created.content.starts_with("Created schedule.\nid: "));
        assert!(created.content.contains("name: every weekday at 9"));
        assert!(created.content.contains("frequency: daily"));
        assert!(created.content.contains("time: 09:00"));
        assert!(created.content.contains("last_fired: never"));
        assert!(created.content.ends_with(APP_OPEN_NOTE));

        // The task persisted with the workspace as its default folder.
        let scheduled = ScheduledTaskStore::default_for(&runtime.store_dir);
        let tasks = scheduled.load();
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            tasks[0].project_folder.as_deref(),
            Some(workspace.path().to_str().unwrap())
        );
        let id = tasks[0].id.clone();

        let listed = execute_tool("cron_list", "{}", &runtime, &cancel).await;
        assert!(!listed.is_error, "{}", listed.content);
        assert!(listed
            .content
            .starts_with("1 scheduled task(s). Schedules run only while the app is open."));
        assert!(listed.content.contains(&format!("id: {id}")));

        // Update: rename + retime, keeping the id, prompt and history.
        let updated = execute_tool(
            "cron_update",
            &format!(r#"{{"id":"{id}","name":"morning digest","timeOfDayMinutes":480}}"#),
            &runtime,
            &cancel,
        )
        .await;
        assert!(!updated.is_error, "{}", updated.content);
        assert!(updated.content.contains("Updated schedule.\nid: "));
        assert!(updated.content.contains("name: morning digest"));
        assert!(updated.content.contains("time: 08:00"));
        assert!(updated.content.contains("frequency: daily"));
        {
            let tasks = ScheduledTaskStore::default_for(&runtime.store_dir).load();
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].id, id);
            assert_eq!(tasks[0].short_prompt, "summarize the news");
        }

        // Explicit null clears the time (Swift treats NSNull as "clear").
        let cleared = execute_tool(
            "cron_update",
            &format!(r#"{{"id":"{id}","timeOfDayMinutes":null}}"#),
            &runtime,
            &cancel,
        )
        .await;
        assert!(!cleared.is_error, "{}", cleared.content);
        assert!(cleared.content.contains("time: —"));

        let deleted = execute_tool(
            "cron_delete",
            &format!(r#"{{"id":"{id}"}}"#),
            &runtime,
            &cancel,
        )
        .await;
        assert!(!deleted.is_error, "{}", deleted.content);
        assert_eq!(
            deleted.content,
            format!("Deleted schedule {id} (morning digest).")
        );
        assert_eq!(
            ScheduledTaskStore::default_for(&runtime.store_dir)
                .load()
                .len(),
            0
        );

        let emptied = execute_tool("cron_list", "{}", &runtime, &cancel).await;
        assert_eq!(emptied.content, "No scheduled tasks.");
    }

    #[tokio::test]
    async fn cron_persistence_survives_store_restart() {
        let workspace = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let runtime = runtime_with_store(workspace.path(), store.path());
        let cancel = cancel();

        let created = execute_tool(
            "cron_create",
            r#"{"name":"weekly sweep","prompt":"clean up","frequency":"weekly","timeOfDayMinutes":0}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert!(!created.is_error, "{}", created.content);

        // A brand-new store instance (fresh process, same directory) reads
        // the same schedule file, and a fresh runtime lists it.
        let reopened = ScheduledTaskStore::default_for(store.path());
        let tasks = reopened.load();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name, "weekly sweep");
        assert_eq!(tasks[0].frequency, TaskFrequency::Weekly);
        assert_eq!(tasks[0].time_of_day_minutes, Some(0));

        let runtime2 = runtime_with_store(workspace.path(), store.path());
        let listed = execute_tool("cron_list", "{}", &runtime2, &cancel).await;
        assert!(listed.content.contains("weekly sweep"));
        assert!(listed.content.contains("time: 00:00"));
    }

    #[tokio::test]
    async fn cron_create_validates_schedule_fields() {
        let (_workspace, _store, runtime) = runtime();
        let cancel = cancel();

        let empty_name = execute_tool(
            "cron_create",
            r#"{"name":"  ","prompt":"p","frequency":"daily"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(empty_name.content, "Error: name must not be empty.");
        assert!(empty_name.is_error);

        let empty_prompt = execute_tool(
            "cron_create",
            r#"{"name":"n","prompt":"","frequency":"daily"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(empty_prompt.content, "Error: prompt must not be empty.");

        let bad_frequency = execute_tool(
            "cron_create",
            r#"{"name":"n","prompt":"p","frequency":"fortnightly"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            bad_frequency.content,
            "Error: unknown frequency 'fortnightly'. Use one of: manual, hourly, daily, weekdays, weekly."
        );

        // Frequency is trim + lowercase tolerant, like Swift.
        let spaced = execute_tool(
            "cron_create",
            r#"{"name":"n","prompt":"p","frequency":" DAILY "}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert!(!spaced.is_error, "{}", spaced.content);

        let bad_time = execute_tool(
            "cron_create",
            r#"{"name":"n2","prompt":"p","frequency":"hourly","timeOfDayMinutes":1440}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            bad_time.content,
            "Error: timeOfDayMinutes must be an integer from 0 to 1439."
        );

        let negative_time = execute_tool(
            "cron_create",
            r#"{"name":"n3","prompt":"p","frequency":"daily","timeOfDayMinutes":-1}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            negative_time.content,
            "Error: timeOfDayMinutes must be an integer from 0 to 1439."
        );
    }

    #[tokio::test]
    async fn cron_create_enforces_schedule_limit() {
        let (_workspace, _store, runtime) = runtime();
        let cancel = cancel();

        for index in 0..MAX_TASKS {
            let created = execute_tool(
                "cron_create",
                &format!(r#"{{"name":"n{index}","prompt":"p","frequency":"manual"}}"#),
                &runtime,
                &cancel,
            )
            .await;
            assert!(!created.is_error, "{}", created.content);
        }
        let over = execute_tool(
            "cron_create",
            r#"{"name":"one too many","prompt":"p","frequency":"manual"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(over.content, "Error: do not retry; schedule limit reached");
        assert!(over.is_error);
        assert_eq!(
            ScheduledTaskStore::default_for(&runtime.store_dir)
                .load()
                .len(),
            MAX_TASKS
        );
    }

    #[tokio::test]
    async fn cron_update_and_delete_validate_ids_and_fields() {
        let (_workspace, _store, runtime) = runtime();
        let cancel = cancel();

        let invalid = execute_tool(
            "cron_update",
            r#"{"id":"nope","name":"x"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(invalid.content, "Error: invalid schedule id 'nope'.");

        let created = execute_tool(
            "cron_create",
            r#"{"name":"n","prompt":"p","frequency":"daily"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert!(!created.is_error, "{}", created.content);
        let id = ScheduledTaskStore::default_for(&runtime.store_dir).load()[0]
            .id
            .clone();

        let unknown = execute_tool(
            "cron_update",
            r#"{"id":"00000000-0000-0000-0000-000000000000","name":"x"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            unknown.content,
            "Error: no schedule with id '00000000-0000-0000-0000-000000000000'. Use cron_list."
        );

        let nothing = execute_tool(
            "cron_update",
            &format!(r#"{{"id":"{id}"}}"#),
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            nothing.content,
            "Error: nothing to update — pass name, prompt, frequency, timeOfDayMinutes, or projectFolder."
        );

        let empty_name = execute_tool(
            "cron_update",
            &format!(r#"{{"id":"{id}","name":"  "}}"#),
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(empty_name.content, "Error: name must not be empty.");

        let bad_frequency = execute_tool(
            "cron_update",
            &format!(r#"{{"id":"{id}","frequency":"biannual"}}"#),
            &runtime,
            &cancel,
        )
        .await;
        assert_eq!(
            bad_frequency.content,
            "Error: unknown frequency 'biannual'. Use one of: manual, hourly, daily, weekdays, weekly."
        );

        // Empty projectFolder clears; a folder value replaces.
        let cleared = execute_tool(
            "cron_update",
            &format!(r#"{{"id":"{id}","projectFolder":""}}"#),
            &runtime,
            &cancel,
        )
        .await;
        assert!(!cleared.is_error, "{}", cleared.content);
        assert_eq!(
            ScheduledTaskStore::default_for(&runtime.store_dir).load()[0].project_folder,
            None
        );

        let delete_unknown =
            execute_tool("cron_delete", r#"{"id":"zzz"}"#, &runtime, &cancel).await;
        assert_eq!(delete_unknown.content, "Error: invalid schedule id 'zzz'.");
    }

    #[tokio::test]
    async fn cron_mutations_are_blocked_in_plan_mode_with_swift_copy() {
        let (_workspace, _store, mut runtime) = runtime();
        runtime.permission = ExecutionMode::Plan;
        let cancel = cancel();

        let created = execute_tool(
            "cron_create",
            r#"{"name":"n","prompt":"p","frequency":"daily"}"#,
            &runtime,
            &cancel,
        )
        .await;
        assert!(created.is_error);
        assert_eq!(created.content, PLAN_MODE_BLOCKED);
        assert_eq!(
            ScheduledTaskStore::default_for(&runtime.store_dir)
                .load()
                .len(),
            0
        );

        // cron_list stays available in Plan mode (Swift short-circuits
        // cron_list to allow before the plan gate).
        let listed = execute_tool("cron_list", "{}", &runtime, &cancel).await;
        assert!(!listed.is_error, "{}", listed.content);
        assert_eq!(listed.content, "No scheduled tasks.");
    }

    #[test]
    fn time_parsing_edge_cases() {
        assert_eq!(parse_time_of_day_minutes(&json!({})), (None, None));
        assert_eq!(
            parse_time_of_day_minutes(&json!({"timeOfDayMinutes": null})),
            (None, None)
        );
        assert_eq!(
            parse_time_of_day_minutes(&json!({"timeOfDayMinutes": 0})),
            (Some(0), None)
        );
        assert_eq!(
            parse_time_of_day_minutes(&json!({"timeOfDayMinutes": 1439})),
            (Some(1439), None)
        );
        assert_eq!(
            parse_time_of_day_minutes(&json!({"timeOfDayMinutes": "540"})),
            (Some(540), None)
        );
        let (_, error) = parse_time_of_day_minutes(&json!({"timeOfDayMinutes": true}));
        assert_eq!(
            error.as_deref(),
            Some("Error: timeOfDayMinutes must be an integer from 0 to 1439.")
        );
    }

    #[test]
    fn project_folder_tilde_expansion() {
        let home = std::env::var("HOME").unwrap_or_default();
        assert_eq!(
            parse_project_folder(None, Some("/default".into())),
            Some("/default".into())
        );
        assert_eq!(parse_project_folder(Some("  "), None), None);
        assert_eq!(
            parse_project_folder(Some("~/Projects/x"), None),
            Some(format!("{home}/Projects/x"))
        );
        assert_eq!(
            parse_project_folder(Some("/abs/path"), None),
            Some("/abs/path".into())
        );
        assert_eq!(
            parse_project_folder(Some("relative/stays"), None),
            Some("relative/stays".into())
        );
    }
}
