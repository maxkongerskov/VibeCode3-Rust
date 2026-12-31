//! Provider transport for the Rust harness.
//!
//! The Swift sidecar delegated wire encoding to AgentCore's OpenAI-compatible
//! client. This module owns the same local-first endpoint policy and a
//! streaming `/chat/completions` client with tool-call delta assembly.

use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use vibe_protocol::{BackendConfig, BackendKind, ModelSpec};

use crate::conversation::{ChatImagePayload, ChatMessage, Role, ToolCallInvocation};
use crate::tools::ToolSchema;

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("cancelled")]
    Cancelled,
    #[error("invalid backend URL: {0}")]
    InvalidUrl(String),
    #[error("unsupported provider: {0}")]
    UnsupportedProvider(String),
    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("could not decode the model response: {0}")]
    Decode(String),
}

#[derive(Debug, Clone)]
pub enum StreamDelta {
    Text(String),
    Reasoning(String),
    Usage {
        prompt_tokens: i64,
        completion_tokens: i64,
    },
}

#[derive(Debug, Clone)]
pub struct TurnCompletion {
    pub content: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCallInvocation>,
    pub finish_reason: Option<String>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub system_prompt: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSchema>,
    pub temperature: f64,
    pub top_p: f64,
    pub max_tokens: Option<u32>,
    pub include_reasoning: bool,
}

impl ChatRequest {
    pub fn new(
        model: impl Into<String>,
        system_prompt: impl Into<String>,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolSchema>,
    ) -> Self {
        Self {
            model: model.into(),
            system_prompt: system_prompt.into(),
            messages,
            tools,
            temperature: 0.7,
            top_p: 0.95,
            max_tokens: None,
            include_reasoning: true,
        }
    }
}

pub fn is_cloud_backend_kind(kind: BackendKind) -> bool {
    matches!(
        kind,
        BackendKind::Openrouter
            | BackendKind::Openai
            | BackendKind::Anthropic
            | BackendKind::Groq
            | BackendKind::Deepseek
            | BackendKind::Xai
            | BackendKind::Mistral
            | BackendKind::Together
            | BackendKind::Fireworks
            | BackendKind::Google
    )
}

/// Provider identity: default base URL and allowed host. Mirrors
/// `CLOUD_PROVIDERS` in `src/modules/protocol/engine.ts`.
pub fn provider_default_url(kind: BackendKind) -> Option<&'static str> {
    match kind {
        BackendKind::Ollama => Some("http://127.0.0.1:11434/v1"),
        BackendKind::UnslothStudio => Some("http://127.0.0.1:8888/v1"),
        BackendKind::LmStudio => Some("http://127.0.0.1:1234/v1"),
        BackendKind::Exo => Some("http://127.0.0.1:52415/v1"),
        BackendKind::Omlx => Some("http://127.0.0.1:8080/v1"),
        BackendKind::Custom => Some("http://127.0.0.1:1234/v1"),
        BackendKind::Openrouter => Some("https://openrouter.ai/api/v1"),
        BackendKind::Openai => Some("https://api.openai.com/v1"),
        BackendKind::Anthropic => Some("https://api.anthropic.com/v1"),
        BackendKind::Groq => Some("https://api.groq.com/openai/v1"),
        BackendKind::Deepseek => Some("https://api.deepseek.com/v1"),
        BackendKind::Xai => Some("https://api.x.ai/v1"),
        BackendKind::Mistral => Some("https://api.mistral.ai/v1"),
        BackendKind::Together => Some("https://api.together.xyz/v1"),
        BackendKind::Fireworks => Some("https://api.fireworks.ai/inference/v1"),
        BackendKind::Google => Some("https://generativelanguage.googleapis.com/v1beta/openai"),
    }
}

