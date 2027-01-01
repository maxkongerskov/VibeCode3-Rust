//! Per-app computer-use policy for the `cua_driver` MCP server.
//!
//! Port of the Swift sidecar's `CuaProxy` (computer-use mode) plus the
//! settings-side pieces of `EnginePreferences` that feed it:
//!
//! | Rust                                     | Swift                                       |
//! |------------------------------------------|---------------------------------------------|
//! | [`validate_computer_use`]                | `EnginePreferences.validatedComputerUse`    |
//! | [`CuaGate`] (policy + audit + repeat     | `CuaProxy` `--cua-proxy` mode: policy       |
//! | guard, run inline on the tools/call      | decode (`VIBECODE2_CUA_POLICY`),            |
//! | path in [`crate::mcp`])                  | `processLine`, `Tracker`, `audit`            |
//! | [`evaluate`] / [`decide`]                | `CuaProxy.evaluate` / `decide`              |
//! | [`Target`] / [`variants`] /              | `CuaProxy.Target` / `variants` /            |
//! | [`target_for_app`] / [`target_for_pid`]  | `target(forApp:)` / `target(forPID:)`       |
//! | [`redact`]                               | `SecretRedactor.redact`                     |
//! | [`CuaPolicyConfig`] + pool fingerprint   | `encodeComputerUsePolicy` + the             |
//! | segment                                  | `VIBECODE2_CUA_POLICY` env on the config    |
//! | `skills::packed_cua_driver_skill`        | `EngineSkills.cuaDriverSkill` (in            |
//! |                                          | [`crate::skills`])                           |
//!
//! **Intended adaptation — in-process instead of re-exec.** The Swift
//! sidecar is a separate executable from AgentCore, so it wrapped the cua
//! server by re-execing itself (`sidecar --cua-proxy -- <command>`) and
//! piping JSON-RPC through the child. The Rust harness already owns the
//! MCP client, so the same interception runs *inside*
//! [`McpPool::call_result`](crate::mcp::McpPool) for the server whose id is
//! exactly [`CUA_SERVER_ID`]: the policy decision, the local error replies,
//! the Codex-style `_meta` decoration, the audit records and the
//! repeat-failure guard all happen inline before/after the real
//! `tools/call`. This is cleaner (no proxy process, no double serialization)
//! and equivalent decision-for-decision. Consequences of the adaptation,
//! each falling back to the Swift's own failure path rather than guessing:
//!
//! - **PID selection fails closed.** The Swift resolves
//!   `apps {"select": PID}` through `NSRunningApplication` (bundle id,
//!   localized name, bundle URL). The harness has no AppKit bridge, so
//!   [`target_for_pid`] returns `None` and the call is denied with the
//!   Swift's exact "could not identify the running app for PID" message —
//!   the same reply the Swift gives when identification fails.
//! - **App identity is enriched with bundle identifiers.** The Swift
//!   enriches targets with bundle identifiers from `Info.plist` (via
//!   `NSWorkspace` / `NSRunningApplication`). Without an AppKit bridge
//!   the harness reads `Contents/Info.plist` directly (XML plists only —
//!   binary plists fall back to name variants) and indexes the standard
//!   `/Applications` roots, so a rule keyed by bundle id matches a target
//!   launched by display name and vice versa. PID selection remains
//!   fail-closed (see above).
//! - **A `cua_driver` server is never unenforced.** The Swift fell back to
//!   a raw stdio connection when its own proxy binary was not executable;
//!   the in-process gate has no such loophole. A missing policy config
//!   reproduces the Swift's missing-env default (`decodePolicy(nil)`:
//!   default allow, no rules, audit off) instead of bypassing the gate.
//!
//! Audit records go to `<store>/engine/cua-audit.jsonl` — the Swift's
//! `EngineHome.directory/cua-audit.jsonl` — one JSON object per line with
//! sorted keys (`app`, `decision`, `reason`, `timestamp`, `tool`), values
//! scrubbed by [`redact`]. Audit failures are swallowed exactly like the
//! Swift's ("audit failure must never break the tool call").

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{SecondsFormat, Utc};
use serde_json::{json, Map, Value};
use vibe_protocol::{ComputerUseAccess, ComputerUseAppRule, ComputerUseSettings};

/// The MCP server id whose tool calls this gate wraps
/// (Swift `EnginePreferences.serverConfig`: `spec.id == "cua_driver"`).
pub const CUA_SERVER_ID: &str = "cua_driver";

/// At most this many per-app rules
/// (Swift `EnginePreferences.maxComputerUseApps = 60`).
pub const MAX_COMPUTER_USE_APPS: usize = 60;

/// Swift's prompt/tool label for the wrapped server
/// (`CuaProxy` uses the literal "cua_driver" in its refusal message).
const CUA_LABEL: &str = "cua_driver";

// ───────────────────────────── settings validation ─────────────────────────────

/// Validate and normalise a per-app computer-use policy from the desk:
/// bounded rules, one outcome per app (first wins), trimmed identifiers
/// without control characters (Swift
/// `EnginePreferences.validatedComputerUse`).
pub fn validate_computer_use(
    settings: &ComputerUseSettings,
) -> Result<ComputerUseSettings, String> {
    if settings.apps.len() > MAX_COMPUTER_USE_APPS {
        return Err(format!(
            "at most {MAX_COMPUTER_USE_APPS} computer-use app rules"
        ));
    }
    let mut seen = HashSet::new();
    let mut rules = Vec::new();
    for rule in &settings.apps {
        let app = rule.app.trim();
        if app.is_empty()
            || app.chars().count() > 200
            || app.chars().any(|c| c < ' ' || c == '\u{7f}')
        {
            return Err("computer-use app rule must name an app (1–200 characters)".into());
        }
        if seen.insert(app.to_lowercase()) {
            rules.push(ComputerUseAppRule {
                app: app.to_string(),
                access: rule.access,
            });
        }
    }
    Ok(ComputerUseSettings {
        default_app_access: settings.default_app_access,
        apps: rules,
    })
}

// ───────────────────────────── secret redaction ─────────────────────────────

