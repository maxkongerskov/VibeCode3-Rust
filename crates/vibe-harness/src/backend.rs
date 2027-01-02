//! Provider transport for the Rust harness.
//!
//! The Swift sidecar delegated wire encoding to AgentCore's OpenAI-compatible
//! client. This module owns the same local-first endpoint policy and a
//! streaming `/chat/completions` client with tool-call delta assembly.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use vibe_protocol::{BackendConfig, BackendKind, ModelSpec};

use crate::conversation::{ChatImagePayload, ChatMessage, Role, ToolCallInvocation};
use crate::compatibility::WireCompatibility;
use crate::thinking::{anthropic_thinking, apply_openai_thinking, responses_reasoning, ThinkingRequest};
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
        /// Server-reported cached prompt tokens; 0 when the backend does not
        /// expose them (the wire event then carries no cachedPromptTokens).
        cached_prompt_tokens: i64,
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
    pub thinking: Option<ThinkingRequest>,
    /// Resolved wire quirks for this backend+model (token-limit field, usage,
    /// reasoning replay). None keeps legacy defaults.
    pub compatibility: Option<WireCompatibility>,
    /// Stable prompt-cache key when the backend supports explicit routing.
    pub prompt_cache_key: Option<String>,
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
            thinking: None,
            compatibility: None,
            prompt_cache_key: None,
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
        BackendKind::Omlx => Some("http://127.0.0.1:8000/v1"),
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

fn wire_messages_compat(system_prompt: &str, messages: &[ChatMessage], compat: &WireCompatibility) -> Vec<Value> {
    let mut out = wire_messages(system_prompt, messages);
    if compat.require_assistant_after_tool {
        // Mistral-family endpoints reject a user row directly after a tool
        // result: insert an empty assistant acknowledgement between them.
        let mut patched = Vec::with_capacity(out.len() + 4);
        let mut previous_role: Option<String> = None;
        for message in out {
            if previous_role.as_deref() == Some("tool")
                && message.get("role").and_then(Value::as_str) == Some("user")
            {
                patched.push(json!({"role": "assistant", "content": ""}));
            }
            previous_role = message.get("role").and_then(Value::as_str).map(str::to_string);
            patched.push(message);
        }
        out = patched;
    }
    if let Some(field) = compat.reasoning_field.as_ref() {
        for message in out.iter_mut() {
            if message.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let existing = message.get("reasoning_content").and_then(Value::as_str).unwrap_or("");
            if existing.is_empty() && !compat.require_reasoning {
                continue;
            }
            if let Some(map) = message.as_object_mut() {
                let mut entry = map.remove("reasoning_content").unwrap_or(json!(""));
                if let Some(name) = entry.as_str() {
                    entry = json!(name);
                }
                map.insert(field.clone(), entry);
            }
        }
    }
    out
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
    let compat = request.compatibility.clone().unwrap_or_default();
    let messages = wire_messages_compat(&request.system_prompt, &request.messages, &compat);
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
        body.insert(compat.max_tokens_field.into(), json!(max_tokens));
    }
    body.insert("stream".into(), json!(true));
    if compat.stream_usage {
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let (Some(key), true) = (request.prompt_cache_key.as_ref(), compat.supports_prompt_cache_key) {
        if !key.is_empty() {
            body.insert("prompt_cache_key".into(), json!(key));
        }
    }
    if let Some(thinking) = request.thinking.as_ref() {
        apply_openai_thinking(&mut body, thinking);
    }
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

fn apply_usage(
    value: &Value,
    prompt: &mut Option<i64>,
    completion: &mut Option<i64>,
    cached: &mut Option<i64>,
) {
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
    // Cached prompt tokens, where the wire shape exposes them: OpenAI chat
    // completions (prompt_tokens_details), Responses API (input_tokens_details)
    // and Anthropic (cache_read_input_tokens — cache_creation is a write, not
    // a hit). Absent stays None; the renderer never invents a cache rate.
    if let Some(tokens) = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| usage.pointer("/input_tokens_details/cached_tokens"))
        .or_else(|| usage.get("cache_read_input_tokens"))
        .and_then(Value::as_i64)
    {
        *cached = Some(tokens);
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
    let mut cached_prompt_tokens = None;
    apply_usage(body, &mut prompt_tokens, &mut completion_tokens, &mut cached_prompt_tokens);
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
            cached_prompt_tokens: cached_prompt_tokens.unwrap_or(0),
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
    cached_prompt_tokens: &mut Option<i64>,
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
    apply_usage(&value, prompt_tokens, completion_tokens, cached_prompt_tokens);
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

/// Stream one completion through the transport appropriate for the backend
/// kind. Deltas are delivered as they arrive; the returned completion contains
/// the fully assembled assistant message and tool calls.
pub async fn stream_completion(
    client: &reqwest::Client,
    backend: &BackendConfig,
    request: &ChatRequest,
    cancel: &CancellationToken,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
) -> Result<TurnCompletion, BackendError> {
    match backend.kind {
        BackendKind::Anthropic => {
            anthropic_completion(client, backend, request, cancel, on_delta).await
        }
        BackendKind::Openai => {
            openai_responses_completion(client, backend, request, cancel, on_delta).await
        }
        BackendKind::Google => {
            google_completion(client, backend, request, cancel, on_delta).await
        }
        _ => openai_compatible_completion(client, backend, request, cancel, on_delta).await,
    }
}

async fn openai_compatible_completion(
    client: &reqwest::Client,
    backend: &BackendConfig,
    request: &ChatRequest,
    cancel: &CancellationToken,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
) -> Result<TurnCompletion, BackendError> {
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
        let mut cached_prompt_tokens = None;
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
                &mut cached_prompt_tokens,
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
    let mut cached_prompt_tokens: Option<i64> = None;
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
                &mut cached_prompt_tokens,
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
            &mut cached_prompt_tokens,
            &mut done,
            on_delta,
        )?;
    }
    if let (Some(prompt), Some(completion)) = (prompt_tokens, completion_tokens) {
        on_delta(StreamDelta::Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            cached_prompt_tokens: cached_prompt_tokens.unwrap_or(0),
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


// ───────────────────────────── provider helpers ──────────────────────────

async fn provider_post(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, BackendError> {
    let mut builder = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .json(body);
    for (key, value) in headers {
        builder = builder.header(key, value);
    }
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
        return Err(BackendError::Http { status: status.as_u16(), body: clipped });
    }
    Ok(response)
}

fn handle_provider_sse_line(
    line: &str,
    on_json: &mut (dyn FnMut(&Value) -> Result<bool, BackendError> + Send),
) -> Result<bool, BackendError> {
    let trimmed = line.trim();
    if !trimmed.starts_with("data:") {
        return Ok(false);
    }
    let payload = trimmed[5..].trim();
    if payload.is_empty() {
        return Ok(false);
    }
    if payload == "[DONE]" {
        return Ok(true);
    }
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        return Ok(false);
    };
    match value {
        Value::Array(items) => {
            for item in items {
                if on_json(&item)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        other => on_json(&other),
    }
}

/// Read SSE lines (or a single JSON response) and invoke `on_json` per event.
/// The callback returns `true` to stop reading.
async fn read_provider_events(
    response: reqwest::Response,
    cancel: &CancellationToken,
    on_json: &mut (dyn FnMut(&Value) -> Result<bool, BackendError> + Send),
) -> Result<(), BackendError> {
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !content_type.contains("event-stream") {
        let text = tokio::select! {
            _ = cancel.cancelled() => return Err(BackendError::Cancelled),
            result = response.text() => result.map_err(|error| BackendError::Transport(error.to_string()))?,
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(BackendError::Decode("empty response body".into()));
        }
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|error| BackendError::Decode(error.to_string()))?;
        match value {
            Value::Array(items) => {
                for item in items {
                    if on_json(&item)? {
                        break;
                    }
                }
            }
            other => {
                on_json(&other)?;
            }
        }
        return Ok(());
    }
    let mut stream = response.bytes_stream();
    let mut pending: Vec<u8> = Vec::new();
    loop {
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
            if handle_provider_sse_line(line.trim_end_matches(['\r', '\n']), on_json)? {
                return Ok(());
            }
        }
    }
    if !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending);
        let _ = handle_provider_sse_line(line.trim(), on_json)?;
    }
    Ok(())
}

