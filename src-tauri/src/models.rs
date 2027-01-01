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

/// The context window a model is actually served with. `context_length` is
/// the runtime truth (what the backend loaded the model with — Unsloth Studio
/// reports `context_length: 500000` next to `native_context_length: 1048576`,
/// the GGUF *trained* maximum, and VibeCode3 used to display the 1M lie);
/// `max_context_length` / `native_context_length` are ceilings, only used when
/// no runtime value is present.
fn advertised_context_length(item: &Map<String, Value>) -> Option<i64> {
    let direct = int_field(
        item,
        &[
            "context_length",
            "contextLength",
            "max_context_length",
            "maxContextLength",
            "native_context_length",
            "nativeContextLength",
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
    // The Rust `regex` crate has no look-behind/look-ahead; the clippy error
    // revealed the Swift's pattern silently never matched here. This equivalent
    // captures the same `Nb` / `N.Nb` parameter-count token with explicit
    // boundary checks instead of look-around assertions.
    let bytes = model_id.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let ch = bytes[index];
        if (ch == b'b' || ch == b'B') && index > 0 {
            // Walk back over the number: digits and at most one dot.
            let mut back = index;
            let mut dots = 0;
            while back > 0 {
                let prev = bytes[back - 1];
                if prev.is_ascii_digit() {
                    back -= 1;
                } else if prev == b'.' && dots == 0 {
                    dots += 1;
                    back -= 1;
                } else {
                    break;
                }
            }
            // The character before the number must not be a digit or a dot
            // (prevents matching `3.8b` inside `x3.8b`).
            let boundary_ok = back == 0
                || !(bytes[back - 1].is_ascii_digit() || bytes[back - 1] == b'.');
            // The character after 'b' must not be alphanumeric (prevents
            // matching the `b` in `bf16`).
            let after_ok = index + 1 >= bytes.len() || !bytes[index + 1].is_ascii_alphanumeric();
            if boundary_ok && after_ok && back < index {
                let number = &model_id[back..index];
                if let Ok(value) = number.parse::<f64>() {
                    return Some(value);
                }
            }
        }
        index += 1;
    }
    None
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

/// Read a provider's loaded/resident hint without inventing one when it is
/// absent (TS `loadedFlagFromItem`): `loaded` bool, `status.value`, `state`
/// string, then `loaded_instances` presence.
fn loaded_flag_from_item(item: &Map<String, Value>) -> Option<bool> {
    if let Some(Value::Bool(loaded)) = item.get("loaded") {
        return Some(*loaded);
    }
    if let Some(Value::Object(status)) = item.get("status") {
        if let Some(Value::String(value)) = status.get("value") {
            match value.trim().to_lowercase().as_str() {
                "loaded" => return Some(true),
                "unloaded" | "not-loaded" | "not loaded" => return Some(false),
                _ => {}
            }
        }
    }
    if let Some(Value::String(state)) = item.get("state") {
        match state.trim().to_lowercase().as_str() {
            "loaded" | "ready" => return Some(true),
            "unloaded" | "not-loaded" | "not loaded" => return Some(false),
            _ => {}
        }
    }
    if let Some(Value::Array(instances)) = item.get("loaded_instances") {
        return Some(!instances.is_empty());
    }
    None
}

/// Parse a human parameter label ("8.0B", "26B-A4B", "671B", "500M") into
/// billions (TS `parseParameterCountB`).
fn parse_parameter_count_b(value: &Value) -> Option<f64> {
    if let Some(number) = value.as_f64() {
        return if number.is_finite() && number > 0.0 {
            Some(number)
        } else {
            None
        };
    }
    let text = value.as_str()?;
    let regex = Regex::new(r"(?i)([0-9]+(?:\.[0-9]+)?)\s*([BM])").ok()?;
    let captures = regex.captures(text)?;
    let number: f64 = captures[1].parse().ok()?;
    if !number.is_finite() || number <= 0.0 {
        return None;
    }
    // TS: Number((n / 1000).toFixed(3)) — millions scaled to billions,
    // rounded to the same 3 decimals.
    if captures[2].eq_ignore_ascii_case("M") {
        Some(number.round() / 1000.0)
    } else {
        Some(number)
    }
}

/// Quantization labels arrive as strings or `{name}` objects (TS `quantizationLabel`).
fn quantization_label(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.trim().to_string()),
        Some(Value::Object(object)) => string_field(object, &["name"]),
        _ => None,
    }
}

