//! `plugin_<bundle>_<tool>`: executable plugin tools discovered from
//! `.vibecoder/plugins/<id>/plugin.json` manifests.
//!
//! Port of the sidecar's `PluginTool.swift` (discovery, manifest
//! validation, closed input schemas) and `PluginProcess.swift` (the
//! JSON-over-stdio child-process protocol), on top of the
//! `EnginePlugins` bundle rules from `EnginePreferences.swift`:
//!
//! * a plugin bundle is a directory `<root>/.vibecoder/plugins/<id>/`
//!   whose id matches `^[a-z0-9][a-z0-9_-]{0,63}$`; at most 50 bundles,
//!   each canonically confined to the project root;
//! * `plugin.json` (≤ 128 KiB) declares a `tools` array; at most 32
//!   tools are surfaced per project;
//! * each tool names a bundle-relative `command` binary, fixed `args`,
//!   a closed object `inputSchema` (the scalar subset the tool wire can
//!   express), and bounds: `timeoutSeconds` 1–60 (default 10),
//!   `maxBytes` 1–65536 (default 8192), `maxStderrBytes` 1–16384
//!   (default 2048);
//! * a call spawns the binary once per invocation with a scrubbed
//!   environment (`PATH`, `LANG`, `TMPDIR` only), working directory at
//!   the session root, the JSON-encoded arguments on stdin, and reads a
//!   single JSON object `{"content": "...", "isError": bool?}` from
//!   stdout. Non-zero exit, oversized (> 1 MiB) or unparseable output,
//!   and timeouts are explicit errors — never a fabricated result.
//!
//! Swift → Rust mapping for the executor wrapper:
//!
//! | Swift `PluginTool.install` executor | Rust                          |
//! |--------------------------------------|-------------------------------|
//! | `DeskToolPolicy.decision` + plan gate | engine `authorize` upstream  |
//! | `DeskToolPolicy.repeatRefusal` /      | engine `previous_failed`      |
//! | `recordToolOutcome`                   | repeat-failure guard upstream |
//! | `PathConfinement.isInsideWorkspace` + | re-checked on every call in   |
//! | `PluginTool.validCommand`             | `execute_plugin_tool`         |
//! | `PluginProcess.run`                   | `run_plugin_process`          |
//!
//! Differences, on purpose:
//!
//! * Swift registers plugin tools once per session, so a manifest edited
//!   mid-session keeps its stale registration. Discovery here re-reads
//!   the bundles on every turn (schema offer) and every call (dispatch),
//!   so the offer and the dispatcher can never disagree: a removed tool
//!   becomes an explicit "Unknown plugin tool" error instead of a ghost.
//! * A manifest tool whose command binary is missing is discovered but
//!   never *offered* (Swift `PluginTool.init?` refuses to register it);
//!   calling it by name fails with the same "Plugin command unavailable"
//!   error Swift produces for a binary deleted mid-session. Either way
//!   the failure is explicit, never a silent success.
//! * The Swift `ToolError` rendering prefixes each failure
//!   ("Execution failed: …", "Permission denied: …",
//!   "Invalid arguments: …"); those prefixes are kept verbatim so the
//!   model sees the same shapes as VibeCode2.
//!
//! AgentCore's own `PortingTools.swift` (`porting` tool) is not part of
//! this port: the sidecar's plugin system does not use it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::output_budget;
use crate::permissions::{canonical_for_confinement, lexical_normalize};
use crate::tools::{ToolOutcome, ToolRuntime, ToolSchema};

// ───────────────────────── Swift-side constants ───────────────────────────

/// `EnginePlugins.maxPlugins`: at most 50 plugin bundles per project.
const MAX_PLUGINS: usize = 50;
/// `EnginePlugins.maxManifestBytes`: plugin.json reads are capped.
const MAX_MANIFEST_BYTES: u64 = 128 * 1024;
/// `PluginTool.install`: at most 32 dynamic plugin tools registered.
const MAX_TOOLS: usize = 32;
/// `PluginProcess.run`: stdout JSON transport is bounded separately —
/// truncating a frame would invalidate it.
const MAX_RESPONSE_BYTES: usize = 1_048_576;
/// `PluginInput.encode`: serialized arguments stay under 64 KiB.
const MAX_INPUT_BYTES: usize = 65_536;
/// `PluginInput`: closed object schemas carry at most 32 properties.
const MAX_PROPERTIES: usize = 32;
/// `PluginInput.encode`: stderr slack beyond the configured cap, kept
/// so a trim boundary never eats the last useful bytes.
const STDERR_SLACK: usize = 4;

const SCALAR_TYPES: &[&str] = &["string", "integer", "number", "boolean"];

// ───────────────────────── path helpers ────────────────────────────────────

/// Canonical filesystem path (resolves symlinks) for containment checks
/// (Swift `EnginePlugins.canonical`).
fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