fn provider_headers(backend: &BackendConfig) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if let Some(key) = backend.api_key.as_deref().map(str::trim).filter(|key| !key.is_empty()) {
        headers.push(("Authorization".into(), format!("Bearer {key}")));
    }
    headers
}

fn system_text(request: &ChatRequest) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !request.system_prompt.trim().is_empty() {
        parts.push(request.system_prompt.clone());
    }
    for message in &request.messages {
        if message.role == Role::System && !message.content.trim().is_empty() {
            parts.push(message.content.clone());
        }
    }
    parts.join("\n\n")
}

fn parse_tool_input(arguments: &str) -> Value {
    serde_json::from_str(arguments).unwrap_or_else(|_| json!({}))
}

fn merge_role_blocks(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) {
                content.extend(blocks);
                return;
            }
            if let Some(parts) = last.get_mut("parts").and_then(Value::as_array_mut) {
                parts.extend(blocks);
                return;
            }
        }
    }
    messages.push(json!({"role": role, "content": blocks}));
}

fn data_url_parts(data_url: &str) -> Option<(String, String)> {
    let rest = data_url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.trim_end_matches(";base64").to_string();
    Some((if mime.is_empty() { "image/png".into() } else { mime }, data.to_string()))
}

// ───────────────────────────── Anthropic Messages ─────────────────────────