fn finalize_probed_model(object: &mut Map<String, Value>) {
    let id = object.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let catalog = lookup_catalog(&id);
    let mut context_length = object.get("contextLength").and_then(Value::as_i64);
    let mut context_from_catalog = object
        .get("contextFromCatalog")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut parameter_count_b = object.get("parameterCountB").and_then(Value::as_f64);
    let mut supports_tools = object.get("supportsTools").and_then(Value::as_bool);
    let mut supports_thinking = object.get("supportsThinking").and_then(Value::as_bool);
    let mut supports_vision = object.get("supportsVision").and_then(Value::as_bool);
    let mut family = object.get("family").and_then(Value::as_str).map(str::to_string);
    let mut quantization = object.get("quantization").and_then(Value::as_str).map(str::to_string);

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

    // The merged models.dev-style profile: catalog ⊕ advertised (runtime
    // patch) ⊕ resolved fields — never exposing undefined catalog fields.
    let mut profile = catalog.cloned().unwrap_or_else(|| json!({}));
    if let Some(map) = profile.as_object_mut() {
        if let Some(Value::Object(advertised)) = object.get("profile") {
            for (key, value) in advertised {
                if !value.is_null() {
                    map.insert(key.clone(), value.clone());
                }
            }
        }
        for (key, value) in [
            ("contextLength", context_length.map(|value| json!(value))),
            ("parameterCountB", parameter_count_b.map(|value| json!(value))),
            ("supportsTools", supports_tools.map(|value| json!(value))),
            ("supportsThinking", supports_thinking.map(|value| json!(value))),
            ("supportsVision", supports_vision.map(|value| json!(value))),
            ("family", family.clone().map(|value| json!(value))),
            ("quantization", quantization.clone().map(|value| json!(value))),
            (
                "runtime",
                object.get("runtime").filter(|value| !value.is_null()).cloned(),
            ),
            (
                "loaded",
                object.get("loaded").filter(|value| !value.is_null()).cloned(),
            ),
        ] {
            if let Some(value) = value {
                map.insert(key.into(), value);
            }
        }
    }
    let has_profile = profile.as_object().map(|map| !map.is_empty()).unwrap_or(false);

    let write = |object: &mut Map<String, Value>, key: &str, value: Option<Value>| {
        match value {
            Some(value) => {
                object.insert(key.into(), value);
            }
            None => {
                object.remove(key);
            }
        }
    };
    write(object, "contextLength", context_length.map(|value| json!(value)));
    write(object, "parameterCountB", parameter_count_b.map(|value| json!(value)));
    write(object, "supportsTools", supports_tools.map(|value| json!(value)));
    write(object, "supportsThinking", supports_thinking.map(|value| json!(value)));
    write(object, "supportsVision", supports_vision.map(|value| json!(value)));
    write(object, "family", family.map(|value| json!(value)));
    write(object, "quantization", quantization.map(|value| json!(value)));
    if context_from_catalog {
        object.insert("contextFromCatalog".into(), json!(true));
    } else {
        object.remove("contextFromCatalog");
    }
    if has_profile {
        object.insert("profile".into(), profile);
    } else {
        object.remove("profile");
    }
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
    let (tools, vision, thinking) = parse_capabilities(item);
    let mut model = Map::new();
    model.insert("id".into(), json!(id.clone()));
    model.insert("displayName".into(), json!(id));
    if let Some(value) = advertised_context_length(item) {
        model.insert("contextLength".into(), json!(value));
    }
    if let Some(value) = parse_parameter_count(item, &id) {
        model.insert("parameterCountB".into(), json!(value));
    }
    if let Some(value) = tools {
        model.insert("supportsTools".into(), json!(value));
    }
    if let Some(value) = thinking {
        model.insert("supportsThinking".into(), json!(value));
    }
    if let Some(value) = vision {
        model.insert("supportsVision".into(), json!(value));
    }
    if let Some(value) = string_field(item, &["family", "architecture"]) {
        model.insert("family".into(), json!(value));
    }
    if let Some(value) = string_field(item, &["quantization", "quantization_level", "quant"]) {
        model.insert("quantization".into(), json!(value));
    }
    if let Some(value) = string_field(item, &["runtime", "owned_by", "provider"]) {
        model.insert("runtime".into(), json!(value));
    }
    if let Some(value) = loaded_flag_from_item(item) {
        model.insert("loaded".into(), json!(value));
    }
    finalize_probed_model(&mut model);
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

// ───────────────────── kind-specific enrichment (TS models.ts) ─────────────────────
//
// Ported from `parseLmStudioV0/V1Models`, `parseOllamaTags/Show/Ps`,
// `enrichLmStudio`/`enrichOllama`/`enrichVllm` in
// `src/modules/engine-bridge/models.ts`: which native endpoints each kind
// answers, how patches merge over the generic `/v1/models` inventory, and
// what wins (runtime values over catalog defaults).

/// TS `nativeRoot`: the server root under `/v1` (native APIs live beside it).
fn native_root(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.len() >= 3 && trimmed[trimmed.len() - 3..].eq_ignore_ascii_case("/v1") {
        trimmed[..trimmed.len() - 3].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Merge a native patch over a model (TS `mergeModel`): a runtime context
/// length displaces any catalog fallback, and defined patch fields win.
fn merge_model_patch(target: &mut Value, patch: &Map<String, Value>) {
    let Some(object) = target.as_object_mut() else { return };
    if patch.get("contextLength").is_some_and(|value| !value.is_null()) {
        object.remove("contextFromCatalog");
    }
    for (key, value) in patch {
        if !value.is_null() {
            object.insert(key.clone(), value.clone());
        }
    }
}

/// TS `upsertModel`: merge into the lowercase-id match or create the model.
fn upsert_model(models: &mut Vec<Value>, by_id: &mut HashMap<String, usize>, id: &str, patch: Map<String, Value>) {
    let key = id.to_lowercase();
    if let Some(index) = by_id.get(&key).copied() {
        merge_model_patch(&mut models[index], &patch);
        return;
    }
    let mut model = Map::new();
    model.insert("id".into(), json!(id));
    model.insert("displayName".into(), json!(id));
    let mut value = Value::Object(model);
    merge_model_patch(&mut value, &patch);
    by_id.insert(key, models.len());
    models.push(value);
}

fn index_models(models: &[Value]) -> HashMap<String, usize> {
    models
        .iter()
        .enumerate()
        .filter_map(|(index, model)| {
            model
                .get("id")
                .and_then(Value::as_str)
                .map(|id| (id.to_lowercase(), index))
        })
        .collect()
}

/// TS `applyCatalogDefaults` + the sort every enriched list ends with.
fn finalize_and_sort(models: &mut Vec<Value>) {
    for model in models.iter_mut() {
        if let Some(object) = model.as_object_mut() {
            finalize_probed_model(object);
        }
    }
    models.sort_by(|a, b| {
        let a_id = a.get("id").and_then(Value::as_str).unwrap_or_default();
        let b_id = b.get("id").and_then(Value::as_str).unwrap_or_default();
        a_id.to_lowercase()
            .cmp(&b_id.to_lowercase())
            .then_with(|| a_id.cmp(b_id))
    });
}

/// TS `advertisedReasoningProfile`: map a server's effort-level list onto the
/// catalog ladder; a bare on/off presence flag is not a ladder.
fn advertised_reasoning_profile(levels: Option<&Value>, default_level: Option<&Value>, always_on: Option<&Value>) -> Option<Value> {
    let aliases = |raw: &str| -> Option<&'static str> {
        match raw.trim().to_lowercase().as_str() {
            "none" | "off" | "disabled" => Some("off"),
            "minimal" | "lowest" | "low" => Some("low"),
            "medium" | "med" => Some("medium"),
            "high" | "highest" => Some("high"),
            "xhigh" | "max" => Some("max"),
            _ => None,
        }
    };
    let raw_levels = levels.and_then(Value::as_array).map(|list| {
        list.iter()
            .filter_map(Value::as_str)
            .filter_map(|raw| aliases(raw))
            .collect::<Vec<&'static str>>()
    });
    let mut mapped: Vec<&'static str> = raw_levels.unwrap_or_default();
    if !mapped.iter().any(|level| *level != "off") {
        return None;
    }
    if always_on == Some(&Value::Bool(false)) {
        mapped.push("off");
    }
    let ladder = ["off", "low", "medium", "high", "max"];
    let levels: Vec<&str> = ladder
        .iter()
        .copied()
        .filter(|level| mapped.contains(level))
        .collect();
    let default_level = default_level
        .and_then(Value::as_str)
        .and_then(aliases)
        .filter(|level| levels.contains(level))
        .or_else(|| {
            if levels.contains(&"medium") {
                Some("medium")
            } else if levels.contains(&"high") {
                Some("high")
            } else {
                levels.iter().find(|level| **level != "off").copied().or(levels.first().copied())
            }
        })?;
    Some(json!({
        "toggle": levels.contains(&"off"),
        "levels": levels,
        "defaultLevel": default_level
    }))
}

/// LM Studio `/api/v1/models` — rich capability/context/parameter metadata
/// (TS `parseLmStudioV1Models`). Embedding-type entries are skipped.
fn parse_lm_studio_v1_models(json: &Value) -> Vec<(String, Map<String, Value>)> {
    let Some(list) = json.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in list {
        let Some(item) = entry.as_object() else { continue };
        let Some(id) = string_field(item, &["key", "id"]) else { continue };
        let entry_type = item.get("type").and_then(Value::as_str).unwrap_or_default().to_lowercase();
        if !entry_type.is_empty() && entry_type != "llm" && entry_type != "vlm" {
            continue;
        }
        let mut patch = Map::new();
        if let Some(display_name) = string_field(item, &["display_name", "displayName", "name"]) {
            if display_name != id {
                patch.insert("displayName".into(), json!(display_name));
            }
        }
        let params = item
            .get("params_string")
            .filter(|value| !value.is_null())
            .or_else(|| item.get("paramsString"))
            .and_then(parse_parameter_count_b);
        let max_context = int_field(item, &["max_context_length", "maxContextLength"]);
        if let Some(Value::Array(instances)) = item.get("loaded_instances") {
            patch.insert("loaded".into(), json!(!instances.is_empty()));
            let loaded_context = instances.first().and_then(Value::as_object).and_then(|loaded| {
                loaded
                    .get("config")
                    .and_then(Value::as_object)
                    .and_then(|config| int_field(config, &["context_length", "contextLength"]))
            });
            if let Some(context) = loaded_context.or(max_context) {
                patch.insert("contextLength".into(), json!(context));
            }
        } else if let Some(context) = max_context {
            patch.insert("contextLength".into(), json!(context));
        }
        if let Some(params) = params {
            patch.insert("parameterCountB".into(), json!(params));
        }
        if let Some(caps) = item.get("capabilities").and_then(Value::as_object) {
            if let Some(Value::Bool(trained)) = caps.get("trained_for_tool_use") {
                patch.insert("supportsTools".into(), json!(trained));
            } else if let Some(Value::Bool(tools)) = caps.get("tools") {
                patch.insert("supportsTools".into(), json!(tools));
            }
            if let Some(Value::Bool(vision)) = caps.get("vision") {
                patch.insert("supportsVision".into(), json!(vision));
            }
            match caps.get("reasoning") {
                Some(Value::Bool(reasoning)) => {
                    patch.insert("supportsThinking".into(), json!(reasoning));
                }
                Some(Value::Object(_)) => {
                    patch.insert("supportsThinking".into(), json!(true));
                }
                _ => {}
            }
            if patch.get("supportsThinking") != Some(&Value::Bool(false)) {
                if let Some(reasoning) = advertised_reasoning_profile(
                    caps.get("reasoning_effort_levels"),
                    caps.get("reasoning_effort_default"),
                    caps.get("reasoning_always_on"),
                ) {
                    patch.insert("supportsThinking".into(), json!(true));
                    let mut profile = patch
                        .get("profile")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    profile.insert("supportsThinking".into(), json!(true));
                    profile.insert("reasoning".into(), reasoning);
                    patch.insert("profile".into(), Value::Object(profile));
                }
            }
        }
        if let Some(quantization) = quantization_label(item.get("quantization")) {
            patch.insert("quantization".into(), json!(quantization));
        }
        if let Some(family) = string_field(item, &["architecture", "arch"]) {
            patch.insert("family".into(), json!(family));
        }
        out.push((id, patch));
    }
    out
}

/// LM Studio old `/api/v0/models` — context/quantization/architecture
/// metadata and a loaded-state string (TS `parseLmStudioV0Models`).
fn parse_lm_studio_v0_models(json: &Value) -> Vec<(String, Map<String, Value>)> {
    let Some(list) = json.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in list {
        let Some(item) = entry.as_object() else { continue };
        let Some(id) = string_field(item, &["id", "key"]) else { continue };
        let entry_type = item.get("type").and_then(Value::as_str).unwrap_or_default().to_lowercase();
        if !entry_type.is_empty() && entry_type != "llm" && entry_type != "vlm" {
            continue;
        }
        let mut patch = Map::new();
        if let Some(Value::String(state)) = item.get("state") {
            match state.trim().to_lowercase().as_str() {
                "loaded" | "ready" => {
                    patch.insert("loaded".into(), json!(true));
                }
                "not-loaded" | "unloaded" | "not loaded" => {
                    patch.insert("loaded".into(), json!(false));
                }
                _ => {}
            }
        }
        if let Some(context) = int_field(item, &["max_context_length", "maxContextLength"]) {
            patch.insert("contextLength".into(), json!(context));
        }
        if let Some(quantization) = quantization_label(item.get("quantization")) {
            patch.insert("quantization".into(), json!(quantization));
        }
        if let Some(family) = string_field(item, &["arch", "architecture"]) {
            patch.insert("family".into(), json!(family));
        }
        out.push((id, patch));
    }
    out
}

/// Ollama `/api/tags` — installed models and their details
/// (TS `parseOllamaTags`).
fn parse_ollama_tags(json: &Value) -> Vec<(String, Map<String, Value>)> {
    let Some(list) = json.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in list {
        let Some(item) = entry.as_object() else { continue };
        let Some(id) = string_field(item, &["name", "model"]) else { continue };
        let mut patch = Map::new();
        if let Some(details) = item.get("details").and_then(Value::as_object) {
            if let Some(params) = details.get("parameter_size").and_then(parse_parameter_count_b) {
                patch.insert("parameterCountB".into(), json!(params));
            }
            if let Some(quantization) = string_field(details, &["quantization_level"]) {
                patch.insert("quantization".into(), json!(quantization));
            }
            if let Some(family) = string_field(details, &["family"]) {
                patch.insert("family".into(), json!(family));
            }
        }
        out.push((id, patch));
    }
    out
}

/// Ollama `/api/ps` — model names currently resident in memory, with the
/// *runtime* context each was loaded with (TS `parseOllamaPs`). The runtime
/// value is the truth about what the model is served with; `/api/show`'s
/// `model_info.*.context_length` is the trained maximum and can be far
/// larger (e.g. 1048576 trained vs. a smaller loaded `num_ctx`).
fn parse_ollama_ps(json: &Value) -> Vec<(String, Option<i64>)> {
    let Some(list) = json.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|entry| entry.as_object())
        .filter_map(|item| {
            let name = string_field(item, &["name", "model"])?;
            let runtime_context = int_field(item, &["context_length", "contextLength"]);
            Some((name, runtime_context))
        })
        .collect()
}

/// Ollama `/api/show` — context window and native capabilities (tools,
/// vision, thinking) (TS `parseOllamaShow`). `model_info` contributes the
/// largest `*.context_length` value found.
fn parse_ollama_show(json: &Value) -> Map<String, Value> {
    let mut patch = Map::new();
    let Some(item) = json.as_object() else { return patch };
    if let Some(capabilities) = item.get("capabilities").and_then(Value::as_array) {
        let caps: Vec<String> = capabilities
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_lowercase)
            .collect();
        if !caps.is_empty() {
            patch.insert("supportsTools".into(), json!(caps.iter().any(|cap| cap == "tools")));
            patch.insert("supportsVision".into(), json!(caps.iter().any(|cap| cap == "vision")));
            patch.insert("supportsThinking".into(), json!(caps.iter().any(|cap| cap == "thinking")));
        }
    }
    if let Some(info) = item.get("model_info").and_then(Value::as_object) {
        let regex = Regex::new(r"(?i)(^|\.)context_length$").unwrap();
        let context = info
            .iter()
            .filter(|(key, _)| regex.is_match(key))
            .filter_map(|(_, value)| value.as_f64())
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| value.trunc() as i64)
            .max();
        if let Some(context) = context {
            patch.insert("contextLength".into(), json!(context));
        }
    }
    if let Some(details) = item.get("details").and_then(Value::as_object) {
        if let Some(params) = details.get("parameter_size").and_then(parse_parameter_count_b) {
            patch.insert("parameterCountB".into(), json!(params));
        }
        if let Some(quantization) = string_field(details, &["quantization_level"]) {
            patch.insert("quantization".into(), json!(quantization));
        }
        if let Some(family) = string_field(details, &["family"]) {
            patch.insert("family".into(), json!(family));
        }
    }
    patch
}

