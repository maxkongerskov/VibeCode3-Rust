//! Thinking / reasoning capability detection and wire encoding.
//!
//! Port of AgentCore's `ThinkingModelScanner` and VibeCode2's renderer mirror:
//! the same model-family ladders and API styles decide which effort levels can
//! be encoded and how each provider body receives them.

use serde_json::{json, Map, Value};
use vibe_protocol::{ModelSpec, ThinkingEffort};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingStyle {
    OpenAiReasoningEffort,
    OpenAiReasoningObject,
    GlmThinking,
    AnthropicBudget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkingCapability {
    pub style: ThinkingStyle,
    pub levels: Vec<ThinkingEffort>,
    pub default_level: ThinkingEffort,
    pub label: &'static str,
}

impl ThinkingCapability {
    pub fn clamp(&self, effort: ThinkingEffort) -> ThinkingEffort {
        if self.levels.contains(&effort) {
            return effort;
        }
        if self.levels.contains(&self.default_level) {
            return self.default_level;
        }
        self.levels.first().copied().unwrap_or(ThinkingEffort::Off)
    }
}

#[derive(Debug, Clone)]
pub struct ThinkingRequest {
    pub capability: ThinkingCapability,
    pub effort: ThinkingEffort,
}

impl ThinkingRequest {
    pub fn new(capability: ThinkingCapability, effort: ThinkingEffort) -> Self {
        let effort = capability.clamp(effort);
        Self {
            capability,
            effort,
        }
    }
}

fn openai_effort_value(effort: ThinkingEffort) -> &'static str {
    match effort {
        ThinkingEffort::Off => "none",
        ThinkingEffort::Low => "low",
        ThinkingEffort::Medium => "medium",
        ThinkingEffort::High => "high",
        ThinkingEffort::Max => "max",
    }
}

fn normalize_model_id(raw: &str) -> String {
    let mut id = raw.trim().to_lowercase();
    if let Some(position) = id.rfind('/') {
        id = id[position + 1..].to_string();
    }
    for ext in [".gguf", ".safetensors", ".bin", ".mlx"] {
        if id.ends_with(ext) {
            id.truncate(id.len() - ext.len());
        }
    }
    id
}

fn matches(id: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| id.contains(needle))
}

const OPENAI_FULL: &[ThinkingEffort] = &[
    ThinkingEffort::Off,
    ThinkingEffort::Low,
    ThinkingEffort::Medium,
    ThinkingEffort::High,
    ThinkingEffort::Max,
];
const QWEN_LEVELS: &[ThinkingEffort] = &[
    ThinkingEffort::Off,
    ThinkingEffort::Low,
    ThinkingEffort::Medium,
    ThinkingEffort::High,
];
const QWEN4_LEVELS: &[ThinkingEffort] = &[
    ThinkingEffort::Off,
    ThinkingEffort::Low,
    ThinkingEffort::High,
    ThinkingEffort::Max,
];
const GLM_LEVELS: &[ThinkingEffort] = &[
    ThinkingEffort::Off,
    ThinkingEffort::High,
    ThinkingEffort::Max,
];
const O_SERIES_LEVELS: &[ThinkingEffort] = &[
    ThinkingEffort::Low,
    ThinkingEffort::Medium,
    ThinkingEffort::High,
];
const GROK_LEVELS: &[ThinkingEffort] = &[
    ThinkingEffort::Low,
    ThinkingEffort::Medium,
    ThinkingEffort::High,
    ThinkingEffort::Max,
];

fn capability(
    style: ThinkingStyle,
    levels: &[ThinkingEffort],
    default_level: ThinkingEffort,
    label: &'static str,
) -> ThinkingCapability {
    ThinkingCapability {
        style,
        levels: levels.to_vec(),
        default_level,
        label,
    }
}