fn cloud_provider(kind: BackendKind) -> Option<(&'static str, &'static str)> {
    match kind {
        BackendKind::Openrouter => Some(("OpenRouter", "openrouter.ai")),
        BackendKind::Openai => Some(("OpenAI", "api.openai.com")),
        BackendKind::Anthropic => Some(("Anthropic", "api.anthropic.com")),
        BackendKind::Groq => Some(("Groq", "api.groq.com")),
        BackendKind::Deepseek => Some(("DeepSeek", "api.deepseek.com")),
        BackendKind::Xai => Some(("xAI", "api.x.ai")),
        BackendKind::Mistral => Some(("Mistral", "api.mistral.ai")),
        BackendKind::Together => Some(("Together", "api.together.xyz")),
        BackendKind::Fireworks => Some(("Fireworks", "api.fireworks.ai")),
        BackendKind::Google => Some(("Google Gemini", "generativelanguage.googleapis.com")),
        _ => None,
    }
}

const CLOUD_MODEL_HOST_SUFFIXES: &[&str] = &[
    "api.openai.com",
    "api.anthropic.com",
    "api.x.ai",
    "openrouter.ai",
    "generativelanguage.googleapis.com",
    "api.groq.com",
    "api.deepseek.com",
    "api.moonshot.ai",
    "api.moonshot.cn",
    "api.mistral.ai",
    "api.cohere.ai",
    "api.together.xyz",
    "api.fireworks.ai",
    "api.perplexity.ai",
    "api.nvidia.com",
    "openai.azure.com",
    "cognitiveservices.azure.com",
];

pub fn is_cloud_model_host(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    CLOUD_MODEL_HOST_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

fn is_private_or_local_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    let mut octets = [0u16; 4];
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        let Ok(value) = part.parse::<u16>() else {
            return false;
        };
        if value > 255 {
            return false;
        }
        octets[index] = value;
    }
    let [a, b, c, d] = octets;
    let _ = c;
    let _ = d;
    a == 127
        || a == 10
        || a == 0
        || (a == 169 && b == 254)
        || (a == 192 && b == 168)
        || (a == 172 && (16..=31).contains(&b))
}

pub fn is_local_backend_host(host: &str) -> bool {
    let host = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() || is_cloud_model_host(&host) {
        return false;
    }
    if host == "localhost" || host == "::1" || host == "0.0.0.0" || host == "::" {
        return true;
    }
    if host.ends_with(".local")
        || host == "local"
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".localhost")
    {
        return true;
    }
    if is_private_or_local_ipv4(&host) {
        return true;
    }
    if host.contains(':') {
        if host == "::1" || host == "::" {
            return true;
        }
        let first = host.split(':').next().unwrap_or("");
        if first.starts_with("fe8")
            || first.starts_with("fe9")
            || first.starts_with("fea")
            || first.starts_with("feb")
            || first.starts_with("fc")
            || first.starts_with("fd")
        {
            return true;
        }
        if let Some(mapped) = host.strip_prefix("::ffff:") {
            return is_local_backend_host(mapped);
        }
    }
    false
}

fn host_matches(host: &str, allowed: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    let allowed = allowed.trim().to_ascii_lowercase();
    let allowed = allowed.trim_start_matches("*.");
    host == allowed || host.ends_with(&format!(".{allowed}"))
}