/// Ollama marks chat models with the `completion` capability; models without
/// it are embedding-only and get dropped (TS `ollamaEmbeddingOnly`).
fn ollama_embedding_only(json: &Value) -> bool {
    let Some(caps) = json.get("capabilities").and_then(Value::as_array) else {
        return false;
    };
    if caps.is_empty() {
        return false;
    }
    !caps
        .iter()
        .filter_map(Value::as_str)
        .any(|cap| cap.trim().to_lowercase() == "completion")
}

fn probe_headers(api_key: Option<&str>) -> Vec<(String, String)> {
    let mut headers = vec![("accept".to_string(), "application/json".to_string())];
    if let Some(key) = api_key.map(str::trim).filter(|key| !key.is_empty()) {
        headers.push(("authorization".to_string(), format!("Bearer {key}")));
    }
    headers
}

/// TS `fetchJson`: a failed request, non-2xx answer or invalid JSON all read
/// as "no data" — a missing native endpoint never fails the probe.
async fn fetch_json_value(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    timeout: Duration,
) -> Option<Value> {
    let mut request = client.get(url).timeout(timeout);
    for (key, value) in headers {
        request = request.header(key, value);
    }
    let response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().await.ok()
}

/// POST variant for Ollama `/api/show` (TS passes the same accept/auth
/// headers plus the JSON content type).
async fn post_json_value(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    timeout: Duration,
    body: &Value,
) -> Option<Value> {
    let mut request = client.post(url).timeout(timeout);
    for (key, value) in headers {
        request = request.header(key, value);
    }
    let response = request
        .header("content-type", "application/json")
        .json(body)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().await.ok()
}

