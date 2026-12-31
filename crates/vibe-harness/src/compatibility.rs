//! OpenAI-compatible wire-quirk resolution.
//!
//! Port of the sidecar's `ProviderCompatibility.swift` over AgentCore's
//! `OpenAICompatibility`: per-provider/model decisions for the token-limit
//! field, reasoning replay, finish-reason strictness, stream usage and the
//! per-session prompt-cache key — with the model's explicit overrides winning.

use vibe_protocol::{BackendConfig, BackendKind, ModelSpec};

pub const RESERVED_REASONING_FIELDS: &[&str] = &["role", "content", "refusal", "tool_calls"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireCompatibility {
    /// Token-limit field: `max_tokens` or `max_completion_tokens`.
    pub max_tokens_field: &'static str,
    /// Ask for a final usage chunk on streaming requests.
    pub stream_usage: bool,
    /// Field name that carries prior assistant reasoning on replay.
    pub reasoning_field: Option<String>,
    /// Send the reasoning field even when a row has none.
    pub require_reasoning: bool,
    /// Provider rejects a user message directly after a tool result.
    pub require_assistant_after_tool: bool,
    /// Treat a stream that ends without finish_reason as a transport error.
    pub require_finish_reason: bool,
    /// Stable prompt-cache key support (sent as `prompt_cache_key`).
    pub supports_prompt_cache_key: bool,
}

impl Default for WireCompatibility {
    fn default() -> Self {
        Self {
            max_tokens_field: "max_tokens",
            stream_usage: true,
            reasoning_field: None,
            require_reasoning: false,
            require_assistant_after_tool: false,
            require_finish_reason: false,
            supports_prompt_cache_key: false,
        }
    }
}

fn normalized_max_tokens_field(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "max_tokens" => Some("max_tokens"),
        "max_completion_tokens" => Some("max_completion_tokens"),
        _ => None,
    }
}