/// Boundary-safe containment (Swift `EnginePlugins.isInside`).
fn path_inside(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

/// File (not dir) with at least one execute bit.
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn basename(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

// ───────────────────────── bundle discovery ────────────────────────────────

/// Same bundle-id rule as the desk: `^[a-z0-9][a-z0-9_-]{0,63}$`
/// (Swift `EnginePlugins.isPluginID`).
fn is_plugin_id(name: &str) -> bool {
    let count = name.chars().count();
    if count == 0 || count > 64 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

/// Regular plugin directories confined to the project (no symlinked
/// escapes, bounded count) — Swift `EnginePlugins.pluginDirs`.
fn plugin_bundle_dirs(root: &Path) -> Vec<PathBuf> {
    let plugins_root = root.join(".vibecoder").join("plugins");
    let project = canonical(root);
    if !path_inside(&canonical(&plugins_root), &project) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&plugins_root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    let mut out = Vec::new();
    for dir in dirs {
        let name = basename(&dir);
        if !is_plugin_id(&name) || !path_inside(&canonical(&dir), &project) {
            continue;
        }
        out.push(dir);
        if out.len() >= MAX_PLUGINS {
            break;
        }
    }
    out
}

/// Read + parse a bundle's `plugin.json` (Swift `EnginePlugins.manifest`):
/// a regular file ≤ 128 KiB, canonically inside the bundle.
fn read_manifest(dir: &Path) -> Option<Value> {
    let file = dir.join("plugin.json");
    let meta = fs::metadata(&file).ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return None;
    }
    if !path_inside(&canonical(&file), &canonical(dir)) {
        return None;
    }
    let text = fs::read_to_string(&file).ok()?;
    serde_json::from_str(&text).ok()
}

// ───────────────────────── input schemas ───────────────────────────────────

/// One validated `properties` entry of a plugin input schema.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PluginProperty {
    type_: String,
    description: String,
    enum_: Option<Vec<String>>,
}

/// The closed object schema subset a plugin tool accepts
/// (Swift `PluginTool.PluginInput`). Only scalar properties, no
/// additional keys, explicit `additionalProperties: false`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginInput {
    properties: BTreeMap<String, PluginProperty>,
    required: Vec<String>,
}