/// High-confidence credential redaction for the audit trail — port of
/// `SecretRedactor.redact` (mirroring `src/modules/protocol/redact.ts`):
/// only well-known token shapes are replaced so ordinary prose, source and
/// tool output stay intact. Not applied to live tool output.
pub fn redact(text: &str) -> String {
    struct Rule {
        pattern: &'static str,
        replacement: &'static str,
    }
    // Patterns are the Swift's, verbatim; `(?i)` stands in for the
    // case-insensitive option on the Bearer rule.
    const RULES: &[Rule] = &[
        Rule {
            pattern: r"(?i)(\bBearer\s+)[A-Za-z0-9._~+/-]{16,}=*",
            replacement: "${1}[REDACTED:bearer]",
        },
        Rule {
            pattern: r"\bsk-(?:(?:proj|ant|live)-)?[A-Za-z0-9_-]{12,}\b",
            replacement: "[REDACTED:api-key]",
        },
        Rule {
            pattern: r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b",
            replacement: "[REDACTED:github-token]",
        },
        Rule {
            pattern: r"\bxox[abeprs]-[A-Za-z0-9-]{10,}\b",
            replacement: "[REDACTED:slack-token]",
        },
        Rule {
            pattern: r"https://hooks\.slack\.com/services/[A-Za-z0-9/_-]+",
            replacement: "[REDACTED:slack-webhook]",
        },
        Rule {
            pattern: r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            replacement: "[REDACTED:aws-access-key]",
        },
        Rule {
            pattern: r"\bAIza[0-9A-Za-z_-]{35}\b",
            replacement: "[REDACTED:google-api-key]",
        },
    ];
    static COMPILED: std::sync::OnceLock<Vec<(regex::Regex, &'static str)>> =
        std::sync::OnceLock::new();
    let rules = COMPILED.get_or_init(|| {
        RULES
            .iter()
            .filter_map(|rule| {
                regex::Regex::new(rule.pattern)
                    .ok()
                    .map(|regex| (regex, rule.replacement))
            })
            .collect()
    });
    let mut output = text.to_string();
    for (regex, replacement) in rules {
        output = regex.replace_all(&output, *replacement).to_string();
    }
    output
}

// ───────────────────────────── targets ─────────────────────────────

/// One addressable GUI app: a display label plus every identifier spelling
/// a rule may match on (Swift `CuaProxy.Target`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub label: String,
    pub identifiers: HashSet<String>,
}

/// The identifier spellings of one app name: trimmed, inner whitespace
/// collapsed, lowercased, and without the `.app` suffix as an extra key
/// (Swift `CuaProxy.variants`).
pub fn variants(raw: &str) -> HashSet<String> {
    // Swift trims with .whitespacesAndNewlines (Unicode), then collapses
    // ASCII `\s+` runs to a single space, then lowercases.
    let cleaned = raw
        .trim()
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if cleaned.is_empty() {
        return HashSet::new();
    }
    let mut out = HashSet::from([cleaned.clone()]);
    if let Some(base) = cleaned.strip_suffix(".app") {
        out.insert(base.to_string());
    }
    out
}

fn expand_tilde(raw: &str) -> String {
    if raw == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| raw.to_string());
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    raw.to_string()
}

/// Read the string-valued entries of an XML `Info.plist` (Swift
/// `PropertyListSerialization` over `Contents/Info.plist`). Binary plists
/// (`bplist00`) are not parsed — the bundle falls back to name variants
/// only, the same fail-soft the Swift gets when its plist read fails.
fn read_info_plist_values(path: &Path) -> Option<HashMap<String, String>> {
    let bytes = std::fs::read(path).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    if !text.trim_start().starts_with("<?xml") {
        return None;
    }
    let mut values = HashMap::new();
    let mut rest = text;
    while let Some(key_pos) = rest.find("<key>") {
        let after_key = &rest[key_pos + "<key>".len()..];
        let Some(key_end) = after_key.find("</key>") else {
            break;
        };
        let key = &after_key[..key_end];
        let after_value = &after_key[key_end + "</key>".len()..];
        let Some(string_pos) = after_value.find("<string>") else {
            rest = after_value;
            continue;
        };
        // Only a `<string>` immediately after the key counts; anything else
        // (array/dict/int) is skipped.
        let between = &after_value[..string_pos];
        if !between.trim().is_empty() {
            rest = after_value;
            continue;
        }
        let value_start = string_pos + "<string>".len();
        let Some(value_end) = after_value[value_start..].find("</string>") else {
            break;
        };
        let value = unescape_xml(&after_value[value_start..value_start + value_end]);
        if !value.is_empty() {
            values.insert(key.to_string(), value);
        }
        rest = &after_value[value_start + value_end + "</string>".len()..];
    }
    Some(values)
}

fn unescape_xml(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Identifiers for one app bundle (Swift `CuaProxy.identifiers(forBundleURL:)`):
/// the bundle file name, any extras, and the Info.plist keys
/// `CFBundleIdentifier` / `CFBundleName` / `CFBundleDisplayName` /
/// `CFBundleExecutable` — all normalized through [`variants`].
fn identifiers_for_bundle_url(path: &Path, extra: &[String]) -> HashSet<String> {
    let mut names: Vec<String> = Vec::new();
    if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
        if !stem.is_empty() {
            names.push(stem.to_string());
        }
    }
    names.extend(extra.iter().cloned());
    if let Some(values) = read_info_plist_values(&path.join("Contents/Info.plist")) {
        for key in [
            "CFBundleIdentifier",
            "CFBundleName",
            "CFBundleDisplayName",
            "CFBundleExecutable",
        ] {
            if let Some(value) = values.get(key) {
                if !value.is_empty() {
                    names.push(value.clone());
                }
            }
        }
    }
    let mut out = HashSet::new();
    for name in names {
        out.extend(variants(&name));
    }
    out
}

/// Build the installed-app index (Swift `CuaProxy.installedApps`): every
/// `*.app` under the given roots, indexed by every variant of its label and
/// every identifier spelling. First root wins on collisions.
fn build_installed_index(roots: &[PathBuf]) -> HashMap<String, Target> {
    let mut by_name: HashMap<String, Target> = HashMap::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("app") {
                continue;
            }
            let Some(label) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let identifiers = identifiers_for_bundle_url(&path, &[]);
            let target = Target {
                label: label.to_string(),
                identifiers: identifiers.clone(),
            };
            for key in variants(label) {
                by_name.entry(key).or_insert_with(|| target.clone());
            }
            for key in identifiers {
                by_name.entry(key).or_insert_with(|| target.clone());
            }
        }
    }
    by_name
}