fn detect_by_id(model_id: &str) -> Option<ThinkingCapability> {
    let id = normalize_model_id(model_id);
    if id.is_empty() {
        return None;
    }
    if matches(
        &id,
        &[
            "glm-5", "glm5", "glm_5", "glm-4.5", "glm-4.6", "glm-4.7", "glm-moe", "glm_moe",
            "glm-4-moe",
        ],
    ) {
        return Some(capability(
            ThinkingStyle::GlmThinking,
            GLM_LEVELS,
            ThinkingEffort::High,
            "Thinking",
        ));
    }
    if matches(&id, &["minimax-m1", "minimax-m2", "minimax-m3", "mini-max-m"]) {
        return Some(capability(
            ThinkingStyle::OpenAiReasoningEffort,
            QWEN_LEVELS,
            ThinkingEffort::Medium,
            "Thinking",
        ));
    }
    if matches(&id, &["o1", "o3", "o4", "gpt-5", "gpt5", "gpt-oss", "codex"]) {
        let full = matches(
            &id,
            &["gpt-5.1", "gpt-5.2", "gpt-5.5", "gpt-5.4", "xhigh", "oss"],
        );
        return Some(capability(
            ThinkingStyle::OpenAiReasoningEffort,
            if full { OPENAI_FULL } else { O_SERIES_LEVELS },
            ThinkingEffort::Medium,
            "Reasoning",
        ));
    }
    if matches(
        &id,
        &[
            "deepseek-r1",
            "deepseek-reasoner",
            "deepseek-v4",
            "deepseek-v3.1",
            "deepseek-v3.2",
            "r1-",
        ],
    ) {
        return Some(capability(
            ThinkingStyle::OpenAiReasoningEffort,
            OPENAI_FULL,
            ThinkingEffort::Medium,
            "Thinking",
        ));
    }
    if matches(&id, &["qwen4", "qwen-4"]) {
        return Some(capability(
            ThinkingStyle::OpenAiReasoningEffort,
            QWEN4_LEVELS,
            ThinkingEffort::High,
            "Thinking",
        ));
    }
    let is_qwen3_instruct_2507 =
        id.contains("qwen3") && id.contains("instruct") && id.contains("2507");
    if !is_qwen3_instruct_2507
        && (matches(&id, &["qwq", "qwen3"]) || (id.contains("qwen") && id.contains("think")))
    {
        return Some(capability(
            ThinkingStyle::OpenAiReasoningEffort,
            QWEN_LEVELS,
            ThinkingEffort::Medium,
            "Thinking",
        ));
    }
    if matches(
        &id,
        &[
            "magistral",
            "nemochonk",
            "mistral-5",
            "mistral5",
            "muse-glimmer",
            "glimmer-1.5",
        ],
    ) {
        return Some(capability(
            ThinkingStyle::OpenAiReasoningEffort,
            OPENAI_FULL,
            ThinkingEffort::Medium,
            "Thinking",
        ));
    }
    if matches(
        &id,
        &["grok-3", "grok-4", "grok-4.5", "grok-4-1", "grok-reason"],
    ) {
        return Some(capability(
            ThinkingStyle::OpenAiReasoningEffort,
            GROK_LEVELS,
            ThinkingEffort::High,
            "Reasoning",
        ));
    }
    if matches(
        &id,
        &[
            "claude-sonnet-4",
            "claude-opus-4",
            "claude-haiku-4",
            "claude-3-7",
            "claude-3.7",
            "claude-4-",
            "claude-4.",
        ],
    ) || id.ends_with("claude-4")
        || id.contains("claude4")
    {
        return Some(capability(
            ThinkingStyle::AnthropicBudget,
            OPENAI_FULL,
            ThinkingEffort::Medium,
            "Thinking",
        ));
    }
    if matches(&id, &["mxfp4", "mxfp8"]) {
        if id.contains("glm") {
            return Some(capability(
                ThinkingStyle::GlmThinking,
                GLM_LEVELS,
                ThinkingEffort::High,
                "Thinking",
            ));
        }
        if matches(&id, &["qwen", "qwq"]) {
            return Some(capability(
                ThinkingStyle::OpenAiReasoningEffort,
                QWEN_LEVELS,
                ThinkingEffort::Medium,
                "Thinking",
            ));
        }
        if matches(&id, &["deepseek", "r1"]) {
            return Some(capability(
                ThinkingStyle::OpenAiReasoningEffort,
                OPENAI_FULL,
                ThinkingEffort::Medium,
                "Thinking",
            ));
        }
    }
    if id.contains("reason") || id.contains("think") {
        return Some(capability(
            ThinkingStyle::OpenAiReasoningEffort,
            OPENAI_FULL,
            ThinkingEffort::Medium,
            "Thinking",
        ));
    }
    None
}