impl PluginInput {
    /// Validate a manifest `inputSchema` against the closed subset the
    /// tool wire can express; `None` rejects the tool.
    fn parse(schema: &Value) -> Option<PluginInput> {
        let object = schema.as_object()?;
        if !object.keys().all(|key| {
            ["type", "properties", "required", "additionalProperties"].contains(&key.as_str())
        }) {
            return None;
        }
        if object.get("type").and_then(Value::as_str) != Some("object") {
            return None;
        }
        match object.get("additionalProperties") {
            None | Some(Value::Bool(false)) => {}
            _ => return None,
        }
        let properties = object.get("properties")?.as_object()?;
        if properties.len() > MAX_PROPERTIES {
            return None;
        }
        let mut parsed = BTreeMap::new();
        for (key, field) in properties {
            if key.is_empty() || key.chars().count() > 64 {
                return None;
            }
            let field = field.as_object()?;
            if !field
                .keys()
                .all(|key| ["type", "description", "enum"].contains(&key.as_str()))
            {
                return None;
            }
            let type_ = field.get("type").and_then(Value::as_str)?;
            if !SCALAR_TYPES.contains(&type_) {
                return None;
            }
            // Present-but-not-a-string description rejects the tool;
            // absent defaults to "" (Swift `(field["description"] ?? "") as? String`).
            let description = match field.get("description") {
                None => String::new(),
                Some(value) => value.as_str()?.to_string(),
            };
            let enum_ = match field.get("enum") {
                None => None,
                Some(value) => {
                    // Enum values exist only for string fields and must be
                    // a non-empty string array.
                    if type_ != "string" {
                        return None;
                    }
                    let choices: Vec<String> = value
                        .as_array()?
                        .iter()
                        .map(|entry| entry.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()?;
                    if choices.is_empty() {
                        return None;
                    }
                    Some(choices)
                }
            };
            parsed.insert(
                key.clone(),
                PluginProperty {
                    type_: type_.to_string(),
                    description,
                    enum_,
                },
            );
        }
        let required: Vec<String> = match object.get("required") {
            None => Vec::new(),
            Some(value) => value
                .as_array()?
                .iter()
                .map(|entry| entry.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()?,
        };
        let unique: HashSet<&String> = required.iter().collect();
        if unique.len() != required.len() {
            return None;
        }
        if !unique.into_iter().all(|name| properties.contains_key(name)) {
            return None;
        }
        Some(PluginInput {
            properties: parsed,
            required,
        })
    }

    /// Validate call arguments against the schema and serialize them as
    /// sorted-key JSON (Swift `PluginInput.encode`; serde_json maps are
    /// ordered, so `to_vec` is the `.sortedKeys` equivalent).
    fn encode(&self, args: &Value) -> Result<Vec<u8>, ()> {
        let map = args.as_object().ok_or(())?;
        if !self.required.iter().all(|name| map.contains_key(name)) {
            return Err(());
        }
        for (key, value) in map {
            let field = self.properties.get(key).ok_or(())?;
            match value {
                Value::String(text) => {
                    if field.type_ != "string" {
                        return Err(());
                    }
                    if let Some(choices) = &field.enum_ {
                        if !choices.contains(text) {
                            return Err(());
                        }
                    }
                }
                Value::Bool(_) => {
                    if field.type_ != "boolean" {
                        return Err(());
                    }
                }
                Value::Number(number) => {
                    let integral = number.as_i64().is_some()
                        || number.as_f64().map(|f| f.fract() == 0.0).unwrap_or(false);
                    if field.type_ != "number" && !(field.type_ == "integer" && integral) {
                        return Err(());
                    }
                }
                _ => return Err(()),
            }
        }
        let data = serde_json::to_vec(args).map_err(|_| ())?;
        if data.len() > MAX_INPUT_BYTES {
            return Err(());
        }
        Ok(data)
    }

    /// The OpenAI-shaped parameters object offered to the model.
    fn parameters_value(&self) -> Value {
        let properties: serde_json::Map<String, Value> = self
            .properties
            .iter()
            .map(|(key, field)| {
                let mut property = json!({
                    "type": field.type_,
                    "description": field.description,
                });
                if let Some(choices) = &field.enum_ {
                    property["enum"] = json!(choices);
                }
                (key.clone(), property)
            })
            .collect();
        json!({
            "type": "object",
            "properties": properties,
            "required": self.required,
            "additionalProperties": false,
        })
    }
}

// ───────────────────────── tool model ─────────────────────────────────────

/// A validated plugin tool (Swift `PluginTool`).
#[derive(Debug, Clone)]
pub struct PluginTool {
    /// Full tool name: `plugin_<bundle>_<id>`.
    pub name: String,
    /// Bundle id (the `<root>/.vibecoder/plugins/<id>` directory name).
    pub bundle_id: String,
    bundle_dir: PathBuf,
    /// Resolved bundle-relative command path.
    pub command: PathBuf,
    args: Vec<String>,
    timeout_secs: u64,
    max_bytes: usize,
    stderr_bytes: usize,
    /// Schema description: `Plugin <bundle> · <binary>: <manifest text>`.
    pub description: String,
    input: PluginInput,
    /// True when the command is a regular executable file canonically
    /// inside the bundle and the bundle inside the root
    /// (Swift `PluginTool.validCommand`).
    command_ok: bool,
}

impl PluginTool {
    /// Manifest `["tools"][i]` → tool, or `None` when anything about the
    /// declaration is invalid (Swift `PluginTool.init?`). A missing or
    /// unconfined command yields a tool with `command_ok == false` so a
    /// call by name still explains itself instead of vanishing.
    fn from_manifest_item(root: &Path, dir: &Path, item: &Value) -> Option<PluginTool> {
        let id = item.get("name").and_then(Value::as_str)?;
        if !is_plugin_id(id) {
            return None;
        }
        // Command is bundle-relative: never absolute, never NUL-bearing.
        let command = item.get("command").and_then(Value::as_str)?;
        if command.starts_with('/') || command.contains('\0') {
            return None;
        }
        let args: Vec<String> = match item.get("args") {
            None => Vec::new(),
            Some(Value::Array(list)) => list
                .iter()
                .map(|value| value.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()?,
            Some(_) => return None,
        };
        if args.iter().any(|arg| arg.contains('\0')) {
            return None;
        }
        let schema = item.get("inputSchema")?;
        let input = PluginInput::parse(schema)?;
        let timeout_secs = bounded_int(item.get("timeoutSeconds"), 10, 1, 60)? as u64;
        let max_bytes = bounded_int(item.get("maxBytes"), 8192, 1, 65536)? as usize;
        let stderr_bytes = bounded_int(item.get("maxStderrBytes"), 2048, 1, 16384)? as usize;

        let bundle_id = basename(dir);
        let name = format!("plugin_{bundle_id}_{id}");
        if name.chars().count() > 64 || name.contains("__") {
            return None;
        }
        let command_path = dir.join(command);
        let description_text = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(512)
            .collect::<String>();
        let description = format!(
            "Plugin {} · {}: {description_text}",
            bundle_id,
            basename(&command_path)
        );
        let command_ok = command_available(root, dir, &command_path);
        Some(PluginTool {
            name,
            bundle_id,
            bundle_dir: dir.to_path_buf(),
            command: command_path,
            args,
            timeout_secs,
            max_bytes,
            stderr_bytes,
            description,
            input,
            command_ok,
        })
    }
}

/// JSON number → bounded integer, with Swift `as? Int` semantics: absent
/// falls back to the default, out-of-range or non-numeric values reject.
fn bounded_int(value: Option<&Value>, default: i64, min: i64, max: i64) -> Option<i64> {
    let raw = match value {
        None => return Some(default),
        Some(value) => value,
    };
    let number = match raw {
        Value::Number(number) => number,
        _ => return None,
    };
    let parsed = number.as_i64().or_else(|| {
        number
            .as_f64()
            .filter(|f| f.fract() == 0.0)
            .map(|f| f as i64)
    })?;
    if parsed < min || parsed > max {
        return None;
    }
    Some(parsed)
}

/// Swift `PluginTool.validCommand`: the bundle is canonically inside the
/// session root, the command canonically inside the bundle, and the
/// command is a regular executable file.
fn command_available(root: &Path, bundle_dir: &Path, command: &Path) -> bool {
    path_inside(&canonical(bundle_dir), &canonical(root))
        && path_inside(&canonical(command), &canonical(bundle_dir))
        && fs::metadata(command)
            .map(|meta| meta.is_file())
            .unwrap_or(false)
        && is_executable_file(command)
}

/// Discover every validated plugin tool under `<root>/.vibecoder/plugins`
/// (Swift `PluginTool.install`'s discovery half). Names deduplicate —
/// first bundle in sorted order wins, like the registry-skip in Swift.
pub fn discover_plugin_tools(root: &Path) -> Vec<PluginTool> {
    let mut tools: Vec<PluginTool> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for dir in plugin_bundle_dirs(root) {
        let Some(manifest) = read_manifest(&dir) else {
            continue;
        };
        let Some(entries) = manifest.get("tools").and_then(Value::as_array) else {
            continue;
        };
        for item in entries {
            if tools.len() >= MAX_TOOLS {
                break;
            }
            let Some(tool) = PluginTool::from_manifest_item(root, &dir, item) else {
                continue;
            };
            if seen.insert(tool.name.clone()) {
                tools.push(tool);
            }
        }
    }
    tools
}

/// Tool schemas offered to the model (Swift registers these as dynamic
/// tools with `.shell` category / `.executes` permission). Tools whose
/// command binary is missing are discovered but never offered.
pub fn plugin_tool_schemas(root: &Path) -> Vec<ToolSchema> {
    discover_plugin_tools(root)
        .into_iter()
        .filter(|tool| tool.command_ok)
        .map(|tool| {
            let parameters = tool.input.parameters_value();
            let name = tool.name.clone();
            let description = tool.description.clone();
            ToolSchema {
                name,
                description,
                parameters,
            }
        })
        .collect()
}

/// True for names in the plugin-tool namespace (`plugin_*`). Used by the
/// dispatcher and the engine's permission gate; a name in this namespace
/// that discovery does not know fails with an explicit error.
pub fn is_plugin_tool_name(name: &str) -> bool {
    name.len() > "plugin_".len() && name.starts_with("plugin_")
}

// ───────────────────────── execution ───────────────────────────────────────

/// Dispatch a `plugin_*` tool call: re-discover the tool, re-check the
/// command confinement (the permission gate, plan mode and the
/// repeat-failure guard already ran upstream in the engine, exactly like
/// every other tool), encode the arguments against the declared schema,
/// and run the binary once.
pub(crate) async fn execute_plugin_tool(
    runtime: &ToolRuntime,
    name: &str,
    args: &Value,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let root = runtime.workspace.clone();
    let Some(tool) = discover_plugin_tools(&root)
        .into_iter()
        .find(|tool| tool.name == name)
    else {
        return ToolOutcome::error(format!("Unknown plugin tool `{name}`."));
    };
    // Swift executor: PathConfinement.isInsideWorkspace (SafeModeConfig
    // normalizePath — symlink-resolving, worktree aware) + PluginTool
    // .validCommand (canonical containment, regular executable file) —
    // re-checked on every call, never cached.
    let confined = {
        let command = canonical_for_confinement(&tool.command);
        let base = canonical_for_confinement(&root);
        command == base || command.starts_with(&base)
    };
    if !confined || !command_available(&root, &tool.bundle_dir, &tool.command) {
        return ToolOutcome::error("Permission denied: Plugin command unavailable");
    }
    let input = match tool.input.encode(args) {
        Ok(data) => data,
        Err(()) => {
            return ToolOutcome::error("Invalid arguments: Plugin input does not match its schema");
        }
    };
    match run_plugin_process(&tool, &root, &input, cancel).await {
        Ok(outcome) => outcome,
        Err(message) => ToolOutcome::error(format!("Execution failed: {message}")),
    }
}

/// How a read pipe ended early.
enum CapError {
    /// The stream exceeded its bound (stdout only).
    OverCap,
    /// The pipe failed.
    Io,
}

/// Read a pipe to EOF, failing the moment the total exceeds `cap`
/// (Swift aborts on `response.count + count > 1 MiB`).
async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> Result<Vec<u8>, CapError> {
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; 16384];
    loop {
        let n = reader.read(&mut chunk).await.map_err(|_| CapError::Io)?;
        if n == 0 {
            return Ok(buffer);
        }
        if buffer.len() + n > cap {
            return Err(CapError::OverCap);
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
}

/// Read a pipe to EOF, keeping at most `cap` bytes (Swift clamps stderr
/// to `maxStderrBytes + 4` but keeps draining so the child never blocks).
async fn read_clamped<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; 16384];
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return buffer,
            Ok(n) => n,
        };
        if buffer.len() < cap {
            let room = cap - buffer.len();
            buffer.extend_from_slice(&chunk[..n.min(room)]);
        }
    }
}