fn anthropic_request_body(request: &ChatRequest) -> Value {
    let system = system_text(request);
    let mut messages: Vec<Value> = Vec::new();
    for message in &request.messages {
        match message.role {
            Role::System => {}
            Role::User => {
                let mut blocks = Vec::new();
                if !message.content.is_empty() {
                    blocks.push(json!({"type": "text", "text": message.content}));
                }
                for image in &message.images {
                    if let Some((mime, data)) = data_url_parts(&image.data_url()) {
                        blocks.push(json!({
                            "type": "image",
                            "source": {"type": "base64", "media_type": mime, "data": data}
                        }));
                    }
                }
                merge_role_blocks(&mut messages, "user", blocks);
            }
            Role::Assistant => {
                let mut blocks = Vec::new();
                if !message.content.is_empty() {
                    blocks.push(json!({"type": "text", "text": message.content}));
                }
                for call in &message.tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": parse_tool_input(&call.arguments)
                    }));
                }
                merge_role_blocks(&mut messages, "assistant", blocks);
            }
            Role::Tool => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": message.content,
                    "is_error": false
                });
                merge_role_blocks(&mut messages, "user", vec![block]);
            }
        }
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    if !system.is_empty() {
        body.insert("system".into(), json!(system));
    }
    let mut max_tokens = request.max_tokens.unwrap_or(4096).max(1);
    if let Some(thinking) = request.thinking.as_ref() {
        if let Some((thinking_obj, floor)) = anthropic_thinking(thinking) {
            max_tokens = max_tokens.max(floor);
            body.insert("thinking".into(), thinking_obj);
        }
    }
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("temperature".into(), json!(request.temperature));
    body.insert("top_p".into(), json!(request.top_p));
    if !request.tools.is_empty() {
        let last_index = request.tools.len() - 1;
        let tools: Vec<Value> = request
            .tools
            .iter()
            .enumerate()
            .map(|(index, tool)| {
                let mut encoded = json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters
                });
                if index == last_index {
                    encoded["cache_control"] = json!({"type": "ephemeral"});
                }
                encoded
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    Value::Object(body)
}

fn map_anthropic_stop_reason(reason: &str) -> String {
    match reason {
        "tool_use" => "tool_calls".into(),
        "max_tokens" => "length".into(),
        "stop_sequence" | "end_turn" => "stop".into(),
        other => other.to_string(),
    }
}

async fn anthropic_completion(
    client: &reqwest::Client,
    backend: &BackendConfig,
    request: &ChatRequest,
    cancel: &CancellationToken,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
) -> Result<TurnCompletion, BackendError> {
    let base_url = resolved_base_url(backend)?;
    let url = format!("{}/messages", base_url.trim_end_matches('/'));
    let mut headers = vec![("anthropic-version".to_string(), "2023-06-01".to_string())];
    if let Some(key) = backend.api_key.as_deref().map(str::trim).filter(|key| !key.is_empty()) {
        headers.push(("x-api-key".into(), key.to_string()));
    }
    let body = anthropic_request_body(request);
    let response = provider_post(client, &url, &headers, &body, cancel).await?;
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut prompt_tokens: Option<i64> = None;
    let mut completion_tokens: Option<i64> = None;
    let mut cached_prompt_tokens: Option<i64> = None;
    let mut stop_reason = "stop".to_string();
    let mut tool_blocks: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
    {
        let mut on_json = |event: &Value| -> Result<bool, BackendError> {
            match event.get("type").and_then(Value::as_str) {
                Some("message") if event.get("content").is_some() => {
                    // Non-streaming Anthropic message fallback.
                    if let Some(usage) = event.get("usage") {
                        let input = usage.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
                        let cache_read = usage.get("cache_read_input_tokens").and_then(Value::as_i64).unwrap_or(0);
                        let cache_write = usage.get("cache_creation_input_tokens").and_then(Value::as_i64).unwrap_or(0);
                        prompt_tokens = Some(input + cache_read + cache_write);
                        if cache_read > 0 {
                            cached_prompt_tokens = Some(cache_read);
                        }
                        if let Some(output) = usage.get("output_tokens").and_then(Value::as_i64) {
                            completion_tokens = Some(output);
                        }
                    }
                    if let Some(reason) = event.get("stop_reason").and_then(Value::as_str) {
                        stop_reason = map_anthropic_stop_reason(reason);
                    }
                    let mut tool_index = 0usize;
                    if let Some(blocks) = event.get("content").and_then(Value::as_array) {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(text) = block.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                                        content.push_str(text);
                                        on_delta(StreamDelta::Text(text.to_string()));
                                    }
                                }
                                Some("thinking") => {
                                    if let Some(text) = block.get("thinking").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                                        reasoning.push_str(text);
                                        on_delta(StreamDelta::Reasoning(text.to_string()));
                                    }
                                }
                                Some("tool_use") => {
                                    let id = block.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                                    let name = block.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                                    let args = block.get("input").map(|v| v.to_string()).unwrap_or_else(|| "{}".into());
                                    tool_blocks.insert(tool_index, (id, name, args));
                                    tool_index += 1;
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(true)
                }
                Some("message_start") => {
                    if let Some(usage) = event.pointer("/message/usage") {
                        let input = usage.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
                        let cache_read = usage.get("cache_read_input_tokens").and_then(Value::as_i64).unwrap_or(0);
                        let cache_write = usage.get("cache_creation_input_tokens").and_then(Value::as_i64).unwrap_or(0);
                        prompt_tokens = Some(input + cache_read + cache_write);
                        if cache_read > 0 {
                            cached_prompt_tokens = Some(cache_read);
                        }
                    }
                    Ok(false)
                }
                Some("content_block_start") => {
                    let block_index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if let Some(block) = event.get("content_block") {
                        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                            let id = block.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                            tool_blocks.insert(block_index, (id, name, String::new()));
                        }
                    }
                    Ok(false)
                }
                Some("content_block_delta") => {
                    let block_index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if let Some(delta) = event.get("delta") {
                        match delta.get("type").and_then(Value::as_str) {
                            Some("text_delta") => {
                                if let Some(text) = delta.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                                    content.push_str(text);
                                    on_delta(StreamDelta::Text(text.to_string()));
                                }
                            }
                            Some("thinking_delta") => {
                                if let Some(text) = delta.get("thinking").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                                    reasoning.push_str(text);
                                    on_delta(StreamDelta::Reasoning(text.to_string()));
                                }
                            }
                            Some("input_json_delta") => {
                                if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                                    if let Some((_, _, args)) = tool_blocks.get_mut(&block_index) {
                                        args.push_str(partial);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(false)
                }
                Some("message_delta") => {
                    if let Some(usage) = event.get("usage") {
                        if let Some(output) = usage.get("output_tokens").and_then(Value::as_i64) {
                            completion_tokens = Some(output);
                        }
                    }
                    if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                        stop_reason = map_anthropic_stop_reason(reason);
                    }
                    Ok(false)
                }
                Some("message_stop") => Ok(true),
                Some("error") => {
                    let message = event
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Anthropic stream error");
                    Err(BackendError::Transport(message.to_string()))
                }
                _ => Ok(false),
            }
        };
        read_provider_events(response, cancel, &mut on_json).await?;
    }
    if let (Some(prompt), Some(completion)) = (prompt_tokens, completion_tokens) {
        on_delta(StreamDelta::Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            cached_prompt_tokens: cached_prompt_tokens.unwrap_or(0),
        });
    }
    let tool_calls: Vec<ToolCallInvocation> = tool_blocks
        .into_values()
        .filter(|(_, name, _)| !name.is_empty())
        .map(|(id, name, arguments)| ToolCallInvocation {
            id: if id.is_empty() { format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]) } else { id },
            name,
            arguments: if arguments.trim().is_empty() { "{}".into() } else { arguments },
        })
        .collect();
    if !tool_calls.is_empty() && stop_reason == "stop" {
        stop_reason = "tool_calls".into();
    }
    Ok(TurnCompletion {
        content,
        reasoning: if reasoning.is_empty() { None } else { Some(reasoning) },
        tool_calls,
        finish_reason: Some(stop_reason),
        prompt_tokens,
        completion_tokens,
    })
}