/// Parse and normalize a backend URL with the same default-deny cloud policy
/// as the TypeScript control plane. Returns the normalized URL (including /v1
/// for local servers).
pub fn validate_backend_url(raw: &str, kind: Option<BackendKind>) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Base URL must be an http(s) URL".into());
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let url = reqwest::Url::parse(&candidate).map_err(|_| "Base URL must be an http(s) URL".to_string())?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("Base URL must be an http(s) URL".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "Base URL must be an http(s) URL".to_string())?
        .to_ascii_lowercase();

    if let Some(kind) = kind {
        if let Some((label, allowed_host)) = cloud_provider(kind) {
            if !host_matches(&host, allowed_host) {
                let default_url = provider_default_url(kind).unwrap_or("");
                return Err(format!(
                    "{host} is not {label}. Use {default_url} (or a {allowed_host} host)."
                ));
            }
            let mut path = url.path().trim_end_matches('/').to_string();
            if path.is_empty() {
                path = reqwest::Url::parse(provider_default_url(kind).unwrap_or("http://127.0.0.1"))
                    .map(|value| value.path().trim_end_matches('/').to_string())
                    .unwrap_or_default();
            }
            let mut normalized = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));
            if let Some(port) = url.port() {
                normalized = format!("{}://{}:{}", url.scheme(), url.host_str().unwrap_or(""), port);
            }
            return Ok(format!("{normalized}{path}"));
        }
    }

    if is_cloud_model_host(&host) {
        return Err(format!(
            "{host} is a cloud model API. Choose its provider, or use a local model server."
        ));
    }
    if !is_local_backend_host(&host) {
        return Err(format!(
            "{host} is not a local or LAN backend. Use a loopback address (127.0.0.1, localhost), a .local/.lan/.internal name, or a private LAN address for your own server."
        ));
    }
    let mut path = url.path().trim_end_matches('/').to_string();
    if !path.to_ascii_lowercase().ends_with("/v1") {
        path.push_str("/v1");
    }
    let host_part = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().unwrap_or("")),
        None => url.host_str().unwrap_or("").to_string(),
    };
    Ok(format!("{}://{}{}", url.scheme(), host_part, path))
}

/// Resolve the endpoint a session actually talks to. Cloud kinds keep their
/// provider's allowed host; local kinds are normalized to a local `/v1` URL.
pub fn resolved_base_url(backend: &BackendConfig) -> Result<String, BackendError> {
    let raw = backend
        .base_url
        .clone()
        .or_else(|| provider_default_url(backend.kind).map(str::to_string))
        .unwrap_or_else(|| "http://127.0.0.1:1234/v1".into());
    validate_backend_url(&raw, Some(backend.kind)).map_err(BackendError::InvalidUrl)
}

fn content_parts(message: &ChatMessage) -> Value {
    if message.images.is_empty() {
        return json!(message.content);
    }
    let mut parts: Vec<Value> = Vec::new();
    if !message.content.trim().is_empty() {
        parts.push(json!({"type": "text", "text": message.content}));
    }
    for image in &message.images {
        parts.push(json!({
            "type": "image_url",
            "image_url": {"url": image.data_url()}
        }));
    }
    if parts.is_empty() {
        parts.push(json!({"type": "text", "text": ""}));
    }
    Value::Array(parts)
}

fn wire_messages(system_prompt: &str, messages: &[ChatMessage]) -> Vec<Value> {
    let mut out = Vec::with_capacity(messages.len() + 1);
    if !system_prompt.trim().is_empty() {
        out.push(json!({"role": "system", "content": system_prompt}));
    }
    for message in messages {
        match message.role {
            Role::System => {
                if !message.content.is_empty() {
                    out.push(json!({"role": "system", "content": message.content}));
                }
            }
            Role::User => {
                out.push(json!({"role": "user", "content": content_parts(message)}));
            }
            Role::Assistant => {
                let mut row = serde_json::Map::new();
                row.insert("role".into(), json!("assistant"));
                if message.content.is_empty() && message.tool_calls.is_empty() {
                    row.insert("content".into(), json!(""));
                } else if message.content.is_empty() {
                    row.insert("content".into(), Value::Null);
                } else {
                    row.insert("content".into(), json!(message.content));
                }
                if !message.tool_calls.is_empty() {
                    let calls: Vec<Value> = message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": {"name": call.name, "arguments": call.arguments}
                            })
                        })
                        .collect();
                    row.insert("tool_calls".into(), Value::Array(calls));
                }
                if let Some(reasoning) = message
                    .reasoning_content
                    .as_ref()
                    .filter(|text| !text.is_empty())
                {
                    row.insert("reasoning_content".into(), json!(reasoning));
                }
                out.push(Value::Object(row));
            }
            Role::Tool => {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": message.content
                }));
            }
        }
    }
    out
}