/// The installed-app index over the standard macOS roots (Swift parity:
/// `/Applications`, `/Applications/Utilities`, `/System/Applications`,
/// `/System/Applications/Utilities`, `~/Applications`), built once.
fn installed_index() -> &'static HashMap<String, Target> {
    static INDEX: std::sync::OnceLock<HashMap<String, Target>> = std::sync::OnceLock::new();
    INDEX.get_or_init(|| {
        let mut roots = vec![
            PathBuf::from("/Applications"),
            PathBuf::from("/Applications/Utilities"),
            PathBuf::from("/System/Applications"),
            PathBuf::from("/System/Applications/Utilities"),
        ];
        if let Ok(home) = std::env::var("HOME") {
            roots.push(PathBuf::from(home).join("Applications"));
        }
        build_installed_index(&roots)
    })
}

/// Resolve a launch-by-name (or bundle-id spelling) against the installed
/// index (Swift `installedApp(named:)` + `NSWorkspace` bundle-id lookup —
/// the index is keyed by both name variants and identifiers).
fn installed_app(named: &str) -> Option<Target> {
    for key in variants(named) {
        if let Some(target) = installed_index().get(&key) {
            return Some(target.clone());
        }
    }
    None
}

/// Resolve a launch-by-name into a policy target (Swift
/// `CuaProxy.target(forApp:)`): absolute bundle paths that exist use the
/// bundle file name plus Info.plist identifiers; known installed apps
/// resolve through the installed index (name or bundle id); everything
/// else falls back to the trimmed spelling's name variants.
pub fn target_for_app(raw: &str) -> Target {
    let trimmed = raw.trim();
    let expanded = expand_tilde(trimmed);
    if expanded.starts_with('/') {
        let path = Path::new(&expanded);
        if path.exists() {
            let label = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .filter(|stem| !stem.is_empty())
                .unwrap_or(trimmed)
                .to_string();
            let mut identifiers = identifiers_for_bundle_url(path, &[]);
            identifiers.extend(variants(trimmed));
            return Target { label, identifiers };
        }
    }
    if let Some(found) = installed_app(trimmed) {
        return found;
    }
    Target {
        label: trimmed.to_string(),
        identifiers: variants(trimmed),
    }
}

/// Resolve a select-by-PID into a policy target. The Swift proxy asks
/// `NSRunningApplication` (bundle id, localized name, bundle URL); the
/// in-process harness has no AppKit bridge, so every PID takes the Swift's
/// own failure path for an unidentifiable app — deny, never guess.
pub fn target_for_pid(_pid: i64) -> Option<Target> {
    None
}

// ───────────────────────────── decisions ─────────────────────────────

/// One policy decision for a `tools/call` (Swift `CuaProxy.Decision`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub allowed: bool,
    pub reason: Option<String>,
    pub target: Option<Target>,
}

/// Swift `CuaProxy.intValue`: JSON numbers only — integers directly,
/// finite doubles truncated toward zero inside the Int64 range. (The
/// Swift's NSNumber bridging also let `true` decode as 1; the Rust keeps
/// booleans out of PID positions, which only ever deny here anyway.)
fn int_value(raw: Option<&Value>) -> Option<i64> {
    let Value::Number(number) = raw? else {
        return None;
    };
    if let Some(value) = number.as_i64() {
        return Some(value);
    }
    let value = number.as_f64()?;
    if !value.is_finite() || value < i64::MIN as f64 || value > i64::MAX as f64 {
        return None;
    }
    Some(value as i64)
}

/// Swift `CuaProxy.boolValue`: booleans, the strings "true"/"1"/"yes"
/// (case-insensitive), and non-zero numbers.
fn bool_value(raw: Option<&Value>) -> bool {
    match raw {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(text)) => matches!(
            text.to_lowercase().as_str(),
            "true" | "1" | "yes"
        ),
        Some(Value::Number(number)) => number.as_f64().map(|v| v != 0.0).unwrap_or(false),
        _ => false,
    }
}

/// Apply the per-app policy to one cua tool call, updating the selected
/// app (Swift `CuaProxy.evaluate`). Unknown cua tools follow the selected
/// app's policy rather than bypassing it.
pub fn evaluate(
    tool: &str,
    arguments: &Value,
    policy: &ComputerUseSettings,
    selected_app: &mut Option<Target>,
) -> Decision {
    match tool {
        "apps" => {
            if let Some(launch) = arguments
                .get("launch")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|launch| !launch.is_empty())
            {
                let target = target_for_app(launch);
                let decision = decide(Some(&target), policy);
                if decision.allowed {
                    *selected_app = Some(target);
                }
                return decision;
            }
            if let Some(pid) = arguments.get("select").and_then(|raw| int_value(Some(raw))) {
                // `target_for_pid` is the NSRunningApplication seam: it
                // resolves nothing in-process yet, so PID selection takes
                // the Swift's own unidentifiable-PID deny — never a guess.
                return match target_for_pid(pid) {
                    Some(target) => {
                        let decision = decide(Some(&target), policy);
                        if decision.allowed {
                            *selected_app = Some(target);
                        }
                        decision
                    }
                    None => Decision {
                        allowed: false,
                        reason: Some(format!(
                            "could not identify the running app for PID {pid}"
                        )),
                        target: None,
                    },
                };
            }
            // Listing apps is read-only and does not select a target.
            Decision {
                allowed: true,
                reason: None,
                target: selected_app.clone(),
            }
        }
        "computer" => {
            if bool_value(arguments.get("stop")) {
                *selected_app = None;
                return Decision {
                    allowed: true,
                    reason: None,
                    target: None,
                };
            }
            decide(selected_app.as_ref(), policy)
        }
        "browser" => {
            if let Some(app) = arguments
                .get("app")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|app| !app.is_empty())
            {
                let target = target_for_app(app);
                return decide(Some(&target), policy);
            }
            if let Some(pid) = arguments.get("pid").and_then(|raw| int_value(Some(raw))) {
                // Same NSRunningApplication seam as `apps select`: deny
                // with the Swift's message rather than guess the browser.
                return match target_for_pid(pid) {
                    Some(target) => decide(Some(&target), policy),
                    None => Decision {
                        allowed: false,
                        reason: Some(format!("could not identify the browser for PID {pid}")),
                        target: None,
                    },
                };
            }
            decide(selected_app.as_ref(), policy)
        }
        _ => decide(selected_app.as_ref(), policy),
    }
}