/// Resolve thinking capability from id, explicit support flag and family hint.
pub fn detect_thinking(model: &ModelSpec) -> Option<ThinkingCapability> {
    if model.supports_thinking == Some(false) {
        return None;
    }
    if let Some(capability) = detect_by_id(&model.id) {
        return Some(capability);
    }
    if model.supports_thinking != Some(true) {
        return None;
    }
    let family = model.family.as_deref().unwrap_or("").to_lowercase();
    if family.contains("glm") {
        return Some(capability(
            ThinkingStyle::GlmThinking,
            GLM_LEVELS,
            ThinkingEffort::High,
            "Thinking",
        ));
    }
    if family.contains("grok") {
        return Some(capability(
            ThinkingStyle::OpenAiReasoningEffort,
            GROK_LEVELS,
            ThinkingEffort::High,
            "Reasoning",
        ));
    }
    if family.contains("claude") {
        return Some(capability(
            ThinkingStyle::AnthropicBudget,
            OPENAI_FULL,
            ThinkingEffort::Medium,
            "Thinking",
        ));
    }
    Some(capability(
        ThinkingStyle::OpenAiReasoningEffort,
        QWEN_LEVELS,
        ThinkingEffort::Medium,
        "Thinking",
    ))
}

/// Encode thinking into an OpenAI-compatible `/chat/completions` body.
pub fn apply_openai_thinking(body: &mut Map<String, Value>, thinking: &ThinkingRequest) {
    let level = thinking.capability.clamp(thinking.effort);
    match thinking.capability.style {
        ThinkingStyle::OpenAiReasoningEffort => {
            if level == ThinkingEffort::Off && !thinking.capability.levels.contains(&ThinkingEffort::Off) {
                return;
            }
            body.insert("reasoning_effort".into(), json!(openai_effort_value(level)));
        }
        ThinkingStyle::OpenAiReasoningObject => {
            body.insert(
                "reasoning".into(),
                json!({"effort": openai_effort_value(level)}),
            );
        }
        ThinkingStyle::GlmThinking => {
            if level == ThinkingEffort::Off {
                body.insert("thinking".into(), json!({"type": "disabled"}));
            } else {
                body.insert("thinking".into(), json!({"type": "enabled"}));
                body.insert(
                    "reasoning_effort".into(),
                    json!(if level == ThinkingEffort::Max { "max" } else { "high" }),
                );
            }
        }
        ThinkingStyle::AnthropicBudget => {
            if level == ThinkingEffort::Off {
                return;
            }
            let budget = match level {
                ThinkingEffort::Low => 2048,
                ThinkingEffort::Medium => 8192,
                ThinkingEffort::High => 16384,
                ThinkingEffort::Max => 32768,
                ThinkingEffort::Off => return,
            };
            body.insert(
                "thinking".into(),
                json!({"type": "enabled", "budget_tokens": budget}),
            );
        }
    }
}

/// Thinking fields for the native Anthropic Messages API. Returns
/// `(thinking_object, required_max_tokens_floor)` when thinking is enabled.
pub fn anthropic_thinking(thinking: &ThinkingRequest) -> Option<(Value, u32)> {
    if thinking.capability.style != ThinkingStyle::AnthropicBudget {
        return None;
    }
    let level = thinking.capability.clamp(thinking.effort);
    if level == ThinkingEffort::Off {
        return None;
    }
    let budget = match level {
        ThinkingEffort::Low => 2048,
        ThinkingEffort::Medium => 8192,
        ThinkingEffort::High => 16384,
        ThinkingEffort::Max => 32768,
        ThinkingEffort::Off => return None,
    };
    Some((
        json!({"type": "enabled", "budget_tokens": budget}),
        (budget + 1024) as u32,
    ))
}