fn request_body(request: &ChatRequest) -> Value {
    let messages = wire_messages(&request.system_prompt, &request.messages);
    let mut body = serde_json::Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("messages".into(), Value::Array(messages));
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters
                    }
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    body.insert("temperature".into(), json!(request.temperature));
    body.insert("top_p".into(), json!(request.top_p));
    if let Some(max_tokens) = request.max_tokens {
        body.insert("max_tokens".into(), json!(max_tokens));
    }
    body.insert("stream".into(), json!(true));
    body.insert("stream_options".into(), json!({"include_usage": true}));
    Value::Object(body)
}

fn auth_headers(builder: reqwest::RequestBuilder, backend: &BackendConfig) -> reqwest::RequestBuilder {
    let key = backend.api_key.as_deref().map(str::trim).filter(|key| !key.is_empty());
    match key {
        Some(key) => builder.header("Authorization", format!("Bearer {key}")),
        None => builder,
    }
}

fn text_from_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let mut text = String::new();
            for part in parts {
                if let Some(chunk) = part.get("text").and_then(Value::as_str) {
                    text.push_str(chunk);
                } else if let Some(chunk) = part.get("content").and_then(Value::as_str) {
                    text.push_str(chunk);
                }
            }
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        }
        _ => None,
    }
}

fn arguments_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

fn parse_tool_call_delta(
    index: usize,
    delta: &Value,
    tool_calls: &mut BTreeMap<usize, (String, String, String)>,
) {
    let entry = tool_calls
        .entry(index)
        .or_insert_with(|| (String::new(), String::new(), String::new()));
    if let Some(id) = delta.get("id").and_then(Value::as_str) {
        if !id.is_empty() {
            entry.0 = id.to_string();
        }
    }
    let function = delta.get("function").and_then(Value::as_object);
    if let Some(function) = function {
        if let Some(name) = function.get("name").and_then(Value::as_str) {
            if !name.is_empty() {
                entry.1 = name.to_string();
            }
        }
        if let Some(arguments) = function.get("arguments") {
            entry.2.push_str(&arguments_text(Some(arguments)));
        }
    }
}

fn apply_usage(value: &Value, prompt: &mut Option<i64>, completion: &mut Option<i64>) {
    let usage = value.get("usage").unwrap_or(value);
    if let Some(tokens) = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_i64)
    {
        *prompt = Some(tokens);
    }
    if let Some(tokens) = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_i64)
    {
        *completion = Some(tokens);
    }
}

fn apply_choice_delta(
    delta: &Value,
    content: &mut String,
    reasoning: &mut String,
    tool_calls: &mut BTreeMap<usize, (String, String, String)>,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
) {
    if let Some(text) = delta
        .get("content")
        .and_then(text_from_value)
        .filter(|text| !text.is_empty())
    {
        content.push_str(&text);
        on_delta(StreamDelta::Text(text));
    }
    let reasoning_text = delta
        .get("reasoning_content")
        .or_else(|| delta.get("reasoning"))
        .or_else(|| delta.get("thinking"))
        .and_then(text_from_value)
        .filter(|text| !text.is_empty());
    if let Some(text) = reasoning_text {
        reasoning.push_str(&text);
        on_delta(StreamDelta::Reasoning(text));
    }
    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
        for (position, call) in calls.iter().enumerate() {
            let index = call
                .get("index")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                .unwrap_or(position);
            parse_tool_call_delta(index, call, tool_calls);
        }
    }
}

fn final_tool_calls(tool_calls: BTreeMap<usize, (String, String, String)>) -> Vec<ToolCallInvocation> {
    tool_calls
        .into_iter()
        .filter(|(_, (_, name, _))| !name.is_empty())
        .map(|(index, (id, name, arguments))| ToolCallInvocation {
            id: if id.is_empty() {
                format!("call_{}_{}", index, &uuid::Uuid::new_v4().simple().to_string()[..8])
            } else {
                id
            },
            name,
            arguments: if arguments.trim().is_empty() {
                "{}".into()
            } else {
                arguments
            },
        })
        .collect()
}