/// Swift `CuaProxy.decide`: first matching per-app rule wins (the desk
/// deduplicates names, so at most one rule can match), else the default.
fn decide(target: Option<&Target>, policy: &ComputerUseSettings) -> Decision {
    let Some(target) = target else {
        if policy.default_app_access == ComputerUseAccess::Allow {
            return Decision {
                allowed: true,
                reason: None,
                target: None,
            };
        }
        return Decision {
            allowed: false,
            reason: Some(
                "no allowed app is selected; call cua_driver__apps with select or launch for an app on the allow-list"
                    .into(),
            ),
            target: None,
        };
    };
    for rule in &policy.apps {
        let rule_keys = variants(&rule.app);
        if !rule_keys.is_disjoint(&target.identifiers) {
            let allowed = rule.access == ComputerUseAccess::Allow;
            return Decision {
                allowed,
                reason: (!allowed)
                    .then(|| format!("{} is denied by the app rule '{}'", target.label, rule.app)),
                target: Some(target.clone()),
            };
        }
    }
    let allowed = policy.default_app_access == ComputerUseAccess::Allow;
    Decision {
        allowed,
        reason: (!allowed).then(|| {
            format!(
                "{} is not on the allow-list (default app access is deny)",
                target.label
            )
        }),
        target: Some(target.clone()),
    }
}

// ───────────────────────────── the gate ─────────────────────────────

/// Desk-supplied policy for one session's cua server: the validated
/// `computerUse` settings plus the audit log path
/// (`<store>/engine/cua-audit.jsonl`). The Swift carried the same two as
/// the `VIBECODE2_CUA_POLICY` / `VIBECODE2_CUA_AUDIT` env vars on the
/// proxy-wrapped server config.
#[derive(Debug, Clone)]
pub struct CuaPolicyConfig {
    pub policy: ComputerUseSettings,
    pub audit_path: PathBuf,
}

#[derive(Default)]
struct GateState {
    selected_app: Option<Target>,
    /// (signature, message) of the last failed call — the repeat-failure
    /// guard (Swift `Tracker.lastFailure`).
    last_failure: Option<(String, String)>,
    /// Audit rows that could not be written since the last successful
    /// write (W9): the swallow stays on the call path (Swift parity),
    /// but drops are counted and surfaced instead of invisible.
    dropped_audit_rows: u64,
}

/// The in-process stand-in for the `vibecode2-cua-proxy` child: policy
/// enforcement, audit and repeat-failure guard for one `cua_driver`
/// connection. Held by [`crate::mcp::McpPool`] and consulted on the
/// `tools/call` path.
pub struct CuaGate {
    policy: ComputerUseSettings,
    audit_path: Option<PathBuf>,
    state: Mutex<GateState>,
}

impl CuaGate {
    pub fn new(policy: ComputerUseSettings, audit_path: Option<PathBuf>) -> Self {
        Self {
            policy,
            audit_path,
            state: Mutex::new(GateState::default()),
        }
    }

    pub fn policy(&self) -> &ComputerUseSettings {
        &self.policy
    }

    /// Intercepts one `tools/call` (Swift `CuaProxy.processLine` for the
    /// computer-use mode): repeat-refusal check, policy decision, audit,
    /// and — when forwarded — the Codex-style `_meta` decoration.
    ///
    /// * `Ok(Some(signature))` — forward; the caller reports the outcome
    ///   back via [`Self::observe_outcome`] with the returned signature.
    /// * `Err(text)` — locally denied; `text` is the full model-facing
    ///   reply (the Swift's `localErrorReply` body).
    pub fn process_call(&self, tool: &str, params: &mut Value) -> Result<Option<String>, String> {
        // Swift: arguments missing or not an object → empty dictionary.
        let arguments = params
            .get("arguments")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let signature = call_signature(tool, &arguments);

        {
            let state = self.lock();
            if let Some((last, message)) = state.last_failure.as_ref() {
                if last == &signature {
                    let reason = format!(
                        "Refusing to repeat the identical {CUA_LABEL} `{tool}` call that just failed. Last error: {message}. Take a fresh observation or change the action instead."
                    );
                    drop(state);
                    self.audit_event(tool, "", "deny", &reason);
                    return Err(reason);
                }
            }
        }

        let decision = {
            let mut state = self.lock();
            evaluate(tool, &arguments, &self.policy, &mut state.selected_app)
        };

        if !decision.allowed {
            let reason = decision
                .reason
                .as_deref()
                .unwrap_or("denied by VibeCode2 computer-use policy");
            let text = format!(
                "Denied by VibeCode2 computer-use policy: {reason}. Change Settings → Computer → App access policy if this app should be allowed."
            );
            self.audit_decision(tool, &decision);
            self.record_failure(&signature, &text);
            return Err(text);
        }

        self.audit_decision(tool, &decision);
        // Codex-compatible surface for runtimes that read confirmation
        // policies from MCP request metadata. cua-driver ignores unknown
        // `_meta` keys.
        let mut meta = params
            .get("_meta")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut app_meta = Map::new();
        app_meta.insert("decision".into(), json!("allow"));
        app_meta.insert(
            "defaultAppAccess".into(),
            json!(access_wire(self.policy.default_app_access)),
        );
        if let Some(target) = decision.target.as_ref() {
            app_meta.insert("app".into(), json!(target.label));
        }
        meta.insert("vibecode2/computerUse".into(), Value::Object(app_meta));
        meta.insert("confirmation_policies".into(), json!({ "computer_use": "allow" }));
        if let Some(object) = params.as_object_mut() {
            object.insert("_meta".into(), Value::Object(meta));
        }
        Ok(Some(signature))
    }

    /// Records a tool-call outcome for the repeat-failure guard (Swift
    /// `Tracker.observe`): a failure stores the redacted, one-line,
    /// 240-char message; a success clears the guard. `signature` is the
    /// value [`Self::process_call`] returned for the forwarded call.
    pub fn observe_outcome(&self, signature: Option<&str>, failed: bool, message: &str) {
        let Some(signature) = signature else {
            return;
        };
        let mut state = self.lock();
        if failed {
            let one_line = one_line(&redact(message));
            state.last_failure = Some((signature.to_string(), one_line.chars().take(240).collect()));
        } else {
            state.last_failure = None;
        }
    }