fn normalized_reasoning_field(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() && first != '_' {
        return None;
    }
    if !trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    if RESERVED_REASONING_FIELDS.contains(&trimmed.to_ascii_lowercase().as_str()) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Resolve the wire quirks for one backend+model. Mirrors the sidecar's
/// `ProviderCompatibility.resolve`: cloud kinds tighten finish-reason checks
/// and pick their token-limit field; DeepSeek/Kimi replay reasoning content;
/// Mistral-family endpoints need an assistant row after tool results; explicit
/// model overrides always win.
pub fn resolve_wire_compatibility(backend: &BackendConfig, model: &ModelSpec) -> WireCompatibility {
    let mut compat = WireCompatibility::default();
    let id = model.id.to_ascii_lowercase();
    let family = model.family.as_deref().unwrap_or("").to_ascii_lowercase();
    let combined = format!("{family} {id}");
    let is_cloud = matches!(
        backend.kind,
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
    );
    if is_cloud {
        compat.require_finish_reason = true;
        compat.max_tokens_field = match backend.kind {
            BackendKind::Openai
            | BackendKind::Groq
            | BackendKind::Fireworks
            | BackendKind::Google
            | BackendKind::Openrouter
            | BackendKind::Xai => "max_completion_tokens",
            _ => "max_tokens",
        };
    }
    if combined.contains("deepseek")
        || combined.contains("kimi")
        || combined.contains("moonshot")
    {
        compat.max_tokens_field = "max_tokens";
        compat.reasoning_field = Some("reasoning_content".into());
        compat.require_reasoning = true;
    }
    if backend.kind == BackendKind::Mistral
        || combined.contains("mistral")
        || combined.contains("mixtral")
        || combined.contains("magistral")
        || combined.contains("devstral")
    {
        compat.require_assistant_after_tool = true;
    }
    if let Some(overrides) = model.compatibility.as_ref() {
        if let Some(field) = overrides
            .max_tokens_field
            .as_deref()
            .and_then(normalized_max_tokens_field)
        {
            compat.max_tokens_field = field;
        }
        if let Some(stream_usage) = overrides.stream_usage {
            compat.stream_usage = stream_usage;
        }
        if let Some(field) = overrides.reasoning_field.as_deref() {
            compat.reasoning_field = normalized_reasoning_field(field);
            if overrides.require_reasoning.is_none() {
                compat.require_reasoning = compat.reasoning_field.is_some();
            }
        }
        if let Some(require_reasoning) = overrides.require_reasoning {
            compat.require_reasoning = require_reasoning;
        }
        if let Some(after_tool) = overrides.require_assistant_after_tool {
            compat.require_assistant_after_tool = after_tool;
        }
        if let Some(finish) = overrides.require_finish_reason {
            compat.require_finish_reason = finish;
        }
        if let Some(cache_key) = overrides.supports_prompt_cache_key {
            compat.supports_prompt_cache_key = cache_key;
        }
    }
    compat
}

/// Stable per-session prompt-cache key (sidecar: `vc2-<sessionId>`; AgentCore
/// sends it only when the backend supports explicit cache routing).
pub fn prompt_cache_key(session_id: &str) -> String {
    format!("vc3-{session_id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_protocol::ProviderCompatibility as Overrides;

    fn empty_overrides() -> Overrides {
        Overrides {
            max_tokens_field: None,
            stream_usage: None,
            reasoning_field: None,
            require_reasoning: None,
            require_assistant_after_tool: None,
            require_finish_reason: None,
            supports_prompt_cache_key: None,
            cache_format: None,
            require_signature: None,
            supports_effort_updates: None,
            supports_system_updates: None,
            media_input: None,
        }
    }

    fn model(id: &str, family: Option<&str>, compat: Option<Overrides>) -> ModelSpec {
        ModelSpec {
            id: id.into(),
            display_name: None,
            context_length: None,
            parameter_count_b: None,
            supports_tools: None,
            supports_thinking: None,
            supports_vision: None,
            family: family.map(str::to_string),
            quantization: None,
            compatibility: compat,
        }
    }

    fn backend(kind: BackendKind) -> BackendConfig {
        BackendConfig {
            kind,
            base_url: None,
            api_key: None,
        }
    }

    #[test]
    fn cloud_kinds_tighten_wire_and_pick_token_field() {
        let compat = resolve_wire_compatibility(
            &backend(BackendKind::Openai),
            &model("gpt-5.1", None, None),
        );
        assert_eq!(compat.max_tokens_field, "max_completion_tokens");
        assert!(compat.require_finish_reason);
        let compat = resolve_wire_compatibility(
            &backend(BackendKind::Deepseek),
            &model("deepseek-v3.2", None, None),
        );
        assert_eq!(compat.max_tokens_field, "max_tokens");
        assert_eq!(compat.reasoning_field.as_deref(), Some("reasoning_content"));
        assert!(compat.require_reasoning);
        assert!(compat.require_finish_reason);
    }

    #[test]
    fn mistral_family_requires_assistant_after_tool() {
        let compat = resolve_wire_compatibility(
            &backend(BackendKind::Custom),
            &model("some-mistral-7b", Some("mistral"), None),
        );
        assert!(compat.require_assistant_after_tool);
        let compat = resolve_wire_compatibility(
            &backend(BackendKind::Ollama),
            &model("qwen3:8b", None, None),
        );
        assert!(!compat.require_assistant_after_tool);
    }

    #[test]
    fn explicit_overrides_win_and_normalize() {
        let overrides = Overrides {
            max_tokens_field: Some("max_completion_tokens".into()),
            reasoning_field: Some("my_reasoning".into()),
            require_reasoning: None,
            stream_usage: Some(false),
            require_assistant_after_tool: None,
            require_finish_reason: Some(false),
            supports_prompt_cache_key: Some(true),
            cache_format: None,
            require_signature: None,
            supports_effort_updates: None,
            supports_system_updates: None,
            media_input: None,
        };
        let compat = resolve_wire_compatibility(
            &backend(BackendKind::Ollama),
            &model("qwen3:8b", None, Some(overrides)),
        );
        assert_eq!(compat.max_tokens_field, "max_completion_tokens");
        assert_eq!(compat.reasoning_field.as_deref(), Some("my_reasoning"));
        assert!(compat.require_reasoning, "reasoning field implies require");
        assert!(!compat.stream_usage);
        assert!(!compat.require_finish_reason, "override clears cloud default");
        assert!(compat.supports_prompt_cache_key);
    }

    #[test]
    fn reserved_and_invalid_reasoning_fields_are_rejected() {
        let overrides = Overrides {
            max_tokens_field: None,
            reasoning_field: Some("tool_calls".into()),
            require_reasoning: None,
            stream_usage: None,
            require_assistant_after_tool: None,
            require_finish_reason: None,
            supports_prompt_cache_key: None,
            cache_format: None,
            require_signature: None,
            supports_effort_updates: None,
            supports_system_updates: None,
            media_input: None,
        };
        let compat = resolve_wire_compatibility(
            &backend(BackendKind::Custom),
            &model("x", None, Some(overrides)),
        );
        assert_eq!(compat.reasoning_field, None);
        assert!(!compat.require_reasoning);
        let overrides = Overrides {
            reasoning_field: Some("has space".into()),
            ..empty_overrides()
        };
        let compat = resolve_wire_compatibility(
            &backend(BackendKind::Custom),
            &model("x", None, Some(overrides)),
        );
        assert_eq!(compat.reasoning_field, None);
    }

    #[test]
    fn cache_key_is_stable_per_session() {
        assert_eq!(prompt_cache_key("s-1"), "vc3-s-1");
        assert_eq!(prompt_cache_key("s-1"), prompt_cache_key("s-1"));
        assert_ne!(prompt_cache_key("s-1"), prompt_cache_key("s-2"));
    }
}