fn parse_non_streaming_response(body: &Value) -> Result<(TurnCompletion, Vec<StreamDelta>), BackendError> {
    let choice = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| BackendError::Decode("response has no choices".into()))?;
    let message = choice
        .get("message")
        .ok_or_else(|| BackendError::Decode("response choice has no message".into()))?;
    let content = message
        .get("content")
        .and_then(text_from_value)
        .unwrap_or_default();
    let reasoning = message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .and_then(text_from_value)
        .unwrap_or_default();
    let mut tool_calls = BTreeMap::new();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (index, call) in calls.iter().enumerate() {
            let index = call
                .get("index")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                .unwrap_or(index);
            parse_tool_call_delta(index, call, &mut tool_calls);
        }
    }
    let mut prompt_tokens = None;
    let mut completion_tokens = None;
    apply_usage(body, &mut prompt_tokens, &mut completion_tokens);
    let mut deltas = Vec::new();
    if !reasoning.is_empty() {
        deltas.push(StreamDelta::Reasoning(reasoning.clone()));
    }
    if !content.is_empty() {
        deltas.push(StreamDelta::Text(content.clone()));
    }
    if let (Some(prompt), Some(completion)) = (prompt_tokens, completion_tokens) {
        deltas.push(StreamDelta::Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
        });
    }
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok((
        TurnCompletion {
            content,
            reasoning: if reasoning.is_empty() {
                None
            } else {
                Some(reasoning)
            },
            tool_calls: final_tool_calls(tool_calls),
            finish_reason,
            prompt_tokens,
            completion_tokens,
        },
        deltas,
    ))
}

fn process_sse_line(
    line: &str,
    content: &mut String,
    reasoning: &mut String,
    tool_calls: &mut BTreeMap<usize, (String, String, String)>,
    finish_reason: &mut Option<String>,
    prompt_tokens: &mut Option<i64>,
    completion_tokens: &mut Option<i64>,
    done: &mut bool,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
) -> Result<(), BackendError> {
    let trimmed = line.trim();
    if !trimmed.starts_with("data:") {
        return Ok(());
    }
    let payload = trimmed[5..].trim();
    if payload.is_empty() {
        return Ok(());
    }
    if payload == "[DONE]" {
        *done = true;
        return Ok(());
    }
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        // Some local servers emit keepalive/non-JSON data lines. Ignore those
        // rather than failing a whole turn on a malformed keepalive.
        return Ok(());
    };
    apply_usage(&value, prompt_tokens, completion_tokens);
    let Some(choice) = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
    else {
        return Ok(());
    };
    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        *finish_reason = Some(reason.to_string());
    }
    if let Some(delta) = choice.get("delta") {
        apply_choice_delta(delta, content, reasoning, tool_calls, on_delta);
    } else if let Some(message) = choice.get("message") {
        apply_choice_delta(message, content, reasoning, tool_calls, on_delta);
    }
    Ok(())
}