    /// Swift `Tracker.recordLocalFailure` (denials store the full text).
    fn record_failure(&self, signature: &str, message: &str) {
        self.lock().last_failure = Some((signature.to_string(), message.to_string()));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        // A poisoned lock only ever means a panic while holding it; the
        // gate state is best-effort policy bookkeeping, so recover.
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Swift `CuaProxy.audit(_:tool:decision:)`.
    fn audit_decision(&self, tool: &str, decision: &Decision) {
        let app = decision
            .target
            .as_ref()
            .map(|target| target.label.as_str())
            .unwrap_or("");
        let outcome = if decision.allowed { "allow" } else { "deny" };
        let reason = decision.reason.as_deref().unwrap_or("");
        self.audit_write(tool, app, outcome, reason);
    }

    /// Swift `CuaProxy.auditEvent` (proxy start, repeat refusals).
    pub fn audit_event(&self, tool: &str, app: &str, decision: &str, reason: &str) {
        self.audit_write(tool, app, decision, reason);
    }

    /// Audit rows dropped since the last successful write (W9).
    pub fn dropped_audit_rows(&self) -> u64 {
        self.state
            .lock()
            .map(|state| state.dropped_audit_rows)
            .unwrap_or(0)
    }

    /// Best-effort audit write (Swift: "audit failure must never break
    /// the tool call"). Failures are counted in [`GateState::dropped_audit_rows`]
    /// and surfaced as a marker row on the next successful write, so a
    /// silent audit gap never looks like a clean trail.
    fn audit_write(&self, tool: &str, app: &str, decision: &str, reason: &str) {
        let Some(path) = self.audit_path.as_deref() else {
            // No-policy gate (no audit path): every row is dropped —
            // count it instead of letting the invisibility be total.
            if let Ok(mut state) = self.state.lock() {
                state.dropped_audit_rows += 1;
            }
            return;
        };
        if !write_audit_line(path, tool, app, decision, reason) {
            if let Ok(mut state) = self.state.lock() {
                state.dropped_audit_rows += 1;
            }
            return;
        }
        let dropped = self
            .state
            .lock()
            .map(|mut state| std::mem::take(&mut state.dropped_audit_rows))
            .unwrap_or(0);
        if dropped > 0 {
            let _ = write_audit_line(
                path,
                tool,
                app,
                "audit-dropped",
                &format!("{dropped} audit rows could not be written"),
            );
        }
    }
}

/// Swift `CuaProxy.callSignature`: `tool\0` + canonical JSON with sorted
/// keys (serde_json's default map ordering).
fn call_signature(tool: &str, arguments: &Value) -> String {
    let canonical = serde_json::to_string(arguments)
        .unwrap_or_else(|_| arguments.to_string());
    format!("{tool}\u{0}{canonical}")
}

/// Swift `Tracker.observe`'s one-line normalization: newlines to spaces,
/// then space/tab runs collapsed to single spaces.
fn one_line(message: &str) -> String {
    message
        .replace('\n', " ")
        .split([' ', '\t'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn access_wire(access: ComputerUseAccess) -> &'static str {
    match access {
        ComputerUseAccess::Allow => "allow",
        ComputerUseAccess::Deny => "deny",
    }
}

/// Appends one audit record (Swift `CuaProxy.writeAudit`): sorted keys,
/// string values scrubbed by [`redact`], one JSON line. Returns whether
/// the row landed (W9: callers count drops instead of swallowing them
/// silently); audit failures still never break the tool call.
fn write_audit_line(path: &Path, tool: &str, app: &str, decision: &str, reason: &str) -> bool {
    let entry = json!({
        "timestamp": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "tool": tool,
        "app": app,
        "decision": decision,
        "reason": redact(reason),
    });
    let Ok(line) = serde_json::to_string(&entry) else {
        return false;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return false;
    };
    use std::io::Write;
    writeln!(file, "{line}").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy(default: ComputerUseAccess, apps: &[(&str, ComputerUseAccess)]) -> ComputerUseSettings {
        ComputerUseSettings {
            default_app_access: default,
            apps: apps
                .iter()
                .map(|(app, access)| ComputerUseAppRule {
                    app: app.to_string(),
                    access: *access,
                })
                .collect(),
        }
    }

    fn evaluate_call(
        gate: &CuaGate,
        tool: &str,
        arguments: Value,
    ) -> Result<Option<String>, String> {
        let mut params = json!({ "name": tool, "arguments": arguments });
        let outcome = gate.process_call(tool, &mut params);
        // Mirror the pool's contract: a forwarded call's (here always
        // successful) outcome clears the single-slot repeat guard.
        if let Ok(Some(signature)) = outcome.as_ref() {
            gate.observe_outcome(Some(signature), false, "ok");
        }
        outcome
    }

    // ── policy decisions (mirroring CuaProxy's evaluate/decide) ──

    #[test]
    fn default_allow_with_per_app_deny() {
        let gate = CuaGate::new(
            policy(ComputerUseAccess::Allow, &[("Safari", ComputerUseAccess::Deny)]),
            None,
        );
        // The deny rule overrides the default-allow.
        let denied = evaluate_call(&gate, "apps", json!({"launch": "Safari"})).unwrap_err();
        assert!(denied.contains("Denied by VibeCode2 computer-use policy"));
        assert!(denied.contains("Safari is denied by the app rule 'Safari'"), "{denied}");
        // The denial text points the user at the setting.
        assert!(denied.contains("Change Settings → Computer → App access policy"));
        // A denied launch does not select the app.
        let state = gate.lock();
        assert!(state.selected_app.is_none());
        drop(state);
        // Unlisted apps fall through to the default.
        let allowed = evaluate_call(&gate, "apps", json!({"launch": "Calculator"})).unwrap();
        assert!(allowed.is_some());
        let state = gate.lock();
        assert_eq!(state.selected_app.as_ref().unwrap().label, "Calculator");
        drop(state);
        // With a selection, computer actions follow it (allowed here).
        assert!(evaluate_call(&gate, "computer", json!({})).is_ok());
        // Without a selection the default-allow also permits `computer`.
        let bare = CuaGate::new(policy(ComputerUseAccess::Allow, &[]), None);
        assert!(evaluate_call(&bare, "computer", json!({})).is_ok());
    }

    #[test]
    fn default_deny_with_per_app_allow() {
        let gate = CuaGate::new(
            policy(ComputerUseAccess::Deny, &[("Calculator", ComputerUseAccess::Allow)]),
            None,
        );
        // No selection + default deny → the Swift's guidance message.
        let blocked = evaluate_call(&gate, "computer", json!({})).unwrap_err();
        assert!(
            blocked.contains("no allowed app is selected; call cua_driver__apps with select or launch for an app on the allow-list"),
            "{blocked}"
        );
        // The allow rule overrides the default-deny.
        assert!(evaluate_call(&gate, "apps", json!({"launch": "Calculator"})).is_ok());
        assert!(evaluate_call(&gate, "computer", json!({})).is_ok());
        // Anything else is off the allow-list.
        let off = evaluate_call(&gate, "apps", json!({"launch": "Safari"})).unwrap_err();
        assert!(off.contains("Safari is not on the allow-list (default app access is deny)"), "{off}");
        // `computer stop` clears the selection and is always allowed.
        assert!(evaluate_call(&gate, "computer", json!({"stop": true})).is_ok());
        let blocked = evaluate_call(&gate, "computer", json!({})).unwrap_err();
        assert!(blocked.contains("no allowed app is selected"));
    }

    #[test]
    fn per_app_rules_beat_the_default_in_both_directions() {
        // One policy exercising both override directions: rules win over
        // the default regardless of which way it points.
        let gate = CuaGate::new(
            policy(
                ComputerUseAccess::Deny,
                &[
                    ("Calculator", ComputerUseAccess::Allow),
                    ("Notes", ComputerUseAccess::Deny),
                ],
            ),
            None,
        );
        assert!(evaluate_call(&gate, "apps", json!({"launch": "Calculator"})).is_ok());
        let by_rule = evaluate_call(&gate, "apps", json!({"launch": "Notes"})).unwrap_err();
        assert!(by_rule.contains("denied by the app rule 'Notes'"), "{by_rule}");
        let by_default = evaluate_call(&gate, "apps", json!({"launch": "Reminders"})).unwrap_err();
        assert!(by_default.contains("not on the allow-list"), "{by_default}");
    }

    #[test]
    fn rule_matching_uses_the_swift_name_variants() {
        // variants(): lowercase, `.app` suffix optional, whitespace collapsed.
        let gate = CuaGate::new(
            policy(ComputerUseAccess::Deny, &[(" safari.app ", ComputerUseAccess::Allow)]),
            None,
        );
        assert!(evaluate_call(&gate, "apps", json!({"launch": "Safari"})).is_ok());
        assert!(evaluate_call(&gate, "apps", json!({"launch": "safari"})).is_ok());
        assert!(evaluate_call(&gate, "apps", json!({"launch": "SAFARI"})).is_ok());
        // A rule named without the suffix still matches a `.app` launch.
        let other = CuaGate::new(
            policy(ComputerUseAccess::Deny, &[("Notes", ComputerUseAccess::Allow)]),
            None,
        );
        assert!(evaluate_call(&other, "apps", json!({"launch": "Notes.app"})).is_ok());
    }

    #[test]
    fn pid_selection_fails_closed_and_listing_is_read_only() {
        let gate = CuaGate::new(policy(ComputerUseAccess::Allow, &[]), None);
        // The harness cannot identify running apps (no AppKit bridge): PID
        // selection denies with the Swift's own unidentifiable-PID message.
        let pid = evaluate_call(&gate, "apps", json!({"select": 4242})).unwrap_err();
        assert!(
            pid.contains("could not identify the running app for PID 4242"),
            "{pid}"
        );
        let browser_pid = evaluate_call(&gate, "browser", json!({"pid": 17})).unwrap_err();
        assert!(browser_pid.contains("could not identify the browser for PID 17"), "{browser_pid}");
        // Listing apps stays allowed even under default-deny.
        let strict = CuaGate::new(policy(ComputerUseAccess::Deny, &[]), None);
        assert!(evaluate_call(&strict, "apps", json!({})).is_ok());
        // Unknown cua tools follow the selected app, never bypass policy.
        let locked = CuaGate::new(
            policy(ComputerUseAccess::Deny, &[("Calculator", ComputerUseAccess::Allow)]),
            None,
        );
        let unknown = evaluate_call(&locked, "screen", json!({})).unwrap_err();
        assert!(unknown.contains("no allowed app is selected"), "{unknown}");
        assert!(evaluate_call(&locked, "apps", json!({"launch": "Calculator"})).is_ok());
        assert!(evaluate_call(&locked, "screen", json!({})).is_ok());
        // browser with an explicit app runs the same decision.
        let denied_browser = evaluate_call(&locked, "browser", json!({"app": "Safari"})).unwrap_err();
        assert!(denied_browser.contains("not on the allow-list"), "{denied_browser}");
    }

    #[test]
    fn meta_decoration_matches_the_swift_shape() {
        let gate = CuaGate::new(
            policy(ComputerUseAccess::Deny, &[("Calculator", ComputerUseAccess::Allow)]),
            None,
        );
        let mut params = json!({
            "name": "apps",
            "arguments": {"launch": "Calculator", "focus": true}
        });
        gate.process_call("apps", &mut params).unwrap();
        let meta = &params["_meta"];
        assert_eq!(meta["vibecode2/computerUse"]["decision"], "allow");
        assert_eq!(meta["vibecode2/computerUse"]["defaultAppAccess"], "deny");
        assert_eq!(meta["vibecode2/computerUse"]["app"], "Calculator");
        assert_eq!(meta["confirmation_policies"]["computer_use"], "allow");
        // An existing _meta map is preserved, not replaced.
        let mut with_meta = json!({
            "name": "apps",
            "arguments": {"launch": "Calculator"},
            "_meta": {"progressToken": 7}
        });
        gate.process_call("apps", &mut with_meta).unwrap();
        assert_eq!(with_meta["_meta"]["progressToken"], 7);
        assert_eq!(with_meta["_meta"]["vibecode2/computerUse"]["app"], "Calculator");
    }

    // ── repeat-failure guard (Swift Tracker) ──

    #[test]
    fn identical_failed_retry_is_refused_with_the_last_error() {
        let gate = CuaGate::new(policy(ComputerUseAccess::Allow, &[]), None);
        // The gate only marks a failure once the pool reports the outcome
        // (Swift's Tracker.observe on the response line). `computer` with
        // the same arguments twice → refusal; changed arguments pass.
        let mut params = json!({"name": "computer", "arguments": {"actions": []}});
        let signature = gate.process_call("computer", &mut params).unwrap();
        gate.observe_outcome(signature.as_deref(), true, "cua exploded\nbadly\tagain");
        let refused = evaluate_call(&gate, "computer", json!({"actions": []})).unwrap_err();
        assert!(
            refused.contains(
                "Refusing to repeat the identical cua_driver `computer` call that just failed. Last error: cua exploded badly again. Take a fresh observation or change the action instead."
            ),
            "{refused}"
        );
        // A changed call is not refused...
        assert!(evaluate_call(&gate, "computer", json!({"actions": [{"key": "enter"}]})).is_ok());
        // ...and a reported success on the same signature clears the guard.
        let mut params = json!({"name": "computer", "arguments": {"actions": []}});
        let signature = gate.process_call("computer", &mut params).unwrap();
        gate.observe_outcome(signature.as_deref(), false, "fine");
        assert!(evaluate_call(&gate, "computer", json!({"actions": []})).is_ok());
        // A local denial also arms the guard (recordLocalFailure), and the
        // refusal then quotes the denial text. (A deny rule is needed —
        // this gate's default is allow.)
        let denying = CuaGate::new(
            policy(ComputerUseAccess::Allow, &[("Safari", ComputerUseAccess::Deny)]),
            None,
        );
        let _ = evaluate_call(&denying, "apps", json!({"launch": "Safari"}));
        let denied_again = evaluate_call(&denying, "apps", json!({"launch": "Safari"})).unwrap_err();
        assert!(denied_again.contains("Refusing to repeat the identical cua_driver `apps` call"), "{denied_again}");
        assert!(denied_again.contains("Denied by VibeCode2 computer-use policy"), "{denied_again}");
    }

    // ── audit records ──

    #[test]
    fn audit_write_failures_are_counted_not_swallowed() {
        // W9: an unwritable audit path must not break the call, but the
        // drop is now counted instead of invisible.
        let gate = CuaGate::new(
            policy(ComputerUseAccess::Allow, &[]),
            Some(PathBuf::from("/proc/definitely/not/writable/cua-audit.jsonl")),
        );
        gate.audit_event("apps", "Safari", "allow", "test");
        assert_eq!(gate.dropped_audit_rows(), 1);
    }

    #[test]
    fn no_policy_gate_counts_audit_rows_as_dropped() {
        // W9: the missing-env default (audit_path: None) used to drop
        // every row silently. Drops are counted now.
        let gate = CuaGate::new(policy(ComputerUseAccess::Allow, &[]), None);
        gate.audit_event("apps", "Safari", "allow", "test");
        gate.audit_event("apps", "Safari", "deny", "test");
        assert_eq!(gate.dropped_audit_rows(), 2);
    }

    #[test]
    fn audit_recovery_writes_a_dropped_marker_row() {
        // W9: after drops, the next successful write surfaces how many
        // rows were lost instead of looking like a clean trail.
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("audit");
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        }
        let gate = CuaGate::new(
            policy(ComputerUseAccess::Allow, &[]),
            Some(dir.join("cua-audit.jsonl")),
        );
        gate.audit_event("apps", "Safari", "allow", "first");
        gate.audit_event("apps", "Safari", "allow", "second");
        assert_eq!(gate.dropped_audit_rows(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        gate.audit_event("apps", "Safari", "allow", "third");
        assert_eq!(gate.dropped_audit_rows(), 0);
        let contents = std::fs::read_to_string(dir.join("cua-audit.jsonl")).unwrap();
        assert!(contents.contains("\"decision\":\"audit-dropped\""), "{contents}");
        assert!(contents.contains("2 audit rows could not be written"), "{contents}");
        assert!(contents.contains("\"reason\":\"third\""), "{contents}");
    }

    #[test]
    fn audit_jsonl_record_shape_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let audit = dir.path().join("engine").join("cua-audit.jsonl");
        let gate = CuaGate::new(
            policy(ComputerUseAccess::Deny, &[("Calculator", ComputerUseAccess::Allow)]),
            Some(audit.clone()),
        );
        gate.audit_event("_proxy", "python3", "start", "/mock/cua-driver.py");
        // Denied call: target label + rule reason.
        let _ = evaluate_call(&gate, "apps", json!({"launch": "Safari"}));
        // Allowed call: target label, empty reason.
        let _ = evaluate_call(&gate, "apps", json!({"launch": "Calculator"}));
        let text = std::fs::read_to_string(&audit).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
            .collect();
        assert_eq!(lines.len(), 3);
        let start = &lines[0];
        assert_eq!(start["tool"], "_proxy");
        assert_eq!(start["app"], "python3");
        assert_eq!(start["decision"], "start");
        assert_eq!(start["reason"], "/mock/cua-driver.py");
        let deny = &lines[1];
        assert_eq!(deny["tool"], "apps");
        assert_eq!(deny["app"], "Safari");
        assert_eq!(deny["decision"], "deny");
        assert!(deny["reason"].as_str().unwrap().contains("not on the allow-list"));
        let allow = &lines[2];
        assert_eq!(allow["decision"], "allow");
        assert_eq!(allow["app"], "Calculator");
        assert_eq!(allow["reason"], "");
        // Sorted keys, exactly the Swift field set.
        let keys: Vec<&str> = lines[1]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["app", "decision", "reason", "timestamp", "tool"]);
        assert!(
            lines[1]["timestamp"].as_str().unwrap().ends_with('Z'),
            "ISO8601 UTC timestamp"
        );
    }

    #[test]
    fn audit_redacts_credentials_but_never_breaks_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let audit = dir.path().join("audit.jsonl");
        let gate = CuaGate::new(policy(ComputerUseAccess::Allow, &[]), Some(audit.clone()));
        gate.audit_event("computer", "Terminal", "allow", "ran Bearer abcdefABCDEF12345 token");
        let text = std::fs::read_to_string(&audit).unwrap();
        assert!(text.contains("[REDACTED:bearer]"), "{text}");
        assert!(!text.contains("abcdefABCDEF12345"), "{text}");
        // A read-only directory swallows the write error instead of failing.
        let gate = CuaGate::new(
            policy(ComputerUseAccess::Allow, &[]),
            Some(PathBuf::from("/proc/definitely/not/writable/cua-audit.jsonl")),
        );
        gate.audit_event("computer", "Terminal", "allow", "still fine");
        assert!(evaluate_call(&gate, "apps", json!({})).is_ok());
    }

    // ── SecretRedactor port ──

    #[test]
    fn redact_matches_the_swift_token_shapes() {
        assert_eq!(
            redact("Authorization: Bearer abcdefghijklmnop"),
            "Authorization: Bearer [REDACTED:bearer]"
        );
        // Short token-like runs are left alone (16+ chars required).
        assert_eq!(redact("Bearer short"), "Bearer short");
        assert_eq!(redact("key sk-proj-1234567890abcDEF"), "key [REDACTED:api-key]");
        assert_eq!(
            redact("token ghp_0123456789abcdefghijklmn"),
            "token [REDACTED:github-token]"
        );
        assert_eq!(
            redact("secret github_pat_0123456789abcdefghij"),
            "secret [REDACTED:github-token]"
        );
        assert_eq!(
            redact("slack xoxb-1234567890abcdef"),
            "slack [REDACTED:slack-token]"
        );
        assert_eq!(
            redact("hook https://hooks.slack.com/services/T000/B000/XYZ"),
            "hook [REDACTED:slack-webhook]"
        );
        assert_eq!(
            redact("aws AKIAABCDEFGHIJKLMNOP"),
            "aws [REDACTED:aws-access-key]"
        );
        assert_eq!(
            redact("google AIza0123456789abcdefghijklmnopqrstuvwxy"),
            "google [REDACTED:google-api-key]"
        );
        // Ordinary source and prose stay intact.
        assert_eq!(redact("src/main.rs"), "src/main.rs");
        assert_eq!(redact(""), "");
    }

    // ── settings validation ──

    #[test]
    fn validate_computer_use_bounds_dedupes_and_normalizes() {
        let settings = ComputerUseSettings {
            default_app_access: ComputerUseAccess::Deny,
            apps: vec![
                ComputerUseAppRule { app: "  Calculator  ".into(), access: ComputerUseAccess::Allow },
                ComputerUseAppRule { app: "calculator".into(), access: ComputerUseAccess::Deny },
                ComputerUseAppRule { app: "Notes.app".into(), access: ComputerUseAccess::Deny },
            ],
        };
        let validated = validate_computer_use(&settings).unwrap();
        assert_eq!(validated.default_app_access, ComputerUseAccess::Deny);
        assert_eq!(validated.apps.len(), 2, "first spelling wins, case-insensitive dedupe");
        assert_eq!(validated.apps[0].app, "Calculator");
        assert_eq!(validated.apps[0].access, ComputerUseAccess::Allow);
        assert_eq!(validated.apps[1].app, "Notes.app");

        // >60 rules rejected with the Swift message.
        let mut apps = Vec::new();
        for index in 0..61 {
            apps.push(ComputerUseAppRule { app: format!("App{index}"), access: ComputerUseAccess::Allow });
        }
        let error = validate_computer_use(&ComputerUseSettings {
            default_app_access: ComputerUseAccess::Allow,
            apps,
        })
        .unwrap_err();
        assert_eq!(error, "at most 60 computer-use app rules");

        // Empty and control-character names rejected.
        for bad in ["", "  ", "bad\u{1}name", "x\u{7f}"] {
            let error = validate_computer_use(&ComputerUseSettings {
                default_app_access: ComputerUseAccess::Allow,
                apps: vec![ComputerUseAppRule { app: bad.into(), access: ComputerUseAccess::Allow }],
            })
            .unwrap_err();
            assert_eq!(error, "computer-use app rule must name an app (1–200 characters)");
        }
        // Over-200-character names rejected.
        let error = validate_computer_use(&ComputerUseSettings {
            default_app_access: ComputerUseAccess::Allow,
            apps: vec![ComputerUseAppRule { app: "a".repeat(201), access: ComputerUseAccess::Allow }],
        })
        .unwrap_err();
        assert_eq!(error, "computer-use app rule must name an app (1–200 characters)");
        // Exactly 60 rules pass.
        let apps = (0..60)
            .map(|index| ComputerUseAppRule { app: format!("App{index}"), access: ComputerUseAccess::Allow })
            .collect();
        assert!(validate_computer_use(&ComputerUseSettings {
            default_app_access: ComputerUseAccess::Allow,
            apps,
        })
        .is_ok());
    }
    // ── T7: bundle-id enrichment ──

    fn fixture_app(root: &Path, name: &str, bundle_id: &str, display: &str) -> PathBuf {
        let bundle = root.join(format!("{name}.app"));
        let contents = bundle.join("Contents");
        std::fs::create_dir_all(&contents).unwrap();
        std::fs::write(
            contents.join("Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleDisplayName</key>
    <string>{display}</string>
    <key>CFBundleName</key>
    <string>{name}</string>
</dict>
</plist>
"#
            ),
        )
        .unwrap();
        bundle
    }

    #[test]
    fn bundle_path_launch_enriches_identifiers_from_info_plist() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = fixture_app(temp.path(), "Foo", "com.example.Foo", "Foo App");
        let target = target_for_app(&bundle.to_string_lossy());
        assert_eq!(target.label, "Foo");
        assert!(target.identifiers.contains("com.example.foo"), "{:?}", target.identifiers);
        assert!(target.identifiers.contains("foo app"), "{:?}", target.identifiers);
        assert!(target.identifiers.contains("foo"), "{:?}", target.identifiers);
    }

