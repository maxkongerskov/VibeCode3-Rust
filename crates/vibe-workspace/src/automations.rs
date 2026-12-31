//! Durable automation records: schedule math and sanitization.
//!
//! Faithful port of `src/modules/protocol/automations.ts` (VibeCode2): the same
//! due rules (local-time hour/day boundaries, weekday filter, minute intervals)
//! and the same stored-field validation, so the Tauri shell's scheduler ticks
//! behave exactly like the Electron main process's `setInterval` loop.

use chrono::{Local, TimeZone};
use serde_json::{json, Map, Value};

const MAX_AUTOMATIONS: usize = 200;
const MAX_RUNS: usize = 30;

fn clean_string(value: Option<&Value>, max: usize) -> Option<String> {
    let text = value?.as_str()?.trim();
    if text.is_empty() || text.len() > max {
        return None;
    }
    Some(text.to_string())
}

fn finite_f64(value: Option<&Value>) -> Option<f64> {
    value?.as_f64().filter(|number| number.is_finite())
}

fn finite_u64(value: Option<&Value>) -> Option<u64> {
    finite_f64(value).map(|number| number.max(0.0) as u64)
}

/// Local-time components used by the hourly/daily/weekday rules.
fn local_parts(now_ms: u64) -> (i32, u32, u32, u32, u32, u32) {
    let Some(local) = Local.timestamp_millis_opt(now_ms as i64).single() else {
        return (0, 0, 0, 0, 0, 0);
    };
    use chrono::Datelike;
    use chrono::Timelike;
    (
        local.year(),
        local.month(),
        local.day(),
        local.hour(),
        local.minute(),
        local.weekday().number_from_sunday(),
    )
}

/// True when a task should run at `now_ms` — the exact TS `automationDue` rules:
/// disabled/manual/empty-prompt never run; `every` uses elapsed minutes;
/// `hourly` re-runs when the local hour changes; daily/weekday wait for the
/// local `timeOfDayMinutes` and re-run when the local date changes.
pub fn automation_due(task: &Value, now_ms: u64) -> bool {
    let Some(object) = task.as_object() else { return false };
    if object.get("enabled").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let frequency = object.get("frequency").and_then(Value::as_str).unwrap_or("");
    if frequency == "manual" {
        return false;
    }
    let prompt = object.get("prompt").and_then(Value::as_str).unwrap_or("").trim();
    if prompt.is_empty() {
        return false;
    }
    let last_run_at = finite_u64(object.get("lastRunAt"));
    if frequency == "every" {
        let Some(last) = last_run_at else { return true };
        let minutes = finite_f64(object.get("everyMinutes"))
            .map(|value| value.floor().max(1.0).min(7.0 * 24.0 * 60.0) as u64)
            .unwrap_or(60);
        return now_ms.saturating_sub(last) >= minutes * 60_000;
    }
    let (year, month, day, hour, _minute, weekday) = local_parts(now_ms);
    if frequency == "hourly" {
        let Some(last) = last_run_at else { return true };
        let (last_year, last_month, last_day, last_hour, _, _) = local_parts(last);
        return year != last_year
            || month != last_month
            || day != last_day
            || hour != last_hour;
    }
    if frequency == "weekdays" && (weekday == 0 || weekday == 6) {
        return false;
    }
    if let Some(time_of_day) = finite_f64(object.get("timeOfDayMinutes")) {
        let target = time_of_day.floor().clamp(0.0, 1439.0) as u32;
        let current_minutes = hour * 60 + _minute;
        if current_minutes < target {
            return false;
        }
    }
    let Some(last) = last_run_at else { return true };
    let (last_year, last_month, last_day, _, _, _) = local_parts(last);
    year != last_year || month != last_month || day != last_day
}

fn sanitize_run(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    let id = clean_string(object.get("id"), 120)?;
    let started_at = finite_u64(object.get("startedAt"))?;
    let status = object.get("status").and_then(Value::as_str)?;
    if !matches!(status, "running" | "completed" | "failed" | "skipped") {
        return None;
    }
    let mut run = Map::new();
    run.insert("id".into(), json!(id));
    run.insert("startedAt".into(), json!(started_at));
    run.insert("status".into(), json!(status));
    if let Some(finished_at) = finite_u64(object.get("finishedAt")) {
        run.insert("finishedAt".into(), json!(finished_at));
    }
    if let Some(error) = clean_string(object.get("error"), 300) {
        run.insert("error".into(), json!(error));
    }
    if let Some(session_id) = clean_string(object.get("sessionId"), 120) {
        run.insert("sessionId".into(), json!(session_id));
    }
    Some(Value::Object(run))
}