/// Stream one completion. Deltas are delivered as they arrive; the returned
/// completion contains the fully assembled assistant message and tool calls.
pub async fn stream_completion(
    client: &reqwest::Client,
    backend: &BackendConfig,
    request: &ChatRequest,
    cancel: &CancellationToken,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
) -> Result<TurnCompletion, BackendError> {
    if backend.kind == BackendKind::Anthropic {
        return Err(BackendError::UnsupportedProvider(
            "Anthropic's native Messages transport is not ported yet; choose an OpenAI-compatible provider for this build."
                .into(),
        ));
    }
    let base_url = resolved_base_url(backend)?;
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let body = request_body(request);
    let builder = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .json(&body);
    let builder = auth_headers(builder, backend);

    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(BackendError::Cancelled),
        result = builder.send() => result.map_err(|error| BackendError::Transport(error.to_string()))?,
    };
    let status = response.status();
    if !status.is_success() {
        let body = tokio::select! {
            _ = cancel.cancelled() => return Err(BackendError::Cancelled),
            result = response.text() => result.unwrap_or_default(),
        };
        let clipped: String = body.chars().take(8192).collect();
        return Err(BackendError::Http {
            status: status.as_u16(),
            body: clipped,
        });
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_event_stream = content_type.contains("event-stream");

    if !is_event_stream {
        let text = tokio::select! {
            _ = cancel.cancelled() => return Err(BackendError::Cancelled),
            result = response.text() => result.map_err(|error| BackendError::Transport(error.to_string()))?,
        };
        let trimmed = text.trim_start();
        if trimmed.starts_with('{') {
            let value: Value = serde_json::from_str(trimmed)
                .map_err(|error| BackendError::Decode(error.to_string()))?;
            let (completion, deltas) = parse_non_streaming_response(&value)?;
            for delta in deltas {
                on_delta(delta);
            }
            return Ok(completion);
        }
        // Some servers omit the event-stream content type but still send SSE.
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tool_calls = BTreeMap::new();
        let mut finish_reason = None;
        let mut prompt_tokens = None;
        let mut completion_tokens = None;
        let mut done = false;
        for line in text.lines() {
            process_sse_line(
                line,
                &mut content,
                &mut reasoning,
                &mut tool_calls,
                &mut finish_reason,
                &mut prompt_tokens,
                &mut completion_tokens,
                &mut done,
                on_delta,
            )?;
            if done {
                break;
            }
        }
        return Ok(TurnCompletion {
            content,
            reasoning: if reasoning.is_empty() {
                None
            } else {
                Some(reasoning)
            },
            tool_calls: final_tool_calls(tool_calls),
            finish_reason: finish_reason.or_else(|| Some("stop".into())),
            prompt_tokens,
            completion_tokens,
        });
    }

    let mut stream = response.bytes_stream();
    let mut pending: Vec<u8> = Vec::new();
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = BTreeMap::new();
    let mut finish_reason = None;
    let mut prompt_tokens = None;
    let mut completion_tokens = None;
    let mut done = false;

    while !done {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(BackendError::Cancelled),
            result = stream.next() => result,
        };
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(|error| BackendError::Transport(error.to_string()))?;
        pending.extend_from_slice(&chunk);
        loop {
            let Some(pos) = pending.iter().position(|byte| *byte == b'\n') else {
                break;
            };
            let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            process_sse_line(
                line.trim_end_matches(['\r', '\n']),
                &mut content,
                &mut reasoning,
                &mut tool_calls,
                &mut finish_reason,
                &mut prompt_tokens,
                &mut completion_tokens,
                &mut done,
                on_delta,
            )?;
            if done {
                break;
            }
        }
    }
    if !done && !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending);
        process_sse_line(
            line.trim(),
            &mut content,
            &mut reasoning,
            &mut tool_calls,
            &mut finish_reason,
            &mut prompt_tokens,
            &mut completion_tokens,
            &mut done,
            on_delta,
        )?;
    }
    if let (Some(prompt), Some(completion)) = (prompt_tokens, completion_tokens) {
        on_delta(StreamDelta::Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
        });
    }
    let completion = TurnCompletion {
        content,
        reasoning: if reasoning.is_empty() {
            None
        } else {
            Some(reasoning)
        },
        tool_calls: final_tool_calls(tool_calls),
        finish_reason: finish_reason.or_else(|| Some("stop".into())),
        prompt_tokens,
        completion_tokens,
    };
    Ok(completion)
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent("VibeCode3/0.0.1 (Rust harness)")
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Build a minimal model descriptor from a protocol ModelSpec for request
/// bodies and prompt-profile selection.
pub fn model_descriptor(spec: &ModelSpec) -> ModelDescriptor {
    ModelDescriptor {
        id: spec.id.clone(),
        display_name: spec.display_name.clone().unwrap_or_else(|| spec.id.clone()),
        context_length: spec.context_length,
        parameter_count_b: spec.parameter_count_b,
        supports_tools: spec.supports_tools.unwrap_or(true),
        supports_vision: spec.supports_vision.unwrap_or(false),
        supports_thinking: spec.supports_thinking.unwrap_or(false),
    }
}