    #[test]
    fn installed_index_resolves_by_name_and_by_bundle_id() {
        let temp = tempfile::tempdir().unwrap();
        fixture_app(temp.path(), "Foo", "com.example.Foo", "Foo App");
        let index = build_installed_index(&[temp.path().to_path_buf()]);
        let by_name = index.get("foo").expect("index by name");
        assert_eq!(by_name.label, "Foo");
        assert!(by_name.identifiers.contains("com.example.foo"));
        let by_id = index.get("com.example.foo").expect("index by bundle id");
        assert_eq!(by_id.label, "Foo");
    }

    #[test]
    fn deny_rule_keyed_by_bundle_id_blocks_a_name_launch() {
        // T7 chain: a Deny rule written as a bundle id must block a launch
        // spelled by display name — the identifier enrichment makes the
        // rule keys and target identifiers intersect.
        let temp = tempfile::tempdir().unwrap();
        let bundle = fixture_app(temp.path(), "Foo", "com.example.Foo", "Foo App");
        let target = target_for_app(&bundle.to_string_lossy());
        let policy = policy(
            ComputerUseAccess::Allow,
            &[("com.example.Foo", ComputerUseAccess::Deny)],
        );
        let decision = decide(Some(&target), &policy);
        assert!(!decision.allowed, "bundle-id Deny rule must block the launch");
        assert!(decision
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("com.example.Foo")),
            "{:?}",
            decision.reason
        );
    }

    #[test]
    fn binary_plist_falls_back_to_name_variants_only() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("Bar.app");
        let contents = bundle.join("Contents");
        std::fs::create_dir_all(&contents).unwrap();
        std::fs::write(contents.join("Info.plist"), b"bplist00binary").unwrap();
        let target = target_for_app(&bundle.to_string_lossy());
        assert_eq!(target.label, "Bar");
        assert!(target.identifiers.contains("bar"));
        // No identifier came from the unparsed binary plist.
        assert!(!target
            .identifiers
            .iter()
            .any(|id| id.contains("com.example") || id.contains("binary")));
    }
}