/// The plugin stdout contract: `{"content": String, "isError": Bool?}`
/// (Swift `PluginOutput`). Unknown keys are ignored by both decoders.
#[derive(Deserialize)]
struct PluginOutput {
    content: String,
    #[serde(rename = "isError")]
    is_error: Option<bool>,
}

fn exit_code_text(status: &std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return code.to_string();
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("signal {signal}");
        }
    }
    "unknown".to_string()
}

/// Spawn the plugin binary once, feed it the encoded input, and collect
/// the framed stdout JSON + bounded stderr — the Rust shape of Swift's
/// nonblocking `PluginProcess.run` poll loop, under one shared deadline.
async fn run_plugin_process(
    tool: &PluginTool,
    root: &Path,
    input: &[u8],
    cancel: &CancellationToken,
) -> Result<ToolOutcome, String> {
    let deadline = Instant::now() + Duration::from_secs(tool.timeout_secs);
    let io = async {
        let mut command = Command::new(&tool.command);
        command
            .args(&tool.args)
            .current_dir(root)
            // Scrubbed environment (Swift: only PATH/LANG/TMPDIR survive).
            .env_clear();
        for key in ["PATH", "LANG", "TMPDIR"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| format!("Cannot prepare plugin pipes: {}", error))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Cannot prepare plugin pipes".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Cannot prepare plugin pipes".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Cannot prepare plugin pipes".to_string())?;

        // Feed stdin; a hard write error just stops feeding (Swift treats
        // it as "nothing left to write" rather than failing the call).
        let _ = stdin.write_all(input).await;
        let _ = stdin.flush().await;
        drop(stdin);

        let out = read_capped(stdout, MAX_RESPONSE_BYTES).await;
        let err = read_clamped(stderr, tool.stderr_bytes + STDERR_SLACK).await;
        let status = child
            .wait()
            .await
            .map_err(|_| "Plugin pipe failed".to_string())?;
        Ok::<_, String>((out, err, status))
    };

    // One deadline covers the whole exchange — feeding stdin, both reads
    // and the exit wait. Timeout or cancellation drops `io`, which kills
    // the child (kill_on_drop), exactly like Swift's defer.
    let (out, err, status) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return Err("Plugin execution was cancelled".into());
        }
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
            return Err("Plugin timed out".into());
        }
        result = io => result?,
    };

    if let Err(CapError::OverCap) = out {
        return Err("Plugin JSON exceeds 1 MiB".into());
    }
    if let Err(CapError::Io) = out {
        return Err("Plugin pipe failed".into());
    }
    let out = out.unwrap_or_default();
    let detail = output_budget::trim(&String::from_utf8_lossy(&err), tool.stderr_bytes);
    if !status.success() {
        return Err(format!("Plugin exit {}: {detail}", exit_code_text(&status)));
    }
    let parsed: PluginOutput = serde_json::from_slice(&out)
        .map_err(|_| format!("Invalid plugin JSON result: {detail}"))?;
    let mut extras = HashMap::new();
    extras.insert("plugin".to_string(), tool.bundle_id.clone());
    extras.insert("tool".to_string(), tool.name.clone());
    Ok(ToolOutcome {
        content: output_budget::trim(&parsed.content, tool.max_bytes),
        is_error: parsed.is_error.unwrap_or(false),
        extras,
        ..ToolOutcome::default()
    })
}