/// Thinking field for the native OpenAI Responses API. AgentCore only applies
/// the OpenAI reasoning-effort styles there and maps Max to "high".
pub fn responses_reasoning(thinking: &ThinkingRequest) -> Option<Value> {
    if thinking.capability.style != ThinkingStyle::OpenAiReasoningEffort {
        return None;
    }
    let level = thinking.capability.clamp(thinking.effort);
    if level == ThinkingEffort::Off {
        return None;
    }
    let effort = match level {
        ThinkingEffort::Low => "low",
        ThinkingEffort::Medium => "medium",
        ThinkingEffort::High | ThinkingEffort::Max => "high",
        ThinkingEffort::Off => return None,
    };
    Some(json!({"effort": effort}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, supports: Option<bool>, family: Option<&str>) -> ModelSpec {
        ModelSpec {
            id: id.into(),
            display_name: None,
            context_length: None,
            parameter_count_b: None,
            supports_tools: None,
            supports_thinking: supports,
            supports_vision: None,
            family: family.map(str::to_string),
            quantization: None,
            compatibility: None,
        }
    }

    #[test]
    fn detects_families_and_clamps_levels() {
        let glm = detect_thinking(&model("GLM-5.2-mxfp4", None, None)).unwrap();
        assert_eq!(glm.style, ThinkingStyle::GlmThinking);
        assert_eq!(glm.clamp(ThinkingEffort::Medium), ThinkingEffort::High);
        let qwen = detect_thinking(&model("Qwen/Qwen3-8B-GGUF", None, None)).unwrap();
        assert_eq!(qwen.levels, QWEN_LEVELS);
        assert_eq!(qwen.clamp(ThinkingEffort::Max), ThinkingEffort::Medium);
        let claude = detect_thinking(&model("claude-sonnet-4-5", None, None)).unwrap();
        assert_eq!(claude.style, ThinkingStyle::AnthropicBudget);
        assert!(detect_thinking(&model("plain-model", Some(false), None)).is_none());
        assert!(detect_thinking(&model("plain-model", None, None)).is_none());
        assert!(detect_thinking(&model("plain-model", Some(true), Some("glm"))).is_some());
    }

    #[test]
    fn encodes_provider_specific_thinking_fields() {
        let capability = cap(ThinkingStyle::GlmThinking, GLM_LEVELS, ThinkingEffort::High);
        let mut body = Map::new();
        apply_openai_thinking(&mut body, &ThinkingRequest::new(capability, ThinkingEffort::Max));
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "max");

        let claude = cap(ThinkingStyle::AnthropicBudget, OPENAI_FULL, ThinkingEffort::Medium);
        let thinking = ThinkingRequest::new(claude, ThinkingEffort::High);
        assert_eq!(anthropic_thinking(&thinking).unwrap().0["budget_tokens"], 16384);
        assert_eq!(responses_reasoning(&thinking), None);

        let o_series = cap(ThinkingStyle::OpenAiReasoningEffort, O_SERIES_LEVELS, ThinkingEffort::Medium);
        // Max clamps to the family default (medium) for classic o-series.
        let thinking = ThinkingRequest::new(o_series.clone(), ThinkingEffort::Max);
        assert_eq!(responses_reasoning(&thinking).unwrap()["effort"], "medium");
        let thinking = ThinkingRequest::new(o_series, ThinkingEffort::High);
        assert_eq!(responses_reasoning(&thinking).unwrap()["effort"], "high");
    }

    fn cap(style: ThinkingStyle, levels: &[ThinkingEffort], default: ThinkingEffort) -> ThinkingCapability {
        capability(style, levels, default, "Thinking")
    }
}