/// TS `fetchOk`: a small health check that only needs a 2xx answer.
async fn fetch_ok(client: &reqwest::Client, url: &str, headers: &[(String, String)], timeout: Duration) -> bool {
    let mut request = client.get(url).timeout(timeout);
    for (key, value) in headers {
        request = request.header(key, value);
    }
    request
        .send()
        .await
        .map(|response| response.status().is_success())
        .unwrap_or(false)
}

/// TS `enrichLmStudio`: the native `/api/v1/models` shape first, the old
/// `/api/v0/models` shape as fallback, merged over the OpenAI inventory.
async fn enrich_lm_studio(
    client: &reqwest::Client,
    base_url: &str,
    mut models: Vec<Value>,
    api_key: Option<&str>,
) -> Vec<Value> {
    let root = native_root(base_url);
    let timeout = Duration::from_millis(4_000);
    let headers = probe_headers(api_key);
    let mut by_id = index_models(&models);
    let mut entries: Vec<(String, Map<String, Value>)> = Vec::new();
    if let Some(v1) = fetch_json_value(client, &format!("{root}/api/v1/models"), &headers, timeout).await {
        entries = parse_lm_studio_v1_models(&v1);
    } else if let Some(v0) = fetch_json_value(client, &format!("{root}/api/v0/models"), &headers, timeout).await {
        entries = parse_lm_studio_v0_models(&v0);
    }
    for (id, patch) in entries {
        upsert_model(&mut models, &mut by_id, &id, patch);
    }
    finalize_and_sort(&mut models);
    models
}