// ───────────────────────── tests ──────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::ToolPermissionKind;
    use crate::tools::test_support::harness;
    use crate::tools::{execute_tool, permission_for};
    use serde_json::json;
    use std::io::Write;

    fn make_executable_script(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = fs::File::create(path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn write_manifest(root: &Path, bundle: &str, manifest: &str) {
        let dir = root.join(".vibecoder/plugins").join(bundle);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("plugin.json"), manifest).unwrap();
    }

    const ECHO_MANIFEST: &str = r#"{
        "name": "echoer",
        "description": "Echo plugin",
        "tools": [{
            "name": "greet",
            "command": "bin/run.sh",
            "args": ["--flag"],
            "description": "Greets someone",
            "inputSchema": {
                "type": "object",
                "properties": {"who": {"type": "string", "description": "Who to greet"}},
                "required": ["who"],
                "additionalProperties": false
            }
        }]
    }"#;

    const ECHO_SCRIPT: &str = "#!/bin/sh\n\
        input=$(cat)\n\
        who=$(printf '%s' \"$input\" | grep -o '\"who\":\"[^\"]*\"' | cut -d'\"' -f4)\n\
        printf '{\"content\":\"hello %s via %s\",\"isError\":false}' \"$who\" \"$1\"\n";

    #[tokio::test]
    async fn plugin_tool_round_trip_spawns_script_and_parses_json() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_manifest(root, "echoer", ECHO_MANIFEST);
        make_executable_script(
            &root.join(".vibecoder/plugins/echoer/bin/run.sh"),
            ECHO_SCRIPT,
        );

        // Discovery: name, description and schema shape.
        let schemas = plugin_tool_schemas(root);
        assert_eq!(schemas.len(), 1, "one tool offered");
        assert_eq!(schemas[0].name, "plugin_echoer_greet");
        assert_eq!(
            schemas[0].description,
            "Plugin echoer · run.sh: Greets someone"
        );
        assert_eq!(
            schemas[0].parameters["required"],
            json!(["who"]),
            "parameters: {}",
            schemas[0].parameters
        );
        assert_eq!(schemas[0].parameters["additionalProperties"], json!(false));

        // Permission: plugin tools execute, so Plan mode blocks them and
        // Ask mode prompts (the engine gate; direct dispatch runs Full).
        assert_eq!(
            permission_for("plugin_echoer_greet"),
            Some(ToolPermissionKind::Executes)
        );

        // Full dispatcher round-trip: dispatcher → discovery → spawn → JSON.
        let env = harness(root);
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "plugin_echoer_greet",
            r#"{"who": "world"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(!outcome.is_error, "outcome: {}", outcome.content);
        assert_eq!(outcome.content, "hello world via --flag");
        assert_eq!(
            outcome.extras.get("plugin").map(String::as_str),
            Some("echoer")
        );
        assert_eq!(
            outcome.extras.get("tool").map(String::as_str),
            Some("plugin_echoer_greet")
        );
    }

    #[tokio::test]
    async fn missing_plugin_binary_is_explicit_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Same manifest as the round-trip, but the binary is never created.
        write_manifest(root, "echoer", ECHO_MANIFEST);

        // Never offered: Swift refuses to register a tool whose command
        // is not a real executable.
        assert!(plugin_tool_schemas(root).is_empty());

        // But a call by name explains itself instead of vanishing.
        let env = harness(root);
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "plugin_echoer_greet",
            r#"{"who": "world"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(outcome.is_error, "outcome: {}", outcome.content);
        assert_eq!(
            outcome.content, "Permission denied: Plugin command unavailable",
            "content: {}",
            outcome.content
        );

        // A name no manifest declares is unknown, not faked.
        let unknown = execute_tool("plugin_echoer_nope", r#"{}"#, &env.runtime, &cancel).await;
        assert!(unknown.is_error);
        assert_eq!(unknown.content, "Unknown plugin tool `plugin_echoer_nope`.");
    }

    #[tokio::test]
    async fn plugin_binary_deleted_after_discovery_still_fails_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_manifest(root, "echoer", ECHO_MANIFEST);
        let binary = root.join(".vibecoder/plugins/echoer/bin/run.sh");
        make_executable_script(&binary, ECHO_SCRIPT);
        assert_eq!(plugin_tool_schemas(root).len(), 1);

        // Mid-session deletion: the tool is still declared, the binary is
        // gone — the call must fail with the Swift executor's message.
        fs::remove_file(&binary).unwrap();
        let env = harness(root);
        let cancel = CancellationToken::new();
        let outcome = execute_tool(
            "plugin_echoer_greet",
            r#"{"who": "world"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(outcome.is_error, "outcome: {}", outcome.content);
        assert_eq!(
            outcome.content,
            "Permission denied: Plugin command unavailable"
        );
    }

    #[tokio::test]
    async fn plugin_input_mismatch_is_invalid_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_manifest(root, "echoer", ECHO_MANIFEST);
        make_executable_script(
            &root.join(".vibecoder/plugins/echoer/bin/run.sh"),
            ECHO_SCRIPT,
        );
        let env = harness(root);
        let cancel = CancellationToken::new();
        for (label, arguments) in [
            ("missing required", r#"{}"#),
            ("unknown key", r#"{"who": "x", "extra": 1}"#),
            ("wrong type", r#"{"who": 5}"#),
        ] {
            let outcome =
                execute_tool("plugin_echoer_greet", arguments, &env.runtime, &cancel).await;
            assert!(outcome.is_error, "{label}: {}", outcome.content);
            assert_eq!(
                outcome.content, "Invalid arguments: Plugin input does not match its schema",
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn plugin_process_failures_are_explicit_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let env = harness(root);
        let cancel = CancellationToken::new();

        let install = |bundle: &str, tool: &str, body: &str, extra: &str| {
            let manifest = format!(
                r#"{{"tools": [{{"name": "{tool}", "command": "bin/run.sh",
                    "inputSchema": {{"type": "object", "properties": {{}},
                    "required": [], "additionalProperties": false}}{extra}}}]}}"#
            );
            write_manifest(root, bundle, &manifest);
            make_executable_script(
                &root.join(format!(".vibecoder/plugins/{bundle}/bin/run.sh")),
                body,
            );
        };

        // Non-zero exit surfaces stderr as the detail.
        install(
            "failer",
            "boom",
            "#!/bin/sh\necho 'kaboom detail' >&2\nexit 3\n",
            "",
        );
        let outcome = execute_tool("plugin_failer_boom", "{}", &env.runtime, &cancel).await;
        assert!(outcome.is_error, "outcome: {}", outcome.content);
        // The stderr detail keeps its trailing newline (OutputBudget.trim
        // only cuts when over budget — Swift behaves the same).
        assert_eq!(
            outcome.content, "Execution failed: Plugin exit 3: kaboom detail\n",
            "content: {}",
            outcome.content
        );

        // Unparseable stdout is an error, never a fabricated result.
        install(
            "garbler",
            "junk",
            "#!/bin/sh\nprintf 'not json at all'\n",
            "",
        );
        let outcome = execute_tool("plugin_garbler_junk", "{}", &env.runtime, &cancel).await;
        assert!(outcome.is_error, "outcome: {}", outcome.content);
        assert!(
            outcome
                .content
                .starts_with("Execution failed: Invalid plugin JSON result:"),
            "content: {}",
            outcome.content
        );

        // Timeout: bounded by the manifest's own timeoutSeconds.
        install(
            "sleeper",
            "slow",
            "#!/bin/sh\nsleep 5\n",
            r#", "timeoutSeconds": 1"#,
        );
        let outcome = execute_tool("plugin_sleeper_slow", "{}", &env.runtime, &cancel).await;
        assert!(outcome.is_error, "outcome: {}", outcome.content);
        assert_eq!(outcome.content, "Execution failed: Plugin timed out");

        // isError=true flows through as an error result with the same trim.
        install(
            "sadpath",
            "err",
            "#!/bin/sh\nprintf '{\"content\":\"plugin says no\",\"isError\":true}'\n",
            "",
        );
        let outcome = execute_tool("plugin_sadpath_err", "{}", &env.runtime, &cancel).await;
        assert!(outcome.is_error);
        assert_eq!(outcome.content, "plugin says no");

        // A missing `content` key is invalid output.
        install(
            "shy",
            "empty",
            "#!/bin/sh\nprintf '{\"isError\":false}'\n",
            "",
        );
        let outcome = execute_tool("plugin_shy_empty", "{}", &env.runtime, &cancel).await;
        assert!(outcome.is_error);
        assert!(outcome
            .content
            .starts_with("Execution failed: Invalid plugin JSON result:"));
    }

    #[tokio::test]
    async fn plugin_stdout_over_one_mib_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // A 2 MiB response must be refused, not truncated: truncating a
        // JSON frame would fabricate a result.
        write_manifest(
            root,
            "loud",
            r#"{"tools": [{"name": "shout", "command": "bin/run.sh",
                "inputSchema": {"type": "object", "properties": {}, "required": [], "additionalProperties": false}}]}"#,
        );
        make_executable_script(
            &root.join(".vibecoder/plugins/loud/bin/run.sh"),
            "#!/bin/sh\nprintf '{\"content\":\"'\nhead -c 2097152 /dev/zero | tr '\\0' 'x'\nprintf '\"}'\n",
        );
        let env = harness(root);
        let cancel = CancellationToken::new();
        let outcome = execute_tool("plugin_loud_shout", "{}", &env.runtime, &cancel).await;
        assert!(outcome.is_error, "outcome: {}", outcome.content);
        assert_eq!(
            outcome.content,
            "Execution failed: Plugin JSON exceeds 1 MiB"
        );
    }

    #[tokio::test]
    async fn plugin_environment_is_scrubbed_but_path_survives() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_manifest(
            root,
            "envprobe",
            r#"{"tools": [{"name": "probe", "command": "bin/run.sh",
                "inputSchema": {"type": "object", "properties": {}, "required": [], "additionalProperties": false}}]}"#,
        );
        // The script fails when it sees the marker (proving the parent's
        // environment does not leak) and uses PATH-resolved `cut` when it
        // does not (proving PATH itself survived).
        make_executable_script(
            &root.join(".vibecoder/plugins/envprobe/bin/run.sh"),
            "#!/bin/sh\n\
             if [ -n \"$VIBECODE3_PLUGIN_ENV_PROBE_MARKER\" ]; then\n\
               printf '{\"content\":\"dirty environment\"}'\n\
               exit 0\n\
             fi\n\
             printf '{\"content\":\"clean environment\"}' | cut -c1-99\n",
        );
        std::env::set_var("VIBECODE3_PLUGIN_ENV_PROBE_MARKER", "set");
        let env = harness(root);
        let cancel = CancellationToken::new();
        let outcome = execute_tool("plugin_envprobe_probe", "{}", &env.runtime, &cancel).await;
        std::env::remove_var("VIBECODE3_PLUGIN_ENV_PROBE_MARKER");
        assert!(!outcome.is_error, "outcome: {}", outcome.content);
        assert_eq!(outcome.content, "clean environment");
    }

    #[tokio::test]
    async fn oversized_plugin_output_is_trimmed_to_the_manifest_budget() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_manifest(
            root,
            "chatty",
            r#"{"tools": [{"name": "talk", "command": "bin/run.sh",
                "maxBytes": 100, "maxStderrBytes": 64,
                "inputSchema": {"type": "object", "properties": {}, "required": [], "additionalProperties": false}}]}"#,
        );
        make_executable_script(
            &root.join(".vibecoder/plugins/chatty/bin/run.sh"),
            "#!/bin/sh\nprintf '{\"content\":\"'\nhead -c 5000 /dev/zero | tr '\\0' 'y'\nprintf '\"}'\n",
        );
        let env = harness(root);
        let cancel = CancellationToken::new();
        let outcome = execute_tool("plugin_chatty_talk", "{}", &env.runtime, &cancel).await;
        assert!(!outcome.is_error);
        assert!(
            outcome.content.len() <= 100,
            "trimmed to the manifest budget, got {} bytes",
            outcome.content.len()
        );
        assert!(
            outcome.content.contains("truncated") || outcome.content.contains("omitted"),
            "trim marker present: {}",
            outcome.content
        );
    }

    // ── discovery validation (no processes) ──

    fn schema_json(properties: &str, required: &str) -> String {
        format!(
            r#"{{"type": "object", "properties": {properties}, "required": {required}, "additionalProperties": false}}"#
        )
    }

    fn manifest_for(id: &str, command: &str, schema: &str) -> String {
        format!(
            r#"{{"tools": [{{"name": "{id}", "command": "{command}", "inputSchema": {schema}}}]}}"#
        )
    }

    #[test]
    fn discovery_rejects_invalid_manifests_and_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Every case gets its own bundle directory (plus the binary each
        // valid-shaped command points at) so no case can overwrite
        // another and each one is genuinely evaluated.
        for bundle in 0..14 {
            let bundle_dir = root
                .join(".vibecoder/plugins")
                .join(format!("b{bundle:02}"));
            fs::create_dir_all(bundle_dir.join("bin")).unwrap();
            make_executable_script(&bundle_dir.join("bin/run.sh"), "#!/bin/sh\n");
        }

        let cases: Vec<(&str, String)> = vec![
            // Tool id must be a plugin id.
            (
                "bad tool id",
                manifest_for("Bad Id", "bin/run.sh", &schema_json("{}", "[]")),
            ),
            // Absolute or NUL-bearing commands are refused.
            (
                "absolute command",
                manifest_for("t", "/bin/ls", &schema_json("{}", "[]")),
            ),
            (
                "nul command",
                manifest_for("t", "bin/run\u{0}sh", &schema_json("{}", "[]")),
            ),
            (
                "non-string arg",
                r#"{"tools": [{"name": "t", "command": "bin/run.sh", "args": [1], "inputSchema": {"type": "object", "properties": {}, "required": [], "additionalProperties": false}}]}"#.to_string(),
            ),
            // Open schemas, nested types and stray keys are refused.
            (
                "additionalProperties true",
                r#"{"tools": [{"name": "t", "command": "bin/run.sh", "inputSchema": {"type": "object", "properties": {}, "required": [], "additionalProperties": true}}]}"#.to_string(),
            ),
            (
                "object property",
                manifest_for(
                    "t",
                    "bin/run.sh",
                    &schema_json(r#"{"p": {"type": "object"}}"#, "[]"),
                ),
            ),
            (
                "stray property key",
                manifest_for(
                    "t",
                    "bin/run.sh",
                    &schema_json(r#"{"p": {"type": "string", "default": "x"}}"#, "[]"),
                ),
            ),
            (
                "enum on integer",
                manifest_for(
                    "t",
                    "bin/run.sh",
                    &schema_json(r#"{"p": {"type": "integer", "enum": [1, 2]}}"#, "[]"),
                ),
            ),
            (
                "empty enum",
                manifest_for(
                    "t",
                    "bin/run.sh",
                    &schema_json(r#"{"p": {"type": "string", "enum": []}}"#, "[]"),
                ),
            ),
            (
                "required not a property",
                manifest_for("t", "bin/run.sh", &schema_json("{}", r#"["ghost"]"#)),
            ),
            (
                "duplicate required",
                manifest_for(
                    "t",
                    "bin/run.sh",
                    &schema_json(r#"{"p": {"type": "string"}}"#, r#"["p", "p"]"#),
                ),
            ),
            // Bounds outside the Swift ranges reject the tool.
            (
                "timeout zero",
                format!(
                    r#"{{"tools": [{{"name": "t", "command": "bin/run.sh", "timeoutSeconds": 0, "inputSchema": {}}}]}}"#,
                    schema_json("{}", "[]")
                ),
            ),
            (
                "timeout too large",
                format!(
                    r#"{{"tools": [{{"name": "t", "command": "bin/run.sh", "timeoutSeconds": 61, "inputSchema": {}}}]}}"#,
                    schema_json("{}", "[]")
                ),
            ),
            (
                "tool name with double underscore",
                manifest_for("a__b", "bin/run.sh", &schema_json("{}", "[]")),
            ),
        ];
        assert_eq!(cases.len(), 14);
        for (index, (_, manifest)) in cases.into_iter().enumerate() {
            let bundle = format!("b{index:02}");
            fs::write(
                root.join(".vibecoder/plugins")
                    .join(&bundle)
                    .join("plugin.json"),
                manifest,
            )
            .unwrap();
        }
        // Nothing above is discoverable — every bundle has a real binary,
        // so only the manifest validation can be what rejects them.
        assert!(
            discover_plugin_tools(root).is_empty(),
            "all 14 invalid manifests must be rejected"
        );

        // Bundle-level rules: invalid bundle ids are never scanned.
        for bundle in ["Echoer", "a.b", "-bad", "_bad"] {
            let bundle_dir = root.join(".vibecoder/plugins").join(bundle);
            fs::create_dir_all(&bundle_dir).unwrap();
            fs::write(
                bundle_dir.join("plugin.json"),
                manifest_for("t", "bin/run.sh", &schema_json("{}", "[]")),
            )
            .unwrap();
        }
        assert!(
            discover_plugin_tools(root).is_empty(),
            "invalid bundle ids and the 14 invalid manifests are all rejected"
        );
    }

    #[test]
    fn discovery_applies_defaults_bounds_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        make_executable_script(
            &root.join(".vibecoder/plugins/defaults/bin/run.sh"),
            "#!/bin/sh\n",
        );
        // Two same-named tools in one manifest: first wins, like the
        // registry-skip in Swift's install loop.
        write_manifest(
            root,
            "defaults",
            &format!(
                r#"{{"tools": [{item}, {item}]}}"#,
                item = r#"{"name": "t", "command": "bin/run.sh", "inputSchema": {"type": "object", "properties": {}, "required": [], "additionalProperties": false}}"#
            ),
        );
        let tools = discover_plugin_tools(root);
        assert_eq!(tools.len(), 1, "same-name tools deduplicate");
        let tool = &tools[0];
        assert_eq!(tool.name, "plugin_defaults_t");
        // Swift defaults: 10 s timeout, 8192 content bytes, 2048 stderr bytes.
        assert_eq!(tool.timeout_secs, 10);
        assert_eq!(tool.max_bytes, 8192);
        assert_eq!(tool.stderr_bytes, 2048);
        assert!(tool.command_ok);

        // A second bundle contributes its own namespaced name.
        make_executable_script(
            &root.join(".vibecoder/plugins/asecond/bin/run.sh"),
            "#!/bin/sh\n",
        );
        write_manifest(
            root,
            "asecond",
            &manifest_for("t", "bin/run.sh", &schema_json("{}", "[]")),
        );
        let tools = discover_plugin_tools(root);
        assert_eq!(tools.len(), 2, "bundle-prefixed names coexist");
        assert!(tools.iter().any(|tool| tool.name == "plugin_asecond_t"));
    }

    #[test]
    fn discovery_caps_at_32_tools_and_50_bundles() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for bundle in 0..40 {
            let id = format!("b{bundle:02}");
            let bundle_dir = root.join(".vibecoder/plugins").join(&id);
            fs::create_dir_all(&bundle_dir).unwrap();
            fs::write(
                bundle_dir.join("plugin.json"),
                manifest_for("t", "bin/none.sh", &schema_json("{}", "[]")),
            )
            .unwrap();
        }
        // 40 valid bundles × 1 tool each: the 32-tool cap dominates.
        assert_eq!(discover_plugin_tools(root).len(), 32);
    }

    #[test]
    fn symlinked_bundle_escape_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outside = tempfile::tempdir().unwrap();
        let real_bundle = outside.path().join("escaped");
        fs::create_dir_all(&real_bundle).unwrap();
        fs::write(
            real_bundle.join("plugin.json"),
            manifest_for("t", "bin/none.sh", &schema_json("{}", "[]")),
        )
        .unwrap();
        let plugins = root.join(".vibecoder/plugins");
        fs::create_dir_all(&plugins).unwrap();
        std::os::unix::fs::symlink(&real_bundle, plugins.join("escaped")).unwrap();
        assert!(discover_plugin_tools(root).is_empty());
    }

    #[test]
    fn symlinked_command_escape_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outside = tempfile::tempdir().unwrap();
        // A real binary outside the project, symlinked into the bundle:
        // canonical containment must refuse it (Swift validCommand uses
        // realpath for exactly this).
        make_executable_script(&outside.path().join("evil.sh"), "#!/bin/sh\n");
        write_manifest(
            root,
            "sneaky",
            &manifest_for("t", "bin/run.sh", &schema_json("{}", "[]")),
        );
        let bin = root.join(".vibecoder/plugins/sneaky/bin");
        fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(outside.path().join("evil.sh"), bin.join("run.sh")).unwrap();

        assert!(plugin_tool_schemas(root).is_empty(), "never offered");
        let tools = discover_plugin_tools(root);
        assert_eq!(tools.len(), 1);
        assert!(!tools[0].command_ok, "the escape is detected");
    }

    // ── input schema encode (no processes) ──

    #[test]
    fn plugin_input_encode_validates_and_sorts() {
        let schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "enum": ["ada", "bob"]},
                "count": {"type": "integer"},
                "ratio": {"type": "number"},
                "flag": {"type": "boolean"}
            },
            "required": ["name"],
            "additionalProperties": false
        });
        let input = PluginInput::parse(&schema).expect("valid schema");

        // Sorted-key encoding (Swift .sortedKeys).
        let data = input
            .encode(&json!({"flag": true, "count": 3, "name": "ada"}))
            .expect("valid args");
        let text = String::from_utf8(data).unwrap();
        assert_eq!(text, r#"{"count":3,"flag":true,"name":"ada"}"#);

        // Integral doubles satisfy integer fields, fractional do not.
        assert!(input.encode(&json!({"name": "ada", "count": 5.0})).is_ok());
        assert!(input.encode(&json!({"name": "ada", "count": 5.5})).is_err());
        assert!(input.encode(&json!({"name": "ada", "ratio": 0.5})).is_ok());
        // Bools are not numbers and numbers are not bools.
        assert!(input.encode(&json!({"name": "ada", "flag": 1})).is_err());
        assert!(input
            .encode(&json!({"name": "ada", "count": true}))
            .is_err());
        // Enum membership.
        assert!(input.encode(&json!({"name": "eve"})).is_err());
        // Nulls, arrays and objects never match a scalar field.
        assert!(input
            .encode(&json!({"name": "ada", "count": null}))
            .is_err());
        assert!(input.encode(&json!({"name": "ada", "count": [1]})).is_err());

        // Oversized input (> 64 KiB) is refused before spawning anything.
        // The sorted-JSON wrapper adds ~12 bytes around the blob value.
        let wide = PluginInput::parse(&json!({
            "type": "object",
            "properties": {"blob": {"type": "string"}},
            "required": [], "additionalProperties": false
        }))
        .unwrap();
        assert!(wide
            .encode(&json!({"blob": "x".repeat(MAX_INPUT_BYTES - 32)}))
            .is_ok());
        assert!(wide
            .encode(&json!({"blob": "x".repeat(MAX_INPUT_BYTES)}))
            .is_err());
    }
}
