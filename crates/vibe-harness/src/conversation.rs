//! Portable conversation history.
//!
//! Matches AgentCore's `ChatMessage` JSON closely enough to read histories
//! saved by the Swift app and to write histories the Swift app can read later:
//! UUID strings, camelCase fields, and Swift `JSONEncoder`'s default date
//! encoding (seconds since 2001-01-01 UTC).

use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

pub const APPLE_REFERENCE_UNIX: f64 = 978_307_200.0;

fn reference_now() -> f64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_secs_f64() - APPLE_REFERENCE_UNIX,
        Err(_) => 0.0,
    }
}

pub fn now_reference_seconds() -> f64 {
    reference_now()
}

pub fn iso8601_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn iso8601_from_reference(seconds: f64) -> String {
    let unix = seconds + APPLE_REFERENCE_UNIX;
    let secs = unix.floor() as i64;
    let nanos = ((unix - unix.floor()) * 1_000_000_000.0).max(0.0) as u32;
    Utc.timestamp_opt(secs, nanos)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn serialize_timestamp<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(*value)
}

fn deserialize_timestamp<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Number(number) => number
            .as_f64()
            .ok_or_else(|| serde::de::Error::custom("invalid message timestamp")),
        serde_json::Value::String(text) => {
            if let Ok(number) = text.parse::<f64>() {
                return Ok(number);
            }
            let parsed: DateTime<Utc> = DateTime::parse_from_rfc3339(&text)
                .map_err(|_| serde::de::Error::custom("invalid ISO timestamp"))?
                .with_timezone(&Utc);
            Ok(parsed.timestamp() as f64 + f64::from(parsed.timestamp_subsec_millis()) / 1000.0
                - APPLE_REFERENCE_UNIX)
        }
        _ => Err(serde::de::Error::custom("timestamp must be a number or ISO string")),
    }
}

fn new_uuid() -> String {
    Uuid::new_v4().to_string()
}

fn default_role() -> Role {
    Role::Assistant
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatImagePayload {
    #[serde(default = "new_uuid")]
    pub id: String,
    pub mime_type: String,
    pub base64_data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

impl ChatImagePayload {
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime_type, self.base64_data)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallInvocation {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    #[serde(default = "new_uuid")]
    pub id: String,
    #[serde(default = "default_role")]
    pub role: Role,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallInvocation>,
    #[serde(rename = "toolCallID", default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(
        default = "now_reference_seconds",
        serialize_with = "serialize_timestamp",
        deserialize_with = "deserialize_timestamp"
    )]
    pub timestamp: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_duration_seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_duration_seconds: Option<i64>,
    #[serde(default)]
    pub images: Vec<ChatImagePayload>,
}

impl ChatMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(Role::Assistant, content)
    }

    pub fn tool(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        let mut message = Self::new(Role::Tool, content);
        message.tool_call_id = Some(call_id.into());
        message
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            id: new_uuid(),
            role,
            content: content.into(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            timestamp: now_reference_seconds(),
            work_duration_seconds: None,
            thinking_duration_seconds: None,
            images: Vec::new(),
        }
    }

    pub fn is_wire_only_system_reminder(&self) -> bool {
        self.role == Role::User && self.content.starts_with("<system-reminder>")
    }
}

#[derive(Debug, Clone)]
pub struct PortableHistory {
    pub messages: Vec<ChatMessage>,
}

impl PortableHistory {
    /// Parse either the canonical camelCase history or older wire-shaped rows
    /// (`tool_calls`, `tool_call_id`, `reasoning_content`, content parts).
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        let text = raw.unwrap_or("");
        let source = if text.trim().is_empty() { "[]" } else { text };
        let value: serde_json::Value =
            serde_json::from_str(source).map_err(|_| "history is not a JSON array".to_string())?;
        let rows = value
            .as_array()
            .ok_or_else(|| "history is not a JSON array".to_string())?;
        let mut messages = Vec::with_capacity(rows.len());
        for row in rows {
            messages.push(normalize_row(row)?);
        }
        validate_pairing(&messages)?;
        Ok(Self { messages })
    }

    pub fn encode(messages: &[ChatMessage]) -> Result<String, String> {
        serde_json::to_string(messages).map_err(|error| error.to_string())
    }
}