/// One `/api/show` worker: TS drains a shared queue with four concurrent
/// workers so 32 shows are bounded, not serialized.
async fn ollama_show_worker(
    client: &reqwest::Client,
    root: &str,
    headers: &[(String, String)],
    timeout: Duration,
    queue: &std::sync::Mutex<std::collections::VecDeque<String>>,
    results: &std::sync::Mutex<Vec<(String, Option<Value>)>>,
) {
    loop {
        let next = queue.lock().ok().and_then(|mut queue| queue.pop_front());
        let Some(id) = next else { return };
        let body = json!({"model": id, "name": id});
        let value = post_json_value(client, &format!("{root}/api/show"), headers, timeout, &body).await;
        if let Ok(mut results) = results.lock() {
            results.push((id, value));
        }
    }
}

/// TS `enrichOllama`: `/api/tags` upserts installed models, `/api/ps`
/// overwrites the loaded flag for every model, and `/api/show` (bounded to
/// the first 32 tagged, four concurrent) fills context + capabilities.
/// Embedding-only models are dropped; a failed show never fails the probe.
async fn enrich_ollama(
    client: &reqwest::Client,
    base_url: &str,
    mut models: Vec<Value>,
    api_key: Option<&str>,
) -> Vec<Value> {
    let root = native_root(base_url);
    let timeout = Duration::from_millis(4_000);
    let headers = probe_headers(api_key);
    let Some(tags) = fetch_json_value(client, &format!("{root}/api/tags"), &headers, timeout).await else {
        return models;
    };
    let mut by_id = index_models(&models);
    let tagged = parse_ollama_tags(&tags);
    for (id, patch) in &tagged {
        upsert_model(&mut models, &mut by_id, id, patch.clone());
    }
    // Runtime context per loaded model from `/api/ps` — applied after the
    // `/api/show` merge below so the loaded `num_ctx` wins over the trained
    // maximum.
    let mut runtime_contexts: std::collections::HashMap<String, i64> =
        std::collections::HashMap::new();
    if let Some(ps) = fetch_json_value(client, &format!("{root}/api/ps"), &headers, timeout).await {
        let parsed_ps = parse_ollama_ps(&ps);
        let running: std::collections::HashSet<String> = parsed_ps
            .iter()
            .map(|(id, _)| id.to_lowercase())
            .collect();
        runtime_contexts.extend(
            parsed_ps
                .iter()
                .filter_map(|(id, context)| context.map(|value| (id.to_lowercase(), value))),
        );
        for model in models.iter_mut() {
            if let Some(object) = model.as_object_mut() {
                let id = object.get("id").and_then(Value::as_str).unwrap_or_default().to_lowercase();
                object.insert("loaded".into(), json!(running.contains(&id)));
            }
        }
    }
    let queue = std::sync::Mutex::new(
        tagged
            .iter()
            .take(32)
            .map(|(id, _)| id.clone())
            .collect::<std::collections::VecDeque<String>>(),
    );
    let results = std::sync::Mutex::new(Vec::new());
    let _ = tokio::join!(
        ollama_show_worker(client, &root, &headers, timeout, &queue, &results),
        ollama_show_worker(client, &root, &headers, timeout, &queue, &results),
        ollama_show_worker(client, &root, &headers, timeout, &queue, &results),
        ollama_show_worker(client, &root, &headers, timeout, &queue, &results),
    );
    let results = results.into_inner().unwrap_or_default();
    let mut embedding_only: Vec<String> = Vec::new();
    for (id, json) in results {
        let Some(json) = json else { continue };
        if ollama_embedding_only(&json) {
            embedding_only.push(id.to_lowercase());
            continue;
        }
        if let Some(index) = by_id.get(&id.to_lowercase()).copied() {
            let patch = parse_ollama_show(&json);
            merge_model_patch(&mut models[index], &patch);
        }
    }
    // The loaded runtime window is the truth about what the model is served
    // with — it replaces whatever `/api/show` advertised (trained maximum).
    for (id, context) in &runtime_contexts {
        if let Some(index) = by_id.get(id).copied() {
            if let Some(object) = models[index].as_object_mut() {
                object.insert("contextLength".into(), json!(context));
            }
        }
    }
    if !embedding_only.is_empty() {
        models.retain(|model| {
            model
                .get("id")
                .and_then(Value::as_str)
                .map(|id| !embedding_only.contains(&id.to_lowercase()))
                .unwrap_or(true)
        });
    }
    finalize_and_sort(&mut models);
    models
}

