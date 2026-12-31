//! Model discovery for the Tauri shell. Ports the local-first `/v1/models`
//! probe and catalog enrichment from `src/modules/engine-bridge/models.ts`.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};
use vibe_protocol::BackendKind;
use vibe_harness::backend::validate_backend_url;

struct Catalog {
    entries: Vec<Value>,
    exact: HashMap<String, usize>,
}

fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let raw = include_str!("../../src/modules/engine-bridge/model-catalog.json");
        let value: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({"models": []}));
        let entries = value
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut exact = HashMap::new();
        for (index, entry) in entries.iter().enumerate() {
            if let Some(id) = entry.get("id").and_then(Value::as_str) {
                exact.insert(id.to_lowercase(), index);
                if let Some(aliases) = entry.get("aliases").and_then(Value::as_array) {
                    for alias in aliases.iter().filter_map(Value::as_str) {
                        exact.insert(alias.to_lowercase(), index);
                    }
                }
            }
        }
        Catalog { entries, exact }
    })
}

fn normalize_model_id(raw: &str) -> String {
    let mut id = raw.trim().to_lowercase();
    if let Some(position) = id.rfind('/') {
        id = id[position + 1..].to_string();
    }
    let strip_ext = Regex::new(r"\.(gguf|safetensors|bin|mlx)$").unwrap();
    id = strip_ext.replace(&id, "").to_string();
    let latest = Regex::new(r":\(latest\)$").unwrap();
    id = latest.replace(&id, "").to_string();
    id = id.replace(':', "-");
    let quant = Regex::new(r"(?i)[-_](?:(?:ud|imatrix)[-_])?(?:iq\d(?:_[a-z0-9]+)*|q\d(?:_[a-z0-9]+)*|f16|bf16|fp16|4bit|8bit)$").unwrap();
    let suffix = Regex::new(r"(?i)-(gguf|mlx|safetensors|instruct|it)$").unwrap();
    let date = Regex::new(r"(?i)-20\d{2}[-_]?\d{2}[-_]?\d{2}$").unwrap();
    loop {
        let previous = id.clone();
        id = quant.replace(&id, "").to_string();
        id = suffix.replace(&id, "").to_string();
        id = date.replace(&id, "").to_string();
        if id == previous {
            break;
        }
    }
    let gemma = Regex::new(r"(?i)^gemma(\d)").unwrap();
    id = gemma.replace(&id, "gemma-$1").to_string();
    let llama = Regex::new(r"(?i)^llama(\d)").unwrap();
    id = llama.replace(&id, "llama-$1").to_string();
    id
}

fn lookup_catalog(model_id: &str) -> Option<&'static Value> {
    let catalog = catalog();
    let lower = model_id.trim().to_lowercase();
    if let Some(index) = catalog.exact.get(&lower) {
        return catalog.entries.get(*index);
    }
    let normalized = normalize_model_id(model_id);
    for (index, entry) in catalog.entries.iter().enumerate() {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            if normalize_model_id(id) == normalized {
                return catalog.entries.get(index);
            }
        }
        if let Some(aliases) = entry.get("aliases").and_then(Value::as_array) {
            if aliases
                .iter()
                .filter_map(Value::as_str)
                .any(|alias| normalize_model_id(alias) == normalized)
            {
                return catalog.entries.get(index);
            }
        }
    }
    None
}

fn is_embedding_model_id(model_id: &str) -> bool {
    let id = model_id.trim().to_lowercase();
    if id.is_empty() {
        return false;
    }
    Regex::new(r"(^|[-_/.])(embed|embedding|embeddings|nomic-embed|text-embed|bge-|e5-|gte-|snowflake-arctic-embed)")
        .map(|regex| regex.is_match(&id))
        .unwrap_or(false)
}