fn normalize_row(row: &serde_json::Value) -> Result<ChatMessage, String> {
    let mut object = row
        .as_object()
        .cloned()
        .ok_or_else(|| "history message must be an object".to_string())?;
    let role = object
        .get("role")
        .and_then(|value| value.as_str())
        .and_then(|raw| match raw {
            "system" => Some(Role::System),
            "user" => Some(Role::User),
            "assistant" => Some(Role::Assistant),
            "tool" => Some(Role::Tool),
            _ => None,
        })
        .ok_or_else(|| "history message has an invalid role".to_string())?;
    object.insert("role".into(), serde_json::to_value(role).map_err(|e| e.to_string())?);

    if let Some(wire) = object.remove("tool_calls") {
        if !wire.is_null() && !object.contains_key("toolCalls") {
            let calls = wire
                .as_array()
                .ok_or_else(|| "tool_calls must be an array".to_string())?;
            let mut normalized = Vec::new();
            for call in calls {
                let id = call
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "tool call is missing id".to_string())?;
                let function = call
                    .get("function")
                    .and_then(|v| v.as_object())
                    .ok_or_else(|| "tool call is missing function".to_string())?;
                let name = function
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "tool call is missing name".to_string())?;
                let arguments = function
                    .get("arguments")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "tool call is missing arguments".to_string())?;
                normalized.push(serde_json::json!({
                    "id": id, "name": name, "arguments": arguments
                }));
            }
            object.insert("toolCalls".into(), serde_json::Value::Array(normalized));
        }
    }
    if !object.contains_key("toolCallID") {
        if let Some(value) = object.remove("tool_call_id") {
            object.insert("toolCallID".into(), value);
        }
    }
    if !object.contains_key("reasoningContent") {
        if let Some(value) = object.remove("reasoning_content") {
            object.insert("reasoningContent".into(), value);
        }
    }
    if let Some(parts) = object.get("content").and_then(|value| value.as_array()) {
        let mut joined = String::new();
        for part in parts {
            if part.get("type").and_then(|v| v.as_str()) == Some("text") {
                joined.push_str(part.get("text").and_then(|v| v.as_str()).unwrap_or(""));
            } else {
                return Err("history content parts may only carry text".into());
            }
        }
        object.insert("content".into(), serde_json::Value::String(joined));
    }
    serde_json::from_value(serde_json::Value::Object(object))
        .map_err(|error| format!("invalid history message: {error}"))
}

fn validate_pairing(messages: &[ChatMessage]) -> Result<(), String> {
    let marker = messages
        .iter()
        .rposition(|m| m.role == Role::System && m.content.starts_with("[Compacted: "));
    let slice = &messages[marker.unwrap_or(0)..];
    let mut pending = std::collections::BTreeSet::new();
    for message in slice {
        if message.role == Role::Tool {
            let Some(id) = message.tool_call_id.as_deref() else {
                return Err("history has a tool result without a tool call id".into());
            };
            if !pending.remove(id) {
                return Err("history has an unpaired tool result".into());
            }
        } else {
            if !pending.is_empty() {
                return Err("history has unpaired tool calls".into());
            }
            for call in &message.tool_calls {
                if message.role != Role::Assistant || call.id.is_empty() || !pending.insert(call.id.clone())
                {
                    return Err("history has an invalid or duplicate tool call".into());
                }
            }
        }
    }
    if !pending.is_empty() {
        return Err("history has unpaired tool calls".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wire_shaped_history_and_encodes_camel_case() {
        let raw = r#"[
          {"id":"00000000-0000-0000-0000-000000000001","role":"assistant","content":"checking","tool_calls":[{"id":"c1","function":{"name":"read_file","arguments":"{}"}}],"timestamp":10},
          {"role":"tool","content":"ok","tool_call_id":"c1","timestamp":11}
        ]"#;
        let history = PortableHistory::parse(Some(raw)).unwrap();
        assert_eq!(history.messages.len(), 2);
        assert_eq!(history.messages[0].tool_calls[0].name, "read_file");
        let encoded = PortableHistory::encode(&history.messages).unwrap();
        assert!(encoded.contains("\"toolCalls\""));
        assert!(encoded.contains("\"toolCallID\""));
        let roundtrip = PortableHistory::parse(Some(&encoded)).unwrap();
        assert_eq!(roundtrip.messages, history.messages);
    }

    #[test]
    fn rejects_unpaired_tool_history() {
        let raw = r#"[{"role":"assistant","content":"","tool_calls":[{"id":"c1","function":{"name":"x","arguments":"{}"}}]}]"#;
        assert!(PortableHistory::parse(Some(raw)).is_err());
        let raw = r#"[{"role":"tool","content":"x","tool_call_id":"missing"}]"#;
        assert!(PortableHistory::parse(Some(raw)).is_err());
    }
}