// ───────────────────────────── OpenAI Responses ──────────────────────────

fn openai_responses_request_body(request: &ChatRequest) -> Value {
    let system = system_text(request);
    let mut input: Vec<Value> = Vec::new();
    for message in &request.messages {
        match message.role {
            Role::System => {}
            Role::User => {
                let mut content: Vec<Value> = Vec::new();
                if !message.content.is_empty() {
                    content.push(json!({"type": "input_text", "text": message.content}));
                }
                for image in &message.images {
                    content.push(json!({"type": "input_image", "image_url": image.data_url()}));
                }
                if !content.is_empty() {
                    input.push(json!({"type": "message", "role": "user", "content": content}));
                }
            }
            Role::Assistant => {
                if !message.content.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": message.content}]
                    }));
                }
                for call in &message.tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments
                    }));
                }
            }
            Role::Tool => {
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": message.tool_call_id.clone().unwrap_or_default(),
                    "output": message.content
                }));
            }
        }
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("input".into(), Value::Array(input));
    body.insert("stream".into(), json!(true));
    body.insert("store".into(), json!(false));
    if !system.is_empty() {
        body.insert("instructions".into(), json!(system));
    }
    body.insert("max_output_tokens".into(), json!(request.max_tokens.unwrap_or(4096).max(1)));
    body.insert("temperature".into(), json!(request.temperature));
    body.insert("top_p".into(), json!(request.top_p));
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(reasoning) = request.thinking.as_ref().and_then(responses_reasoning) {
        body.insert("reasoning".into(), reasoning);
    }
    Value::Object(body)
}

#[derive(Default)]
struct ResponsesToolState {
    tools: Vec<ToolCallInvocation>,
    by_item: BTreeMap<String, usize>,
    by_call: BTreeMap<String, usize>,
}