fn int_field(record: &Map<String, Value>, keys: &[&str]) -> Option<i64> {
    for key in keys {
        match record.get(*key) {
            Some(Value::Number(number)) => {
                if let Some(value) = number.as_i64() {
                    if value > 0 {
                        return Some(value);
                    }
                } else if let Some(value) = number.as_f64() {
                    if value.is_finite() && value > 0.0 {
                        return Some(value.trunc() as i64);
                    }
                }
            }
            Some(Value::String(text)) => {
                if let Ok(value) = text.trim().parse::<i64>() {
                    if value > 0 {
                        return Some(value);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn advertised_context_length(item: &Map<String, Value>) -> Option<i64> {
    let direct = int_field(
        item,
        &[
            "native_context_length",
            "nativeContextLength",
            "max_context_length",
            "maxContextLength",
            "context_length",
            "contextLength",
            "max_model_len",
            "maxModelLen",
            "inputTokenLimit",
            "input_token_limit",
        ],
    );
    if direct.is_some() {
        return direct;
    }
    if let Some(Value::Object(meta)) = item.get("metadata") {
        return advertised_context_length(meta);
    }
    None
}

fn bool_field(record: Option<&Map<String, Value>>, keys: &[&str]) -> Option<bool> {
    let record = record?;
    for key in keys {
        if let Some(Value::Bool(value)) = record.get(*key) {
            return Some(*value);
        }
    }
    None
}

fn record_value(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn parse_capabilities(item: &Map<String, Value>) -> (Option<bool>, Option<bool>, Option<bool>) {
    let caps = record_value(item.get("capabilities")).or_else(|| record_value(item.get("capability")));
    let reasoning_block = caps.and_then(|caps| record_value(caps.get("reasoning")));
    let tools = bool_field(Some(item), &["supports_tools", "supportsTools"])
        .or_else(|| bool_field(caps, &["tools", "trained_for_tool_use"]));
    let vision = bool_field(Some(item), &["supports_vision", "supportsVision"])
        .or_else(|| bool_field(caps, &["vision"]));
    let thinking = bool_field(Some(item), &["supports_thinking", "supportsThinking"])
        .or_else(|| bool_field(caps, &["supports_thinking", "supportsThinking", "reasoning", "supports_reasoning"]))
        .or_else(|| reasoning_block.map(|_| true));
    (tools, vision, thinking)
}

fn parse_parameter_count(item: &Map<String, Value>, model_id: &str) -> Option<f64> {
    for key in ["parameter_count_b", "parameterCountB", "parameters_b", "parametersB"] {
        if let Some(number) = item.get(key).and_then(Value::as_f64) {
            if number > 0.0 {
                return Some(number);
            }
        }
        if let Some(text) = item.get(key).and_then(Value::as_str) {
            if let Ok(number) = text.trim().parse::<f64>() {
                if number > 0.0 {
                    return Some(number);
                }
            }
        }
    }
    let regex = Regex::new(r"(?i)(?<![0-9.])([0-9]+(?:\.[0-9]+)?)b(?![a-z0-9])").ok()?;
    regex
        .captures(model_id)
        .and_then(|captures| captures[1].parse::<f64>().ok())
}

fn string_field(item: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(text) = item.get(*key).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                return Some(text.trim().to_string());
            }
        }
    }
    None
}

fn probed_model(item: &Map<String, Value>) -> Option<Value> {
    let id = item
        .get("id")
        .or_else(|| item.get("name"))
        .or_else(|| item.get("model"))
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if id.is_empty() || is_embedding_model_id(&id) {
        return None;
    }
    let catalog = lookup_catalog(&id);
    let (tools, vision, thinking) = parse_capabilities(item);
    let mut context_length = advertised_context_length(item);
    let mut context_from_catalog = false;
    let mut parameter_count_b = parse_parameter_count(item, &id);
    let mut supports_tools = tools;
    let mut supports_vision = vision;
    let mut supports_thinking = thinking;
    let mut family = string_field(item, &["family", "architecture"]);
    let mut quantization = string_field(item, &["quantization", "quantization_level", "quant"]);
    let runtime = string_field(item, &["runtime", "owned_by", "provider"]);
    let loaded = item
        .get("loaded")
        .and_then(Value::as_bool)
        .or_else(|| {
            item.get("status")
                .and_then(Value::as_object)
                .and_then(|status| status.get("value"))
                .and_then(Value::as_str)
                .map(|value| matches!(value.trim().to_lowercase().as_str(), "loaded" | "ready" | "idle"))
        });

    if let Some(catalog) = catalog {
        if context_length.is_none() {
            if let Some(value) = catalog.get("contextLength").and_then(Value::as_i64) {
                if value > 0 {
                    context_length = Some(value);
                    context_from_catalog = true;
                }
            }
        }
        if parameter_count_b.is_none() {
            parameter_count_b = catalog.get("parameterCountB").and_then(Value::as_f64);
        }
        if supports_tools.is_none() {
            supports_tools = catalog.get("supportsTools").and_then(Value::as_bool);
        }
        if supports_thinking.is_none() {
            let has_reasoning = catalog.get("reasoning").map(|value| !value.is_null()).unwrap_or(false);
            supports_thinking = catalog
                .get("supportsThinking")
                .and_then(Value::as_bool)
                .or(if has_reasoning { Some(true) } else { None });
        }
        if supports_vision.is_none() {
            supports_vision = catalog.get("supportsVision").and_then(Value::as_bool);
        }
        if family.is_none() {
            family = catalog.get("family").and_then(Value::as_str).map(str::to_string);
        }
        if quantization.is_none() {
            quantization = catalog.get("quantization").and_then(Value::as_str).map(str::to_string);
        }
    }

    let mut profile = catalog.cloned().unwrap_or_else(|| json!({}));
    if let Some(map) = profile.as_object_mut() {
        if let Some(value) = context_length {
            map.insert("contextLength".into(), json!(value));
        }
        if let Some(value) = parameter_count_b {
            map.insert("parameterCountB".into(), json!(value));
        }
        if let Some(value) = supports_tools {
            map.insert("supportsTools".into(), json!(value));
        }
        if let Some(value) = supports_thinking {
            map.insert("supportsThinking".into(), json!(value));
        }
        if let Some(value) = supports_vision {
            map.insert("supportsVision".into(), json!(value));
        }
        if let Some(value) = family.as_ref() {
            map.insert("family".into(), json!(value));
        }
        if let Some(value) = quantization.as_ref() {
            map.insert("quantization".into(), json!(value));
        }
        if let Some(value) = runtime.as_ref() {
            map.insert("runtime".into(), json!(value));
        }
        if let Some(value) = loaded {
            map.insert("loaded".into(), json!(value));
        }
    }
    let has_profile = profile.as_object().map(|map| !map.is_empty()).unwrap_or(false);

    let mut model = Map::new();
    model.insert("id".into(), json!(id));
    model.insert("displayName".into(), json!(id));
    if let Some(value) = context_length {
        model.insert("contextLength".into(), json!(value));
    }
    if context_from_catalog {
        model.insert("contextFromCatalog".into(), json!(true));
    }
    if let Some(value) = parameter_count_b {
        model.insert("parameterCountB".into(), json!(value));
    }
    if let Some(value) = supports_tools {
        model.insert("supportsTools".into(), json!(value));
    }
    if let Some(value) = supports_thinking {
        model.insert("supportsThinking".into(), json!(value));
    }
    if let Some(value) = supports_vision {
        model.insert("supportsVision".into(), json!(value));
    }
    if let Some(value) = family {
        model.insert("family".into(), json!(value));
    }
    if let Some(value) = quantization {
        model.insert("quantization".into(), json!(value));
    }
    if let Some(value) = runtime {
        model.insert("runtime".into(), json!(value));
    }
    if let Some(value) = loaded {
        model.insert("loaded".into(), json!(value));
    }
    if has_profile {
        model.insert("profile".into(), profile);
    }
    Some(Value::Object(model))
}

fn parse_models_payload(payload: &Value) -> Vec<Value> {
    let items: Vec<&Value> = match payload {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) => {
            if let Some(Value::Array(items)) = map.get("data") {
                items.iter().collect()
            } else if let Some(Value::Array(items)) = map.get("models") {
                items.iter().collect()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        if let Some(model) = item.as_object().and_then(probed_model) {
            out.push(model);
        }
    }
    out
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn failed_probe(base_url: String, started: Instant, error: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "baseURL": base_url,
        "models": [],
        "latencyMs": started.elapsed().as_millis() as u64,
        "probedAt": now_ms(),
        "error": error.into()
    })
}

/// Probe a backend's `/models` endpoint. `kind` selects the named cloud host
/// policy; local kinds use loopback/LAN validation.
pub async fn probe_models(
    client: &reqwest::Client,
    raw_base_url: &str,
    kind: Option<BackendKind>,
    api_key: Option<&str>,
) -> Value {
    let started = Instant::now();
    let raw = raw_base_url.trim();
    if raw.is_empty() || raw.len() > 400 {
        return failed_probe(String::new(), started, "Base URL must be an http(s) URL");
    }
    let base_url = match validate_backend_url(raw, kind) {
        Ok(url) => url,
        Err(reason) => return failed_probe(raw.to_string(), started, reason),
    };
    let endpoint = format!("{}/models", base_url.trim_end_matches('/'));
    let mut request = client
        .get(&endpoint)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(12));
    if let Some(key) = api_key.map(str::trim).filter(|key| !key.is_empty()) {
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => return failed_probe(base_url, started, format!("Could not reach the backend: {error}")),
    };
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let clipped: String = body.chars().take(400).collect();
        return failed_probe(
            base_url,
            started,
            if clipped.trim().is_empty() {
                format!("Backend answered HTTP {}", status.as_u16())
            } else {
                format!("HTTP {}: {}", status.as_u16(), clipped.trim())
            },
        );
    }
    let payload: Value = match serde_json::from_str(&body) {
        Ok(value) => value,
        Err(_) => return failed_probe(base_url, started, "Backend returned invalid JSON for /models"),
    };
    let models = parse_models_payload(&payload);
    if models.is_empty() {
        if let Some(kind) = kind {
            if matches!(kind, BackendKind::Anthropic | BackendKind::Google) {
                if let Ok(native) = probe_native_models(client, &base_url, kind, api_key).await {
                    if !native.is_empty() {
                        return json!({
                            "ok": true,
                            "baseURL": base_url,
                            "models": native,
                            "latencyMs": started.elapsed().as_millis() as u64,
                            "probedAt": now_ms()
                        });
                    }
                }
            }
        }
    }
    json!({
        "ok": true,
        "baseURL": base_url,
        "models": models,
        "latencyMs": started.elapsed().as_millis() as u64,
        "probedAt": now_ms()
    })
}

/// Provider-native model listing used when the OpenAI-compatible `/models`
/// endpoint does not exist (Anthropic, Gemini) or answers a different shape.
async fn probe_native_models(
    client: &reqwest::Client,
    base_url: &str,
    kind: BackendKind,
    api_key: Option<&str>,
) -> Result<Vec<Value>, String> {
    let key = api_key.map(str::trim).filter(|key| !key.is_empty());
    let (url, headers): (String, Vec<(String, String)>) = match kind {
        BackendKind::Anthropic => {
            let mut headers = vec![("anthropic-version".to_string(), "2023-06-01".to_string())];
            if let Some(key) = key {
                headers.push(("x-api-key".into(), key.to_string()));
            }
            (
                format!("{}/models?limit=100", base_url.trim_end_matches('/')),
                headers,
            )
        }
        BackendKind::Google => {
            let native = base_url.trim_end_matches('/').trim_end_matches("/openai");
            let mut headers = Vec::new();
            if let Some(key) = key {
                headers.push(("x-goog-api-key".into(), key.to_string()));
            }
            (format!("{native}/v1beta/models"), headers)
        }
        _ => return Ok(Vec::new()),
    };
    let mut request = client
        .get(&url)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(12));
    for (header, value) in headers {
        request = request.header(header, value);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("Could not reach the backend: {error}"))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let clipped: String = body.chars().take(400).collect();
        return Err(if clipped.trim().is_empty() {
            format!("Backend answered HTTP {}", status.as_u16())
        } else {
            format!("HTTP {}: {}", status.as_u16(), clipped.trim())
        });
    }
    let payload: Value = serde_json::from_str(&body)
        .map_err(|_| "Backend returned invalid JSON for /models".to_string())?;
    let models = match kind {
        BackendKind::Anthropic => payload
            .get("data")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let id = item.get("id").and_then(Value::as_str)?.trim().to_string();
                        if id.is_empty() {
                            return None;
                        }
                        Some(json!({
                            "id": id,
                            "displayName": item.get("display_name").and_then(Value::as_str).unwrap_or(&id),
                            "supportsTools": true
                        }))
                    })
                    .collect::<Vec<Value>>()
            })
            .unwrap_or_default(),
        BackendKind::Google => payload
            .get("models")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let raw = item.get("name").and_then(Value::as_str)?.trim().to_string();
                        let id = raw.strip_prefix("models/").unwrap_or(&raw).to_string();
                        if id.is_empty() {
                            return None;
                        }
                        Some(json!({
                            "id": id,
                            "displayName": item.get("displayName").and_then(Value::as_str).unwrap_or(&id),
                            "supportsTools": true,
                            "contextLength": item.get("inputTokenLimit").and_then(Value::as_i64)
                        }))
                    })
                    .collect::<Vec<Value>>()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_lookup_normalizes_quant_and_provider_prefixes() {
        let entry = lookup_catalog("Qwen/Qwen3-8B-GGUF:Q4_K_M");
        assert!(entry.is_some());
        let entry = lookup_catalog("openai/gpt-oss-20b");
        assert!(entry.is_some());
    }

    #[test]
    fn parses_openai_models_payload_and_skips_embeddings() {
        let payload = json!({"data": [
            {"id": "Qwen/Qwen3-8B", "context_length": 32768, "supports_tools": true, "loaded": true},
            {"id": "nomic-embed-text"}
        ]});
        let models = parse_models_payload(&payload);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "Qwen/Qwen3-8B");
        assert_eq!(models[0]["contextLength"], 32768);
        assert_eq!(models[0]["loaded"], true);
    }
}