/// Validate the whole stored automation list. A single invalid row rejects the
/// save (the TS returns null so the caller reports a failed save); duplicate
/// ids are rejected; runs are clamped to the newest 30.
pub fn sanitize_automations(raw: &Value) -> Option<Vec<Value>> {
    let items = raw.as_array()?;
    if items.len() > MAX_AUTOMATIONS {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    let mut seen = std::collections::HashSet::new();
    for entry in items {
        let object = entry.as_object()?;
        let id = clean_string(object.get("id"), 120)?;
        let name = clean_string(object.get("name"), 160)?;
        let prompt = clean_string(object.get("prompt"), 20_000)?;
        let frequency = object.get("frequency").and_then(Value::as_str)?;
        if !matches!(frequency, "manual" | "hourly" | "daily" | "weekdays" | "every") {
            return None;
        }
        let created_at = finite_u64(object.get("createdAt"))?;
        let enabled = object.get("enabled").and_then(Value::as_bool)?;
        if !seen.insert(id.clone()) {
            return None;
        }
        let mut task = Map::new();
        task.insert("id".into(), json!(id));
        task.insert("name".into(), json!(name));
        task.insert("prompt".into(), json!(prompt));
        task.insert("frequency".into(), json!(frequency));
        task.insert("enabled".into(), json!(enabled));
        task.insert("createdAt".into(), json!(created_at));
        if let Some(minutes) = finite_f64(object.get("timeOfDayMinutes")) {
            task.insert(
                "timeOfDayMinutes".into(),
                json!(minutes.floor().clamp(0.0, 1439.0) as u64),
            );
        }
        if let Some(minutes) = finite_f64(object.get("everyMinutes")) {
            task.insert(
                "everyMinutes".into(),
                json!(minutes.floor().clamp(1.0, 7.0 * 24.0 * 60.0) as u64),
            );
        }
        if let Some(last_run_at) = finite_u64(object.get("lastRunAt")) {
            task.insert("lastRunAt".into(), json!(last_run_at));
        }
        for key in ["sessionId", "projectId"] {
            if let Some(value) = clean_string(object.get(key), 120) {
                task.insert(key.into(), json!(value));
            }
        }
        if let Some(value) = clean_string(object.get("projectRoot"), 1000) {
            task.insert("projectRoot".into(), json!(value));
        }
        if let Some(runs) = object.get("runs").and_then(Value::as_array) {
            let cleaned: Vec<Value> = runs.iter().filter_map(sanitize_run).collect();
            if !cleaned.is_empty() {
                let start = cleaned.len().saturating_sub(MAX_RUNS);
                task.insert("runs".into(), Value::Array(cleaned[start..].to_vec()));
            }
        }
        out.push(Value::Object(task));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now_utc(ms: u64) -> u64 {
        ms
    }

    #[test]
    fn every_frequency_uses_elapsed_minutes() {
        let task = json!({
            "id": "a1", "name": "t", "prompt": "run", "frequency": "every",
            "everyMinutes": 10, "enabled": true, "createdAt": 1
        });
        // TS treats missing lastRunAt as due immediately.
        assert!(automation_due(&task, now_utc(5_000_000)));
        let recent = json!({
            "id": "a1", "name": "t", "prompt": "run", "frequency": "every",
            "everyMinutes": 10, "enabled": true, "createdAt": 1,
            "lastRunAt": 5_000_000
        });
        assert!(!automation_due(&recent, 5_000_000 + 9 * 60_000));
        assert!(automation_due(&recent, 5_000_000 + 10 * 60_000));
    }

    #[test]
    fn manual_and_disabled_never_run() {
        let manual = json!({"id": "a", "name": "t", "prompt": "p", "frequency": "manual", "enabled": true});
        assert!(!automation_due(&manual, 100));
        let disabled = json!({"id": "a", "name": "t", "prompt": "p", "frequency": "daily", "enabled": false});
        assert!(!automation_due(&disabled, 100));
    }

    #[test]
    fn daily_waits_for_local_time_of_day() {
        let task = json!({
            "id": "a2", "name": "t", "prompt": "p", "frequency": "daily",
            "timeOfDayMinutes": 9 * 60, "enabled": true
        });
        // Find a real local timestamp at 08:59 and 09:00 today.
        let (year, month, day, _, _, _) = local_parts(1_700_000_000_000);
        let morning = Local
            .with_ymd_and_hms(year, month, day, 8, 59, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        let nine = Local
            .with_ymd_and_hms(year, month, day, 9, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        assert!(!automation_due(&task, morning));
        assert!(automation_due(&task, nine));
    }

    #[test]
    fn sanitize_rejects_bad_rows_and_caps_runs() {
        let good = json!({
            "id": "a", "name": "n", "prompt": "p", "frequency": "daily",
            "enabled": true, "createdAt": 5,
            "runs": (0..40).map(|i| json!({"id": format!("r{i}"), "startedAt": i, "status": "completed"})).collect::<Vec<_>>()
        });
        let cleaned = sanitize_automations(&json!([good])).unwrap();
        assert_eq!(cleaned.len(), 1);
        assert_eq!(cleaned[0]["runs"].as_array().unwrap().len(), 30);
        // Duplicate ids and invalid frequency rows reject the whole save.
        assert!(sanitize_automations(&json!([
            {"id": "a", "name": "n", "prompt": "p", "frequency": "daily", "enabled": true, "createdAt": 5},
            {"id": "a", "name": "n", "prompt": "p", "frequency": "nope", "enabled": true, "createdAt": 5}
        ])).is_none());
        let too_many: Vec<Value> = (0..201)
            .map(|i| json!({"id": format!("a{i}"), "name": "n", "prompt": "p", "frequency": "daily", "enabled": true, "createdAt": 5}))
            .collect();
        assert!(sanitize_automations(&Value::Array(too_many)).is_none());
    }
}