impl ResponsesToolState {
    fn record(&mut self, item: &Value, final_item: bool) {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return;
        }
        let call_id = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| call_id.clone());
        let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let index = if let Some(index) = self.by_item.get(&item_id).copied() {
            index
        } else if let Some(index) = self.by_call.get(&call_id).copied() {
            self.by_item.insert(item_id.clone(), index);
            if self.tools[index].name.is_empty() {
                self.tools[index].name = name;
            }
            index
        } else {
            let index = self.tools.len();
            self.tools.push(ToolCallInvocation {
                id: call_id.clone(),
                name,
                arguments: String::new(),
            });
            self.by_item.insert(item_id.clone(), index);
            self.by_call.insert(call_id.clone(), index);
            index
        };
        if final_item {
            let full = item.get("arguments").and_then(Value::as_str).unwrap_or("");
            if !full.is_empty() {
                let existing = &mut self.tools[index].arguments;
                if existing.is_empty() {
                    existing.push_str(full);
                } else if full.starts_with(existing.as_str()) {
                    let rest = full[existing.len()..].to_string();
                    existing.push_str(&rest);
                } else if existing != full {
                    *existing = full.to_string();
                }
            }
        }
    }

    fn append_arguments(&mut self, item_id: &str, call_id: Option<&str>, delta: &str) {
        let index = self
            .by_item
            .get(item_id)
            .copied()
            .or_else(|| call_id.and_then(|id| self.by_call.get(id).copied()));
        if let Some(index) = index {
            self.tools[index].arguments.push_str(delta);
        }
    }

    fn finalize(&mut self) -> Vec<ToolCallInvocation> {
        self.tools
            .drain(..)
            .filter(|tool| !tool.name.is_empty())
            .map(|mut tool| {
                if tool.arguments.trim().is_empty() {
                    tool.arguments = "{}".into();
                }
                tool
            })
            .collect()
    }
}

async fn openai_responses_completion(
    client: &reqwest::Client,
    backend: &BackendConfig,
    request: &ChatRequest,
    cancel: &CancellationToken,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
) -> Result<TurnCompletion, BackendError> {
    let base_url = resolved_base_url(backend)?;
    let url = format!("{}/responses", base_url.trim_end_matches('/'));
    let headers = provider_headers(backend);
    let body = openai_responses_request_body(request);
    let response = provider_post(client, &url, &headers, &body, cancel).await?;
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut prompt_tokens: Option<i64> = None;
    let mut completion_tokens: Option<i64> = None;
    let mut cached_prompt_tokens: Option<i64> = None;
    let mut stop_reason = "stop".to_string();
    let mut emitted_text_delta = false;
    let mut emitted_tool = false;
    let mut tools = ResponsesToolState::default();
    let process_full_response = |event: &Value,
                                     content: &mut String,
                                     reasoning: &mut String,
                                     prompt_tokens: &mut Option<i64>,
                                     completion_tokens: &mut Option<i64>,
                                     cached_prompt_tokens: &mut Option<i64>,
                                     stop_reason: &mut String,
                                     emitted_tool: &mut bool,
                                     tools: &mut ResponsesToolState,
                                     on_delta: &mut (dyn FnMut(StreamDelta) + Send)| {
        apply_usage(event, prompt_tokens, completion_tokens, cached_prompt_tokens);
        if event.get("status").and_then(Value::as_str) == Some("incomplete") {
            *stop_reason = "length".into();
        }
        let mut full_text = String::new();
        if let Some(output) = event.get("output").and_then(Value::as_array) {
            for item in output {
                match item.get("type").and_then(Value::as_str) {
                    Some("message") => {
                        if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                            for block in blocks {
                                if let Some(text) = block.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                                    full_text.push_str(text);
                                }
                            }
                        }
                    }
                    Some("reasoning") => {
                        if let Some(summary) = item.get("summary").and_then(Value::as_array) {
                            for block in summary {
                                if let Some(text) = block.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                                    reasoning.push_str(text);
                                    on_delta(StreamDelta::Reasoning(text.to_string()));
                                }
                            }
                        }
                    }
                    Some("function_call") => {
                        tools.record(item, true);
                        *emitted_tool = true;
                    }
                    _ => {}
                }
            }
        }
        if !full_text.is_empty() {
            content.push_str(&full_text);
            on_delta(StreamDelta::Text(full_text));
        }
    };
    {
        let mut on_json = |event: &Value| -> Result<bool, BackendError> {
            let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
            match event_type {
                "response.output_text.delta" => {
                    if let Some(delta) = event.get("delta").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                        content.push_str(delta);
                        on_delta(StreamDelta::Text(delta.to_string()));
                        emitted_text_delta = true;
                    }
                    Ok(false)
                }
                "response.reasoning_summary_text.delta"
                | "response.reasoning_text.delta"
                | "response.reasoning.delta" => {
                    if let Some(delta) = event.get("delta").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                        reasoning.push_str(delta);
                        on_delta(StreamDelta::Reasoning(delta.to_string()));
                    }
                    Ok(false)
                }
                "response.output_text.done" => {
                    if !emitted_text_delta {
                        if let Some(text) = event.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                            content.push_str(text);
                            on_delta(StreamDelta::Text(text.to_string()));
                            emitted_text_delta = true;
                        }
                    }
                    Ok(false)
                }
                "response.output_item.added" => {
                    if let Some(item) = event.get("item") {
                        if item.get("type").and_then(Value::as_str) == Some("function_call") {
                            tools.record(item, false);
                            emitted_tool = true;
                        }
                    }
                    Ok(false)
                }
                "response.output_item.done" => {
                    if let Some(item) = event.get("item") {
                        if item.get("type").and_then(Value::as_str) == Some("function_call") {
                            tools.record(item, true);
                            emitted_tool = true;
                        }
                    }
                    Ok(false)
                }
                "response.function_call_arguments.delta" => {
                    let item_id = event
                        .get("item_id")
                        .or_else(|| event.get("call_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let call_id = event.get("call_id").and_then(Value::as_str);
                    if let Some(delta) = event.get("delta").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                        tools.append_arguments(item_id, call_id, delta);
                        emitted_tool = true;
                    }
                    Ok(false)
                }
                "response.function_call_arguments.done" => {
                    let item_id = event
                        .get("item_id")
                        .or_else(|| event.get("call_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let call_id = event.get("call_id").and_then(Value::as_str);
                    if let Some(arguments) = event.get("arguments").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                        tools.append_arguments(item_id, call_id, arguments);
                        emitted_tool = true;
                    }
                    Ok(false)
                }
                "response.completed" | "response.incomplete" => {
                    if let Some(response_value) = event.get("response") {
                        if let Some(usage) = response_value.get("usage") {
                            if let Some(input) = usage.get("input_tokens").and_then(Value::as_i64) {
                                prompt_tokens = Some(input);
                            }
                            if let Some(output) = usage.get("output_tokens").and_then(Value::as_i64) {
                                completion_tokens = Some(output);
                            }
                        }
                        if response_value.get("status").and_then(Value::as_str) == Some("incomplete") {
                            let reason = response_value
                                .pointer("/incomplete_details/reason")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            stop_reason = if reason.contains("max_output") { "length".into() } else { "incomplete".into() };
                        }
                        if let Some(output) = response_value.get("output").and_then(Value::as_array) {
                            for item in output {
                                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                                    tools.record(item, true);
                                    emitted_tool = true;
                                }
                            }
                        }
                    }
                    Ok(true)
                }
                "response.failed" | "error" => {
                    let message = event
                        .pointer("/response/error/message")
                        .or_else(|| event.pointer("/error/message"))
                        .or_else(|| event.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("Responses API stream error");
                    Err(BackendError::Transport(message.to_string()))
                }
                "" if event.get("output").is_some() => {
                    process_full_response(
                        event,
                        &mut content,
                        &mut reasoning,
                        &mut prompt_tokens,
                        &mut completion_tokens,
                        &mut cached_prompt_tokens,
                        &mut stop_reason,
                        &mut emitted_tool,
                        &mut tools,
                        on_delta,
                    );
                    Ok(true)
                }
                _ => Ok(false),
            }
        };
        read_provider_events(response, cancel, &mut on_json).await?;
    }
    if emitted_tool && stop_reason == "stop" {
        stop_reason = "tool_calls".into();
    }
    if let (Some(prompt), Some(completion)) = (prompt_tokens, completion_tokens) {
        on_delta(StreamDelta::Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            cached_prompt_tokens: cached_prompt_tokens.unwrap_or(0),
        });
    }
    Ok(TurnCompletion {
        content,
        reasoning: if reasoning.is_empty() { None } else { Some(reasoning) },
        tool_calls: tools.finalize(),
        finish_reason: Some(stop_reason),
        prompt_tokens,
        completion_tokens,
    })
}