/// TS `enrichVllm`: `/health` + `/version` (looking like `0.6.3`) confirms
/// the runtime; every model without its own runtime hint is marked vllm.
async fn enrich_vllm(
    client: &reqwest::Client,
    base_url: &str,
    mut models: Vec<Value>,
    api_key: Option<&str>,
) -> Vec<Value> {
    let root = native_root(base_url);
    let timeout = Duration::from_millis(4_000);
    let headers = probe_headers(api_key);
    if !fetch_ok(client, &format!("{root}/health"), &headers, timeout).await {
        return models;
    }
    let Some(version_json) = fetch_json_value(client, &format!("{root}/version"), &headers, timeout).await else {
        return models;
    };
    let Some(version) = version_json.get("version").and_then(Value::as_str) else {
        return models;
    };
    let version = version.trim();
    let looks_like_vllm = Regex::new(r"^\d+\.\d+").map(|regex| regex.is_match(version)).unwrap_or(false);
    if !looks_like_vllm {
        return models;
    }
    for model in models.iter_mut() {
        let Some(object) = model.as_object_mut() else { continue };
        if !object.contains_key("runtime") {
            object.insert("runtime".into(), json!("vllm"));
        }
        if let Some(profile) = object.get_mut("profile").and_then(Value::as_object_mut) {
            if !profile.contains_key("runtime") {
                profile.insert("runtime".into(), json!("vllm"));
            }
        }
    }
    models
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
    // Kind-specific enrichment (TS probeModels): LM Studio merges its native
    // API shapes, Ollama merges /api/tags + /api/show + /api/ps, custom
    // backends get the vLLM runtime hint.
    let models = match kind {
        Some(BackendKind::LmStudio) => enrich_lm_studio(client, &base_url, models, api_key).await,
        Some(BackendKind::Ollama) => enrich_ollama(client, &base_url, models, api_key).await,
        Some(BackendKind::Custom) if !models.is_empty() => {
            enrich_vllm(client, &base_url, models, api_key).await
        }
        _ => models,
    };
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
    use crate::loopback_mock::MockServer;
    use std::sync::Arc;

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

    #[test]
    fn loaded_flag_matches_ts_state_status_and_instances() {
        let parse = |item: Value| {
            loaded_flag_from_item(item.as_object().expect("object")).map(|flag| json!(flag))
        };
        assert_eq!(parse(json!({"loaded": true})), Some(json!(true)));
        assert_eq!(
            parse(json!({"status": {"value": "unloaded"}})),
            Some(json!(false))
        );
        assert_eq!(parse(json!({"state": "ready"})), Some(json!(true)));
        assert_eq!(parse(json!({"state": "not loaded"})), Some(json!(false)));
        assert_eq!(parse(json!({"loaded_instances": []})), Some(json!(false)));
        assert_eq!(parse(json!({"loaded_instances": [{"id": 1}]})), Some(json!(true)));
        assert_eq!(parse(json!({"state": "idle"})), None);
        assert_eq!(parse(json!({})), None);
    }

    #[test]
    fn parameter_label_parsing_matches_ts() {
        assert_eq!(parse_parameter_count_b(&json!("8.0B")), Some(8.0));
        assert_eq!(parse_parameter_count_b(&json!("26B-A4B")), Some(26.0));
        assert_eq!(parse_parameter_count_b(&json!("500M")), Some(0.5));
        assert_eq!(parse_parameter_count_b(&json!("125.4M")), Some(0.125));
        assert_eq!(parse_parameter_count_b(&json!(7.5)), Some(7.5));
        assert_eq!(parse_parameter_count_b(&json!("small")), None);
        assert_eq!(parse_parameter_count_b(&json!(0)), None);
    }

    #[tokio::test]
    async fn lm_studio_v1_enrichment_merges_native_capabilities() {
        let native = json!({"models": [
            {
                "key": "test-model-7b", "type": "llm", "display_name": "Test Model 7B",
                "params_string": "7.5B", "max_context_length": 8192,
                "loaded_instances": [{"config": {"context_length": 16384}}],
                "capabilities": {
                    "trained_for_tool_use": true, "vision": true, "reasoning": true,
                    "reasoning_effort_levels": ["low", "medium", "high"]
                },
                "quantization": {"name": "Q4_K_M"}, "architecture": "testfamily"
            },
            {"key": "embed-helper", "type": "embedding"},
            {"key": "extra-native-model", "type": "llm", "max_context_length": 2048}
        ]});
        let server = MockServer::spawn(Arc::new(move |_method, path, _body| match path {
            "/v1/models" => Some((
                200,
                json!({"data": [{"id": "test-model-7b", "context_length": 4096}]}).to_string(),
            )),
            "/api/v1/models" => Some((200, native.to_string())),
            _ => None,
        }));
        let client = reqwest::Client::new();
        let result = probe_models(&client, &server.url(), Some(BackendKind::LmStudio), None).await;
        assert_eq!(result["ok"], json!(true), "probe result: {result}");
        let models = result["models"].as_array().expect("models array");
        assert_eq!(models.len(), 2, "models: {models:?}");
        let sorted: Vec<&str> = models
            .iter()
            .map(|model| model["id"].as_str().expect("id"))
            .collect();
        assert_eq!(sorted, vec!["extra-native-model", "test-model-7b"]);

        let extra = &models[0];
        assert_eq!(extra["contextLength"], json!(2048));
        assert!(extra.get("loaded").is_none(), "no loaded hint without instances");

        let model = &models[1];
        assert_eq!(model["displayName"], json!("Test Model 7B"));
        // The loaded instance's runtime context wins over both max_context_length
        // (8192) and the OpenAI endpoint's context_length (4096).
        assert_eq!(model["contextLength"], json!(16384));
        assert_eq!(model["loaded"], json!(true));
        assert_eq!(model["parameterCountB"], json!(7.5));
        assert_eq!(model["supportsTools"], json!(true));
        assert_eq!(model["supportsVision"], json!(true));
        assert_eq!(model["supportsThinking"], json!(true));
        assert_eq!(model["quantization"], json!("Q4_K_M"));
        assert_eq!(model["family"], json!("testfamily"));
        assert_eq!(model["profile"]["reasoning"]["levels"], json!(["low", "medium", "high"]));
        assert_eq!(model["profile"]["reasoning"]["defaultLevel"], json!("medium"));
        assert_eq!(model["profile"]["contextLength"], json!(16384));
        // The runtime context displaces any catalog fallback marker.
        assert!(model.get("contextFromCatalog").is_none());
    }

    #[tokio::test]
    async fn lm_studio_v0_fallback_enriches_state_context_and_family() {
        let server = MockServer::spawn(Arc::new(move |_method, path, _body| match path {
            "/v1/models" => Some((200, json!({"data": [{"id": "v0-model"}]}).to_string())),
            "/api/v1/models" => Some((404, String::new())),
            "/api/v0/models" => Some((
                200,
                json!({"data": [
                    {"id": "v0-model", "state": "loaded", "max_context_length": 4096,
                     "quantization": "Q4_0", "arch": "v0fam"},
                    {"id": "v0-idle", "state": "not-loaded"}
                ]})
                .to_string(),
            )),
            _ => None,
        }));
        let client = reqwest::Client::new();
        let result = probe_models(&client, &server.url(), Some(BackendKind::LmStudio), None).await;
        assert_eq!(result["ok"], json!(true));
        let models = result["models"].as_array().expect("models array");
        assert_eq!(models.len(), 2);
        let by_id = |id: &str| {
            models
                .iter()
                .find(|model| model["id"] == json!(id))
                .unwrap_or_else(|| panic!("missing {id} in {models:?}"))
        };
        let loaded = by_id("v0-model");
        assert_eq!(loaded["loaded"], json!(true));
        assert_eq!(loaded["contextLength"], json!(4096));
        assert_eq!(loaded["quantization"], json!("Q4_0"));
        assert_eq!(loaded["family"], json!("v0fam"));
        assert_eq!(by_id("v0-idle")["loaded"], json!(false));
    }

    #[tokio::test]
    async fn ollama_enrichment_merges_tags_ps_and_show() {
        let server = MockServer::spawn(Arc::new(move |method, path, body| {
            if path == "/v1/models" {
                return Some((
                    200,
                    json!({"data": [{"id": "gemma2:2b"}, {"id": "llama3.1:8b"}]}).to_string(),
                ));
            }
            if path == "/api/tags" {
                return Some((
                    200,
                    json!({"models": [
                        {"name": "llama3.1:8b",
                         "details": {"parameter_size": "8.0B", "quantization_level": "Q4_K_M", "family": "llama"}},
                        {"name": "embedder:x", "details": {"parameter_size": "1B"}}
                    ]})
                    .to_string(),
                ));
            }
            if path == "/api/ps" {
                return Some((
                    200,
                    json!({"models": [{"name": "llama3.1:8b"}]}).to_string(),
                ));
            }
            if path == "/api/show" && method == "POST" {
                let name = serde_json::from_str::<Value>(body)
                    .ok()
                    .and_then(|payload| payload.get("name").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_default();
                if name == "llama3.1:8b" {
                    return Some((
                        200,
                        json!({
                            "capabilities": ["completion", "tools", "thinking"],
                            "model_info": {
                                "llama.context_length": 131072,
                                "general.context_length": 4096
                            },
                            "details": {"parameter_size": "8.0B", "quantization_level": "Q4_K_M", "family": "llama"}
                        })
                        .to_string(),
                    ));
                }
                if name == "embedder:x" {
                    // Embedding-only model (no `completion` capability): dropped.
                    return Some((200, json!({"capabilities": ["embedding"]}).to_string()));
                }
            }
            None
        }));
        let client = reqwest::Client::new();
        let result = probe_models(&client, &server.url(), Some(BackendKind::Ollama), None).await;
        assert_eq!(result["ok"], json!(true), "probe result: {result}");
        let models = result["models"].as_array().expect("models array");
        assert!(
            !models.iter().any(|model| model["id"] == json!("embedder:x")),
            "embedding-only models are dropped: {models:?}"
        );
        let llama = models
            .iter()
            .find(|model| model["id"] == json!("llama3.1:8b"))
            .expect("llama3.1:8b present");
        assert_eq!(llama["loaded"], json!(true), "resident per /api/ps");
        // The largest model_info context_length wins.
        assert_eq!(llama["contextLength"], json!(131072));
        assert_eq!(llama["supportsTools"], json!(true));
        assert_eq!(llama["supportsVision"], json!(false));
        assert_eq!(llama["supportsThinking"], json!(true));
        assert_eq!(llama["parameterCountB"], json!(8.0));
        assert_eq!(llama["quantization"], json!("Q4_K_M"));
        assert_eq!(llama["family"], json!("llama"));
        let gemma = models
            .iter()
            .find(|model| model["id"] == json!("gemma2:2b"))
            .expect("gemma2:2b present");
        // /api/ps overwrites the loaded flag for every model, running or not.
        assert_eq!(gemma["loaded"], json!(false));
    }

    #[tokio::test]
    async fn ollama_ps_runtime_context_wins_over_show_trained_maximum() {
        let server = MockServer::spawn(Arc::new(move |method, path, body| {
            if path == "/v1/models" {
                return Some((
                    200,
                    json!({"data": [{"id": "glm5.3-flash:q6"}, {"id": "idle:8b"}]}).to_string(),
                ));
            }
            if path == "/api/tags" {
                return Some((
                    200,
                    json!({"models": [{"name": "glm5.3-flash:q6"}, {"name": "idle:8b"}]})
                        .to_string(),
                ));
            }
            if path == "/api/ps" {
                // The loaded model reports the runtime window it was loaded
                // with — smaller than the trained maximum /api/show advertises.
                return Some((
                    200,
                    json!({"models": [{"name": "glm5.3-flash:q6", "context_length": 500000}]})
                        .to_string(),
                ));
            }
            if path == "/api/show" && method == "POST" {
                let name = serde_json::from_str::<Value>(body)
                    .ok()
                    .and_then(|payload| payload.get("name").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_default();
                if name == "glm5.3-flash:q6" || name == "idle:8b" {
                    return Some((
                        200,
                        json!({"model_info": {"glm4.context_length": 1048576}}).to_string(),
                    ));
                }
            }
            None
        }));
        let client = reqwest::Client::new();
        let result = probe_models(&client, &server.url(), Some(BackendKind::Ollama), None).await;
        assert_eq!(result["ok"], json!(true), "probe result: {result}");
        let models = result["models"].as_array().expect("models array");
        let by_id = |id: &str| {
            models
                .iter()
                .find(|model| model["id"] == json!(id))
                .unwrap_or_else(|| panic!("missing {id} in {models:?}"))
        };
        // The loaded model's runtime context (500000) is the truth about what
        // it is served with — not the 1048576 trained maximum.
        assert_eq!(by_id("glm5.3-flash:q6")["contextLength"], json!(500000));
        // A model that is not loaded has no runtime value: the /api/show
        // trained maximum remains the best available answer.
        assert_eq!(by_id("idle:8b")["contextLength"], json!(1048576));
    }

    #[tokio::test]
    async fn openai_compatible_runtime_context_beats_native_trained_maximum() {
        // Live Unsloth Studio shape (2027-01): the loaded GGUF reports the
        // runtime window (`context_length: 500000`) next to the trained
        // ceilings (`native_context_length` / `max_context_length: 1048576`).
        // VibeCode3 displayed 1M for a 500k model — the ceiling must never
        // beat the runtime value.
        let payload = json!({"data": [{
            "id": "unsloth/GLM-5.3-Flash-GGUF",
            "owned_by": "unsloth-studio",
            "quant": "UD-Q4_K_XL",
            "context_length": 500000,
            "max_context_length": 1048576,
            "vram_fit_context_length": 1048576,
            "native_context_length": 1048576,
            "loaded": true
        }]});
        let models = parse_models_payload(&payload);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["contextLength"], json!(500000));
        // Without a runtime value, the ceilings still apply (best available).
        let unloaded = parse_models_payload(&json!({"data": [{
            "id": "unsloth/GLM-5.3-Flash-GGUF:BF16",
            "native_context_length": 1048576,
            "max_context_length": 1048576
        }]}));
        assert_eq!(unloaded[0]["contextLength"], json!(1048576));
    }

    #[tokio::test]
    async fn custom_backend_gets_vllm_runtime_hint() {
        let server = MockServer::spawn(Arc::new(move |_method, path, _body| match path {
            "/v1/models" => Some((
                200,
                json!({"data": [
                    {"id": "vllm-model-a", "context_length": 8192},
                    {"id": "branded-model", "owned_by": "other"}
                ]})
                .to_string(),
            )),
            "/health" => Some((200, String::new())),
            "/version" => Some((200, json!({"version": "0.6.3.post1"}).to_string())),
            _ => None,
        }));
        let client = reqwest::Client::new();
        let result = probe_models(&client, &server.url(), Some(BackendKind::Custom), None).await;
        assert_eq!(result["ok"], json!(true));
        let models = result["models"].as_array().expect("models array");
        let hinted = models
            .iter()
            .find(|model| model["id"] == json!("vllm-model-a"))
            .expect("vllm-model-a present");
        assert_eq!(hinted["runtime"], json!("vllm"));
        assert_eq!(hinted["profile"]["runtime"], json!("vllm"));
        let branded = models
            .iter()
            .find(|model| model["id"] == json!("branded-model"))
            .expect("branded-model present");
        assert_eq!(branded["runtime"], json!("other"));
    }

    #[tokio::test]
    async fn custom_backend_without_vllm_health_leaves_runtime_alone() {
        let server = MockServer::spawn(Arc::new(move |_method, path, _body| match path {
            "/v1/models" => Some((200, json!({"data": [{"id": "plain-model"}]}).to_string())),
            "/health" => Some((500, String::new())),
            _ => None,
        }));
        let client = reqwest::Client::new();
        let result = probe_models(&client, &server.url(), Some(BackendKind::Custom), None).await;
        assert_eq!(result["ok"], json!(true));
        let models = result["models"].as_array().expect("models array");
        assert_eq!(models[0]["id"], json!("plain-model"));
        assert!(models[0].get("runtime").is_none(), "no vllm hint without /health");
    }
}