#[derive(Debug, Clone)]
pub struct ModelDescriptor {
    pub id: String,
    pub display_name: String,
    pub context_length: Option<i64>,
    pub parameter_count_b: Option<f64>,
    pub supports_tools: bool,
    pub supports_vision: bool,
    pub supports_thinking: bool,
}

/// Parse a user data URL or a file path into a ChatImagePayload. Returns a
/// human-readable error for missing/unreadable/non-image files.
pub fn load_image_payload(path: &str) -> Result<ChatImagePayload, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("An image could not be read. Reattach it or remove it and try again.".into());
    }
    let (mime, bytes) = if let Some(rest) = trimmed.strip_prefix("data:") {
        let Some((meta, data)) = rest.split_once(',') else {
            return Err("An image could not be read. Reattach it or remove it and try again.".into());
        };
        let mime = meta.trim_end_matches(";base64").to_string();
        if !mime.starts_with("image/") {
            return Err("Only image attachments can be sent to the model.".into());
        }
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
            .map_err(|_| "An image could not be read. Reattach it or remove it and try again.".to_string())?;
        (mime, bytes)
    } else {
        let bytes = std::fs::read(trimmed)
            .map_err(|_| "An image could not be read. Reattach it or remove it and try again.".to_string())?;
        let mime = match std::path::Path::new(trimmed)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref()
        {
            Some("png") => "image/png",
            Some("jpg") | Some("jpeg") => "image/jpeg",
            Some("gif") => "image/gif",
            Some("webp") => "image/webp",
            Some("heic") => "image/heic",
            _ => "application/octet-stream",
        };
        if !mime.starts_with("image/") {
            return Err("Only image attachments can be sent to the model.".into());
        }
        (mime.to_string(), bytes)
    };
    Ok(ChatImagePayload {
        id: uuid::Uuid::new_v4().to_string(),
        mime_type: mime,
        base64_data: base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes),
        source_path: if trimmed.starts_with("data:") {
            None
        } else {
            Some(trimmed.to_string())
        },
        display_name: if trimmed.starts_with("data:") {
            None
        } else {
            std::path::Path::new(trimmed)
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_local_and_cloud_endpoints() {
        assert_eq!(
            validate_backend_url("127.0.0.1:11434", Some(BackendKind::Ollama)).unwrap(),
            "http://127.0.0.1:11434/v1"
        );
        assert_eq!(
            validate_backend_url("http://192.168.1.9:1234", Some(BackendKind::LmStudio)).unwrap(),
            "http://192.168.1.9:1234/v1"
        );
        assert!(validate_backend_url("https://api.openai.com/v1", Some(BackendKind::Openai)).is_ok());
        assert!(validate_backend_url("https://api.openai.com/v1", Some(BackendKind::Ollama)).is_err());
        assert!(validate_backend_url("https://example.com/v1", Some(BackendKind::Custom)).is_err());
    }

    #[test]
    fn wire_body_has_tools_and_tool_result_pairing() {
        let request = ChatRequest::new(
            "m",
            "system",
            vec![
                ChatMessage::user("hi"),
                ChatMessage {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_calls: vec![ToolCallInvocation {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: "{\"path\":\"a\"}".into(),
                    }],
                    ..ChatMessage::assistant("")
                },
                ChatMessage::tool("c1", "contents"),
            ],
            vec![ToolSchema::simple("read_file", "Read a file")],
        );
        let body = request_body(&request);
        assert_eq!(body["stream"], true);
        assert_eq!(body["tools"][0]["function"]["name"], "read_file");
        assert_eq!(body["messages"][2]["tool_calls"][0]["function"]["name"], "read_file");
        assert_eq!(body["messages"][3]["tool_call_id"], "c1");
    }
}