// ───────────────────────────── Google Gemini ─────────────────────────────

fn gemini_request_body(request: &ChatRequest) -> Value {
    let system = system_text(request);
    let mut tool_names: HashMap<String, String> = HashMap::new();
    for message in &request.messages {
        if message.role == Role::Assistant {
            for call in &message.tool_calls {
                tool_names.insert(call.id.clone(), call.name.clone());
            }
        }
    }
    let mut contents: Vec<Value> = Vec::new();
    fn append_parts(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
        if parts.is_empty() {
            return;
        }
        if let Some(last) = contents.last_mut() {
            if last.get("role").and_then(Value::as_str) == Some(role) {
                if let Some(existing) = last.get_mut("parts").and_then(Value::as_array_mut) {
                    existing.extend(parts);
                    return;
                }
            }
        }
        contents.push(json!({"role": role, "parts": parts}));
    }
    for message in &request.messages {
        match message.role {
            Role::System => {}
            Role::User => {
                let mut parts = Vec::new();
                if !message.content.is_empty() {
                    parts.push(json!({"text": message.content}));
                }
                for image in &message.images {
                    if let Some((mime, data)) = data_url_parts(&image.data_url()) {
                        parts.push(json!({"inlineData": {"mimeType": mime, "data": data}}));
                    }
                }
                append_parts(&mut contents, "user", parts);
            }
            Role::Assistant => {
                let mut parts = Vec::new();
                if !message.content.is_empty() {
                    parts.push(json!({"text": message.content}));
                }
                for call in &message.tool_calls {
                    parts.push(json!({
                        "functionCall": {"name": call.name, "args": parse_tool_input(&call.arguments)}
                    }));
                }
                append_parts(&mut contents, "model", parts);
            }
            Role::Tool => {
                let id = message.tool_call_id.clone().unwrap_or_default();
                let name = tool_names.get(&id).cloned().unwrap_or_else(|| "tool".into());
                append_parts(
                    &mut contents,
                    "user",
                    vec![json!({"functionResponse": {"name": name, "response": {"content": message.content}}})],
                );
            }
        }
    }
    let mut body = Map::new();
    body.insert("contents".into(), Value::Array(contents));
    if !system.is_empty() {
        body.insert("systemInstruction".into(), json!({"parts": [{"text": system}]}));
    }
    if !request.tools.is_empty() {
        let declarations: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters
                })
            })
            .collect();
        body.insert("tools".into(), json!([{"functionDeclarations": declarations}]));
    }
    let mut generation = Map::new();
    generation.insert("temperature".into(), json!(request.temperature));
    generation.insert("topP".into(), json!(request.top_p));
    if let Some(max_tokens) = request.max_tokens.filter(|value| *value > 0) {
        generation.insert("maxOutputTokens".into(), json!(max_tokens));
    }
    body.insert("generationConfig".into(), Value::Object(generation));
    Value::Object(body)
}

fn map_gemini_finish_reason(reason: &str) -> String {
    match reason {
        "STOP" => "stop".into(),
        "MAX_TOKENS" => "length".into(),
        other => other.to_lowercase(),
    }
}

async fn google_completion(
    client: &reqwest::Client,
    backend: &BackendConfig,
    request: &ChatRequest,
    cancel: &CancellationToken,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
) -> Result<TurnCompletion, BackendError> {
    let base_url = resolved_base_url(backend)?;
    let native_base = base_url.strip_suffix("/openai").unwrap_or(&base_url).trim_end_matches('/').to_string();
    let model_path = if request.model.starts_with("models/") {
        request.model.clone()
    } else {
        format!("models/{}", request.model)
    };
    let url = format!("{native_base}/{model_path}:streamGenerateContent?alt=sse");
    let mut headers = Vec::new();
    if let Some(key) = backend.api_key.as_deref().map(str::trim).filter(|key| !key.is_empty()) {
        headers.push(("x-goog-api-key".to_string(), key.to_string()));
    }
    let body = gemini_request_body(request);
    let response = provider_post(client, &url, &headers, &body, cancel).await?;
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut prompt_tokens: Option<i64> = None;
    let mut completion_tokens: Option<i64> = None;
    let mut stop_reason = "stop".to_string();
    let mut tool_calls: Vec<ToolCallInvocation> = Vec::new();
    let mut emitted_any = false;
    {
        let mut on_json = |chunk: &Value| -> Result<bool, BackendError> {
            if let Some(usage) = chunk.get("usageMetadata") {
                let input = usage.get("promptTokenCount").and_then(Value::as_i64).unwrap_or(0);
                let output = usage.get("candidatesTokenCount").and_then(Value::as_i64).unwrap_or(0);
                let cached = usage.get("cachedContentTokenCount").and_then(Value::as_i64).unwrap_or(0);
                prompt_tokens = Some(input);
                completion_tokens = Some(output);
                on_delta(StreamDelta::Usage { prompt_tokens: input, completion_tokens: output, cached_prompt_tokens: cached });
            }
            if let Some(candidates) = chunk.get("candidates").and_then(Value::as_array) {
                for candidate in candidates {
                    if let Some(parts) = candidate.pointer("/content/parts").and_then(Value::as_array) {
                        for part in parts {
                            if let Some(text) = part.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                                    reasoning.push_str(text);
                                    on_delta(StreamDelta::Reasoning(text.to_string()));
                                } else {
                                    content.push_str(text);
                                    on_delta(StreamDelta::Text(text.to_string()));
                                }
                                emitted_any = true;
                            }
                            if let Some(call) = part.get("functionCall") {
                                if let Some(name) = call.get("name").and_then(Value::as_str) {
                                    let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                                    let args_string = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
                                    tool_calls.push(ToolCallInvocation {
                                        id: format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
                                        name: name.to_string(),
                                        arguments: args_string,
                                    });
                                    emitted_any = true;
                                }
                            }
                        }
                    }
                    if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                        stop_reason = map_gemini_finish_reason(reason);
                    }
                }
            }
            Ok(false)
        };
        read_provider_events(response, cancel, &mut on_json).await?;
    }
    if !emitted_any && tool_calls.is_empty() && content.is_empty() && reasoning.is_empty() {
        return Err(BackendError::Decode("Gemini response produced no chunks".into()));
    }
    if !tool_calls.is_empty() && stop_reason == "stop" {
        stop_reason = "tool_calls".into();
    }
    Ok(TurnCompletion {
        content,
        reasoning: if reasoning.is_empty() { None } else { Some(reasoning) },
        tool_calls,
        finish_reason: Some(stop_reason),
        prompt_tokens,
        completion_tokens,
    })
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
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
    fn usage_parsing_extracts_cached_tokens_from_every_wire_shape() {
        // OpenAI chat completions: cached is a subset of prompt_tokens.
        let openai = serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 5,
            "prompt_tokens_details": { "cached_tokens": 92 }
        });
        let mut prompt = None;
        let mut completion = None;
        let mut cached = None;
        apply_usage(&openai, &mut prompt, &mut completion, &mut cached);
        assert_eq!((prompt, completion), (Some(100), Some(5)));
        assert_eq!(cached, Some(92));

        // Anthropic: cache_read is the served-from-cache figure; cache_creation
        // is a write (a miss), not a hit.
        let anthropic = serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 4,
            "cache_read_input_tokens": 90,
            "cache_creation_input_tokens": 7
        });
        let mut prompt = None;
        let mut completion = None;
        let mut cached = None;
        apply_usage(&anthropic, &mut prompt, &mut completion, &mut cached);
        assert_eq!((prompt, completion), (Some(10), Some(4)));
        assert_eq!(cached, Some(90));

        // Responses API: input_tokens_details.cached_tokens.
        let responses = serde_json::json!({
            "input_tokens": 100,
            "output_tokens": 5,
            "input_tokens_details": { "cached_tokens": 97 }
        });
        let mut prompt = None;
        let mut completion = None;
        let mut cached = None;
        apply_usage(&responses, &mut prompt, &mut completion, &mut cached);
        assert_eq!((prompt, completion), (Some(100), Some(5)));
        assert_eq!(cached, Some(97));

        // No cached field at all → None, never invented.
        let bare = serde_json::json!({ "prompt_tokens": 12, "completion_tokens": 3 });
        let mut prompt = None;
        let mut completion = None;
        let mut cached = None;
        apply_usage(&bare, &mut prompt, &mut completion, &mut cached);
        assert_eq!((prompt, completion), (Some(12), Some(3)));
        assert_eq!(cached, None);
    }

    #[test]
    fn omlx_default_matches_the_real_server_port() {
        // VibeCoder's AppSettings.omlxPort defaulted to 8080, but oMLX ships a
        // zero-config default of 8000 (verified live). Deliberate deviation from
        // Swift — see docs/deviations/omlx-default-port.md.
        assert_eq!(
            provider_default_url(BackendKind::Omlx),
            Some("http://127.0.0.1:8000/v1")
        );
    }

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

#[cfg(test)]
mod provider_wire_tests {
    use super::*;
    use crate::conversation::{ChatMessage, Role, ToolCallInvocation};
    use crate::thinking::{detect_thinking, ThinkingRequest};
    use vibe_protocol::{ModelSpec, ThinkingEffort};

    fn model(id: &str, supports: Option<bool>) -> ModelSpec {
        ModelSpec {
            id: id.into(),
            display_name: None,
            context_length: None,
            parameter_count_b: None,
            supports_tools: Some(true),
            supports_thinking: supports,
            supports_vision: None,
            family: None,
            quantization: None,
            compatibility: None,
        }
    }

    fn tool_request(model_id: &str, effort: Option<ThinkingEffort>) -> ChatRequest {
        let mut request = ChatRequest::new(
            model_id,
            "system prompt",
            vec![
                ChatMessage::user("check the file"),
                ChatMessage {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_calls: vec![ToolCallInvocation {
                        id: "call_1".into(),
                        name: "read_file".into(),
                        arguments: "{\"path\":\"a.txt\"}".into(),
                    }],
                    ..ChatMessage::assistant("")
                },
                ChatMessage::tool("call_1", "contents"),
            ],
            vec![ToolSchema {
                name: "read_file".into(),
                description: "Read a file".into(),
                parameters: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
            }],
        );
        request.thinking = effort.and_then(|effort| {
            detect_thinking(&model(model_id, None)).map(|cap| ThinkingRequest::new(cap, effort))
        });
        request
    }

    #[test]
    fn anthropic_body_uses_native_blocks_tools_cache_and_thinking() {
        let request = tool_request("claude-sonnet-4-5", Some(ThinkingEffort::High));
        let body = anthropic_request_body(&request);
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["system"], "system prompt");
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][1]["role"], "assistant");
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(body["messages"][1]["content"][0]["input"]["path"], "a.txt");
        assert_eq!(body["messages"][2]["role"], "user");
        assert_eq!(body["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "call_1");
        assert_eq!(body["tools"][0]["input_schema"]["required"][0], "path");
        assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["thinking"]["budget_tokens"], 16384);
        assert!(body["max_tokens"].as_u64().unwrap() >= 16384 + 1024);
    }

    #[test]
    fn responses_body_uses_instructions_function_items_and_reasoning() {
        let request = tool_request("gpt-5.1", Some(ThinkingEffort::Max));
        let body = openai_responses_request_body(&request);
        assert_eq!(body["instructions"], "system prompt");
        assert_eq!(body["store"], false);
        assert_eq!(body["input"][1]["type"], "function_call");
        assert_eq!(body["input"][2]["type"], "function_call_output");
        assert_eq!(body["input"][2]["call_id"], "call_1");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "read_file");
        // Responses maps max effort to high.
        assert_eq!(body["reasoning"]["effort"], "high");
    }

    #[test]
    fn gemini_body_uses_native_contents_and_function_response_names() {
        let request = tool_request("gemini-2.5-pro", None);
        let body = gemini_request_body(&request);
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "system prompt");
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["functionCall"]["name"], "read_file");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], "read_file");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["response"]["content"], "contents");
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "read_file");
    }

    #[test]
    fn openai_compatible_body_applies_glm_thinking() {
        let request = tool_request("glm-5.2", Some(ThinkingEffort::Medium));
        let body = request_body(&request);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "high");
    }
}
