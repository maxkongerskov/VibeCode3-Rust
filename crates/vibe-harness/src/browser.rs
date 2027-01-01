//! Isolated-browser tools — `browser_navigate`, `browser_snapshot`,
//! `browser_click`, `browser_type` — plus the browsing policy that gates
//! them.
//!
//! Ported from AgentCore's `BrowserUse` layer (`BrowserUseTools.swift`,
//! `BrowserUseRuntime.swift`: tool names, schemas, `.network` permission
//! and result texts) and the Swift sidecar's Phase 9 enforcement point
//! (`vibecode2-headless/Browser.swift`: `BrowserPolicy`,
//! `SessionBrowserDriver`). Not desktop computer-use. Not cloud. Not
//! phone/LAN remote.
//!
//! # HONEST GAP — closed at the shell: the host webview driver
//!
//! The sidecar drives an off-screen, non-persistent `WKWebView`
//! (`WebBox` in `Browser.swift`). That host is AppKit/WebKit and cannot
//! live in the harness. [`BrowserDriver`] is the seam instead: the Tauri
//! shell injects a real driver through
//! [`HarnessSession::set_browser_driver`](crate::engine::HarnessSession::set_browser_driver)
//! when the project's browsing switch is on — the shell's
//! `src-tauri/src/browser.rs` ships `WryBrowserDriver`, the wry/WKWebView
//! port of `SessionBrowserDriver` + `WebBox` (hidden `WebviewWindow`,
//! the same snapshot/click/type JS, the same navigation allow-list gate,
//! the same per-mutation approval rows and TOCTOU revalidation). **Until
//! a driver is injected, every browser tool call still fails closed with
//! the explicit no-driver error** (Swift
//! `BrowserUseToolSupport.denyNoDriver`). Nothing fakes a navigation,
//! snapshot or mutation result — a tool that cannot drive a page says
//! so.
//!
//! # KNOWN GAP — the Swift subresource fence is not ported (T5)
//!
//! The Swift sidecar installed a `WKContentRuleList` on its webview
//! (`Browser.swift`: "block everything by default, then ignore-previous-
//! rules for each allowed host — a page on an allowed host cannot fetch,
//! image, or script another host"). **The Rust driver (wry) has no
//! content-rule API, so that fence does not exist here.** The allow-list
//! gates *navigations* only (main frame and iframes, via wry's
//! `on_navigation`): once a page on an allowed host is loaded, its own
//! JavaScript — or scripts the driver injects — can `fetch`, XHR,
//! `WebSocket` or beacon to **any** host, including off-list, local and
//! metadata addresses, with no `browser.visit` row and none of the
//! local-address refusal below applying. Treat every allowed page as
//! network-unconfined; do not browse pages that can run attacker-
//! controlled script while secrets are reachable. The tool schema says
//! the same thing so the model is not misled.
//!
//! # Layering (and the one deliberate merge)
//!
//! Swift splits the work: AgentCore's four tools only check that a host
//! driver exists, and the sidecar's `SessionBrowserDriver` enforces the
//! policy, raises `browser.visit` events and walks the approval desk. The
//! Rust harness merges the *portable* half of the driver — policy checks
//! and visit events — into the tool layer, so **any** injected driver is
//! automatically fenced and a refusal never reaches it:
//!
//!   • `browser_navigate` consults the policy first (enabled, then the
//!     host allow-list) exactly like `SessionBrowserDriver.navigate`, and
//!     raises a `browser.visit` line for allowed AND refused navigations.
//!   • The mutation verbs check `enabled` at the tool layer; the loaded
//!     page's host allow-list check, the per-mutation `approval.requested`
//!     row and the TOCTOU revalidation stay with the injected driver (the
//!     sidecar's driver does them against its own webview state — a
//!     refused host never becomes an approval row).
//!   • Policy timing: the sidecar re-reads the policy on every call; the
//!     harness snapshots it at turn start like every other setting, so a
//!     Settings change lands on the next turn.
//!
//! Local/private addresses are refused before anything loads
//! ([`blocks_local_address`], the sidecar's port of AgentCore's
//! `FetchURLTool.isBlocked`), even when someone managed to put one on the
//! allow-list. **This refusal — like the allow-list itself — applies to
//! navigations only**; see the known gap above: in-page subresource
//! requests never pass through it.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;
use vibe_protocol::{BrowserSettings, EventMessage};

use crate::tools::{arg_opt_str, ToolOutcome, ToolRuntime};

/// At most this many hosts per project (sidecar
/// `EnginePreferences.maxBrowserHosts`).
pub const MAX_BROWSER_HOSTS: usize = 60;

/// AgentCore `BrowserUseToolNames.all` — the four verbs this module owns.
pub const BROWSER_TOOL_NAMES: [&str; 4] = [
    "browser_navigate",
    "browser_snapshot",
    "browser_click",
    "browser_type",
];

/// Whether `name` is one of the four browser verbs.
pub fn is_browser_tool_name(name: &str) -> bool {
    BROWSER_TOOL_NAMES.contains(&name)
}

/// Offer gate shared by the engine loop and subagent children (sidecar
/// `EnginePreferences.effectiveExplicit` + AgentCore's `browserUseEnabled`
/// master switch): the verbs are catalogued, but the model is offered them
/// only in a project whose browsing switch is on — and a verb the user
/// switched off stays off.
pub fn tool_offered(name: &str, disabled: &HashSet<String>, browser_enabled: bool) -> bool {
    !disabled.contains(name) && (!is_browser_tool_name(name) || browser_enabled)
}

/* ───────────────────────────── errors ───────────────────────────── */

/// Why the browser refused or failed (sidecar `BrowserError`). Every
/// message lands inside the tool error the model sees
/// (`<tool> failed closed: <reason>`), so each one says what did not
/// happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserError {
    Off,
    InvalidURL(String),
    HostNotAllowed(String),
    Denied(String),
    NotLoaded,
    Superseded,
    Timeout,
    MissingElement(String),
    Rules(String),
    Javascript(String),
}

impl BrowserError {
    /// The exact sidecar wording (`BrowserError.errorDescription`).
    pub fn message(&self) -> String {
        match self {
            BrowserError::Off => "browsing is not allowed for this project".into(),
            BrowserError::InvalidURL(raw) => format!("not an http(s) URL: {raw}"),
            BrowserError::HostNotAllowed(host) => format!(
                "host {} is not on this project's browsing allow-list; nothing was loaded",
                if host.is_empty() { "(none)" } else { host }
            ),
            BrowserError::Denied(action) => {
                format!("the user denied {action} — nothing happened on the page")
            }
            BrowserError::NotLoaded => "no page loaded — call browser_navigate first".into(),
            BrowserError::Superseded => "superseded by a newer navigation".into(),
            BrowserError::Timeout => "navigation timed out".into(),
            BrowserError::MissingElement(selector) => format!("no element matching {selector}"),
            BrowserError::Rules(reason) | BrowserError::Javascript(reason) => reason.clone(),
        }
    }
}

impl std::fmt::Display for BrowserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for BrowserError {}

/* ─────────────────────────── the driver seam ─────────────────────── */

/// Page state after a load settles (AgentCore `BrowserPageState`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserPageState {
    pub url: String,
    pub title: String,
}

/// A read of the loaded page (AgentCore `BrowserSnapshot`): title, URL,
/// visible text and a short list of clickable CSS selectors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserSnapshot {
    pub url: String,
    pub title: String,
    pub text: String,
    pub clickable: String,
}

/// What the four browser tools consume from the host (AgentCore
/// `BrowserUseDriver`, implemented by the sidecar's
/// `SessionBrowserDriver` over an off-screen `WKWebView`). Implementations
/// own the loaded page: navigate loads, snapshot reads, click/type mutate.
///
/// An implementation is the sidecar's `SessionBrowserDriver` analogue, so
/// it must keep enforcing against its own page state: the allow-list for
/// the *loaded* page's host on snapshot/click/type, the per-mutation
/// `approval.requested` row through the interaction desk, and the
/// element/generation revalidation after the user answers. The tool layer
/// can only check what the call arguments carry.
#[async_trait::async_trait]
pub trait BrowserDriver: Send + Sync {
    /// Load `url` (already policy-checked http(s)) and return the settled
    /// page state.
    async fn navigate(&self, url: &str) -> Result<BrowserPageState, BrowserError>;
    /// Read the loaded page. Fails with [`BrowserError::NotLoaded`] when
    /// nothing is loaded.
    async fn snapshot(&self) -> Result<BrowserSnapshot, BrowserError>;
    /// Click the element matching the CSS selector.
    async fn click(&self, selector: &str) -> Result<(), BrowserError>;
    /// Type `text` into the element matching the CSS selector.
    async fn type_text(&self, selector: &str, text: &str) -> Result<(), BrowserError>;
}

/// In-memory driver for tests (AgentCore `RecordingBrowserUseDriver`):
/// loads nothing, reaches no network, answers from canned fields so the
/// tools' policy/event behaviour can be exercised without a webview.
/// `fail_with` makes every call fail with that error instead.
#[derive(Default)]
pub struct RecordingBrowserDriver {
    state: std::sync::Mutex<RecordingBrowserState>,
}

/// The canned fields [`RecordingBrowserDriver`] answers from.
#[derive(Debug, Clone)]
pub struct RecordingBrowserState {
    /// Current page URL (starts as `about:blank`, like the Swift fake).
    pub current_url: String,
    pub title: String,
    pub text: String,
    pub clickable: String,
    pub navigated: Vec<String>,
    pub clicks: Vec<String>,
    pub typed: Vec<(String, String)>,
    pub fail_with: Option<BrowserError>,
}

impl Default for RecordingBrowserState {
    fn default() -> Self {
        Self {
            current_url: "about:blank".into(),
            title: String::new(),
            text: String::new(),
            clickable: String::new(),
            navigated: Vec::new(),
            clicks: Vec::new(),
            typed: Vec::new(),
            fail_with: None,
        }
    }
}

impl RecordingBrowserDriver {
    /// A driver answering with the given page title/text/clickable list.
    pub fn with_page(title: &str, text: &str, clickable: &str) -> Self {
        Self {
            state: std::sync::Mutex::new(RecordingBrowserState {
                title: title.into(),
                text: text.into(),
                clickable: clickable.into(),
                ..RecordingBrowserState::default()
            }),
        }
    }

    /// A driver whose every call fails with `error`.
    pub fn failing(error: BrowserError) -> Self {
        Self {
            state: std::sync::Mutex::new(RecordingBrowserState {
                fail_with: Some(error),
                ..RecordingBrowserState::default()
            }),
        }
    }

    /// A snapshot of the recorded calls and canned page.
    pub fn state(&self) -> RecordingBrowserState {
        self.state.lock().map(|state| state.clone()).unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl BrowserDriver for RecordingBrowserDriver {
    async fn navigate(&self, url: &str) -> Result<BrowserPageState, BrowserError> {
        let mut state = self.state.lock().expect("recording browser driver");
        if let Some(error) = state.fail_with.clone() {
            return Err(error);
        }
        state.navigated.push(url.to_string());
        state.current_url = url.to_string();
        if state.title.is_empty() {
            state.title = url.to_string();
        }
        Ok(BrowserPageState {
            url: state.current_url.clone(),
            title: state.title.clone(),
        })
    }

    async fn snapshot(&self) -> Result<BrowserSnapshot, BrowserError> {
        let state = self.state.lock().expect("recording browser driver");
        if let Some(error) = state.fail_with.clone() {
            return Err(error);
        }
        Ok(BrowserSnapshot {
            url: state.current_url.clone(),
            title: state.title.clone(),
            text: state.text.clone(),
            clickable: state.clickable.clone(),
        })
    }

    async fn click(&self, selector: &str) -> Result<(), BrowserError> {
        let mut state = self.state.lock().expect("recording browser driver");
        if let Some(error) = state.fail_with.clone() {
            return Err(error);
        }
        state.clicks.push(selector.to_string());
        Ok(())
    }

    async fn type_text(&self, selector: &str, text: &str) -> Result<(), BrowserError> {
        let mut state = self.state.lock().expect("recording browser driver");
        if let Some(error) = state.fail_with.clone() {
            return Err(error);
        }
        state.typed.push((selector.to_string(), text.to_string()));
        Ok(())
    }
}

/// What the four tools need at dispatch time: the project's browsing
/// policy plus the injected host driver (Swift `BrowserUseRuntime.driver()`
/// plus the policy the sidecar's driver re-reads; the harness snapshots
/// both at turn start). `driver: None` — no host installed — makes every
/// browser tool fail closed with the no-driver error; the Tauri shell's
/// wry/WKWebView driver is the implementation that fills the slot (see
/// the module docs).
#[derive(Clone, Default)]
pub struct BrowserContext {
    pub policy: BrowserPolicy,
    pub driver: Option<Arc<dyn BrowserDriver>>,
}

/* ─────────────────────────── the policy ─────────────────────────── */

/// The project's browsing policy (sidecar `BrowserPolicy`), fail-closed by
/// construction: `enabled == false` or an empty list allows nothing, only
/// an exact hostname match counts (no wildcards, no subdomain match), and
/// a loopback/private literal is never allowed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowserPolicy {
    pub enabled: bool,
    pub allowed_hosts: Vec<String>,
}

impl BrowserPolicy {
    pub fn disabled() -> Self {
        Self::default()
    }

    /// From the project's (already validated) settings: normalises,
    /// dedupes and sorts the host list so the same policy always compares
    /// equal. Invalid entries are skipped, never fatal — settings were
    /// validated on the way in (sidecar `BrowserPolicy.init`).
    pub fn from_settings(settings: &BrowserSettings) -> Self {
        let mut seen = HashSet::new();
        let mut hosts: Vec<String> = Vec::new();
        for raw in &settings.allowed_hosts {
            if let Some(host) = normalized_host(raw) {
                if seen.insert(host.clone()) {
                    hosts.push(host);
                }
            }
        }
        hosts.sort();
        Self {
            enabled: settings.enabled,
            allowed_hosts: hosts,
        }
    }

    /// Exact-host allow-list check (sidecar `BrowserPolicy.allows`): the
    /// host must be non-empty, on the list, and not a local/private
    /// address.
    pub fn allows(&self, host: Option<&str>) -> bool {
        if !self.enabled {
            return false;
        }
        let Some(raw) = host else { return false };
        let host = raw.to_lowercase();
        if host.is_empty() || blocks_local_address(&host) {
            return false;
        }
        self.allowed_hosts.iter().any(|allowed| allowed == &host)
    }
}

/// The loopback/private-address rule (sidecar
/// `BrowserPolicy.blocksLocalAddress`, the same rule AgentCore's
/// `browser_navigate` applies before the driver is called): loopback
/// names/literals, IPv4 private ranges, IPv4-mapped IPv6 and numeric
/// compact IPv4 never load, even when someone listed them.
pub fn blocks_local_address(host: &str) -> bool {
    let mut h = host.to_lowercase();
    if h.starts_with('[') && h.ends_with(']') && h.len() >= 2 {
        h = h[1..h.len() - 1].to_string();
    }
    while h.ends_with('.') {
        h.pop();
    }
    if h.is_empty() || h == "localhost" || h == "0" || h == "::1" {
        return true;
    }
    if let Some(rest) = h.strip_prefix("::ffff:") {
        return blocks_local_address(rest);
    }
    if let Some(rest) = h.strip_prefix("0:0:0:0:0:ffff:") {
        return blocks_local_address(rest);
    }
    if !h.contains('.') && !h.contains(':') {
        if let Ok(n) = h.parse::<u32>() {
            let dotted = format!(
                "{}.{}.{}.{}",
                (n >> 24) & 0xff,
                (n >> 16) & 0xff,
                (n >> 8) & 0xff,
                n & 0xff
            );
            return blocks_local_address(&dotted);
        }
    }
    for prefix in ["127.", "10.", "192.168.", "169.254.", "0."] {
        if h.starts_with(prefix) {
            return true;
        }
    }
    if h.starts_with("172.") {
        let second = h.split('.').nth(1);
        if let Some(second) = second.and_then(|part| part.parse::<i64>().ok()) {
            if (16..=31).contains(&second) {
                return true;
            }
        }
    }
    false
}

/// A hostname as the allow-list stores it (sidecar
/// `EnginePreferences.normalizedHost`): trimmed, lowercased, valid labels
/// only — or `None`.
pub fn normalized_host(raw: &str) -> Option<String> {
    let host = raw.trim().to_lowercase();
    if is_host_name(&host) {
        Some(host)
    } else {
        None
    }
}

/// The sidecar's hostname rule (`EnginePreferences.isHostName`): 1–253
/// characters of `[a-z0-9.-]`, labels of at most 63, no empty label, no
/// leading or trailing hyphen. Digits are allowed (the local-address rule
/// handles numeric hosts separately).
pub fn is_host_name(name: &str) -> bool {
    if name.is_empty() || name.chars().count() > 253 {
        return false;
    }
    let mut label_length = 0usize;
    let mut previous = '.';
    for ch in name.chars() {
        if ch == '.' || ch == '-' {
            // A label cannot be empty, cannot start or end with a hyphen,
            // and is at most 63 characters.
            if label_length == 0 || (ch == '.' && previous == '-') {
                return false;
            }
            if ch == '.' {
                label_length = 0;
            } else {
                label_length += 1;
            }
        } else if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            label_length += 1;
        } else {
            return false;
        }
        if label_length > 63 {
            return false;
        }
        previous = ch;
    }
    label_length > 0 && previous != '-'
}

/// Validate and normalise a browsing policy from the desk (sidecar
/// `EnginePreferences.validatedBrowser`): at most [`MAX_BROWSER_HOSTS`]
/// hostnames, each normalised, deduplicated and sorted so the same list
/// always compares equal. One bad host refuses the whole value — a
/// half-saved allow-list is worse than none.
pub fn validated_browser_settings(settings: &BrowserSettings) -> Result<BrowserSettings, String> {
    if settings.allowed_hosts.len() > MAX_BROWSER_HOSTS {
        return Err(format!("at most {MAX_BROWSER_HOSTS} browser hosts"));
    }
    let mut seen = HashSet::new();
    let mut hosts: Vec<String> = Vec::new();
    for raw in &settings.allowed_hosts {
        let Some(host) = normalized_host(raw) else {
            return Err(format!("not a browser hostname: {raw}"));
        };
        if seen.insert(host.clone()) {
            hosts.push(host);
        }
    }
    hosts.sort();
    Ok(BrowserSettings {
        enabled: settings.enabled,
        allowed_hosts: hosts,
    })
}

/* ─────────────────────────── URL parsing ─────────────────────────── */

/// The pieces of an absolute URL the tools need. Foundation's `URL` does
/// this in Swift; the harness carries no URL crate, so this is the
/// minimal authority parse: scheme, lowercase host, port stripped, IPv6
/// brackets kept (the local-address rule strips them itself). An empty
/// host parses (like `http://`) — the driver-level check refuses it.
struct ParsedUrl {
    scheme: String,
    host: String,
}

fn parse_absolute_url(raw: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = raw.split_once("://")?;
    let mut scheme_chars = scheme.chars();
    let first = scheme_chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !scheme_chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')) {
        return None;
    }
    // The authority ends at the first path/query/fragment separator;
    // spaces and control characters never parse.
    let authority: &str = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.chars().any(|ch| ch <= ' ') {
        return None;
    }
    // Strip userinfo (user:pass@host), then the port.
    let hostport = authority.rsplit_once('@').map(|(_, host)| host).unwrap_or(authority);
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        let end = rest.find(']')?;
        format!("[{}]", &rest[..end])
    } else {
        hostport.split(':').next().unwrap_or("").to_string()
    };
    Some(ParsedUrl {
        scheme: scheme.to_ascii_lowercase(),
        host: host.to_lowercase(),
    })
}

/* ─────────────────────────── the tools ───────────────────────────── */

/// Swift `BrowserUseToolSupport.extras`: honest metadata on every browser
/// tool result, refusal or not.
fn with_browser_extras(mut outcome: ToolOutcome) -> ToolOutcome {
    outcome.extras.insert("kind".into(), "this-mac".into());
    outcome.extras.insert("surface".into(), "this-mac-webview".into());
    outcome.extras.insert("cloud".into(), "false".into());
    outcome.extras.insert("remote".into(), "false".into());
    outcome.extras.insert("computer_use".into(), "false".into());
    outcome
}

/// Swift `BrowserUseToolSupport.denyNoDriver` — the honest gap made
/// explicit: without a host webview driver nothing loads, and nothing is
/// faked.
fn deny_no_driver() -> ToolOutcome {
    ToolOutcome::error(
        "browser use failed closed: no this-Mac browser host is installed (WKWebView in the \
         app). Not cloud. Not computer-use of the desktop. Not phone/LAN remote.",
    )
}

/// Emit one `browser.visit` line (sidecar `SessionBrowserDriver.record`):
/// every navigation the tools attempt raises exactly one — allowed and
/// refused alike — for the transcript info row and the desk's browse log.
fn record_visit(
    runtime: &ToolRuntime,
    url: &str,
    host: &str,
    title: &str,
    ok: bool,
    detail: Option<String>,
) {
    let event = EventMessage::BrowserVisit {
        id: Uuid::new_v4().to_string(),
        url: url.to_string(),
        host: host.to_string(),
        title: title.to_string(),
        ok,
        detail,
    };
    // W8: the visit row is durable evidence — append it to a per-session
    // JSONL alongside the live emit (the cua-audit pattern), so a refused
    // navigation never vanishes when the emit fails. The write is
    // best-effort like the Swift audit log (a journal failure must not
    // break the tool call), but failures are logged, never swallowed.
    let path = runtime
        .store_dir
        .join("engine")
        .join(format!("browser-visits-{}.jsonl", runtime.conversation_id));
    if let Ok(line) = serde_json::to_string(&event) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            Ok(mut file) => {
                use std::io::Write;
                if let Err(error) = writeln!(file, "{line}") {
                    eprintln!(
                        "browser visit journal append failed for {}: {error}",
                        path.display()
                    );
                }
            }
            Err(error) => {
                eprintln!(
                    "browser visit journal open failed for {}: {error}",
                    path.display()
                );
            }
        }
    }
    runtime.sink.emit(event);
}

/// `browser_navigate` (AgentCore `BrowserNavigateTool` + the sidecar
/// driver's policy/event enforcement, merged — see the module docs).
pub async fn tool_browser_navigate(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    with_browser_extras(navigate_inner(runtime, args).await)
}

async fn navigate_inner(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    // Fail closed before anything else when no host driver is connected.
    let Some(driver) = runtime.browser.driver.clone() else {
        return deny_no_driver();
    };
    let trimmed = arg_opt_str(args, "url").unwrap_or("").trim().to_string();
    // Tool layer (AgentCore BrowserNavigateTool): absolute http(s) only.
    let Some(parsed) = parse_absolute_url(&trimmed) else {
        return ToolOutcome::error(
            "browser_navigate: requires an absolute http:// or https:// URL",
        );
    };
    if parsed.scheme != "http" && parsed.scheme != "https" {
        return ToolOutcome::error(
            "browser_navigate: requires an absolute http:// or https:// URL",
        );
    }
    // Tool layer (AgentCore FetchURLTool.isBlocked): local/private
    // addresses never load. No visit event — nothing was attempted on a
    // page.
    if !parsed.host.is_empty() && blocks_local_address(&parsed.host) {
        return ToolOutcome::error(format!(
            "browser use failed closed: refusing '{trimmed}' — local or private addresses are \
             blocked. Isolated this-Mac browser, not a LAN remote."
        ));
    }
    // Driver layer (SessionBrowserDriver.navigate): policy first, so a
    // Settings change lands before anything loads. The off-refusal raises
    // a visit line like every other refusal.
    let policy = &runtime.browser.policy;
    let requested_host = parsed.host;
    if !policy.enabled {
        let reason = BrowserError::Off.message();
        record_visit(runtime, &trimmed, &requested_host, "", false, Some(reason.clone()));
        return ToolOutcome::error(format!("browser_navigate failed closed: {reason}"));
    }
    if requested_host.is_empty() {
        return ToolOutcome::error(format!(
            "browser_navigate failed closed: {}",
            BrowserError::InvalidURL(trimmed.clone()).message()
        ));
    }
    if !policy.allows(Some(&requested_host)) {
        let error = BrowserError::HostNotAllowed(requested_host.clone());
        record_visit(runtime, &trimmed, &requested_host, "", false, Some(error.message()));
        return ToolOutcome::error(format!("browser_navigate failed closed: {}", error.message()));
    }
    match driver.navigate(&trimmed).await {
        Ok(page) => {
            // The visit line reports the settled page (sidecar record()):
            // final URL, host parsed from it, real title.
            let final_host = parse_absolute_url(&page.url)
                .filter(|parsed| !parsed.host.is_empty())
                .map(|parsed| parsed.host)
                .unwrap_or_else(|| requested_host.clone());
            record_visit(runtime, &page.url, &final_host, &page.title, true, None);
            ToolOutcome::ok(format!(
                "browser_navigate ok on this Mac (isolated webview, not cloud): {} — {}",
                page.title, page.url
            ))
        }
        Err(error) => {
            // Refused-visit line for the failed load. The sidecar reports
            // the previously loaded page's title here; the driver trait
            // does not expose page state, so the title is empty — the
            // detail carries what went wrong.
            record_visit(runtime, &trimmed, &requested_host, "", false, Some(error.message()));
            ToolOutcome::error(format!("browser_navigate failed closed: {}", error.message()))
        }
    }
}

/// `browser_snapshot` (AgentCore `BrowserSnapshotTool`).
pub async fn tool_browser_snapshot(runtime: &ToolRuntime, _args: &Value) -> ToolOutcome {
    let Some(driver) = runtime.browser.driver.clone() else {
        return with_browser_extras(deny_no_driver());
    };
    // Driver layer (SessionBrowserDriver.snapshot): the browsing switch
    // gates the read too.
    if !runtime.browser.policy.enabled {
        return with_browser_extras(ToolOutcome::error(format!(
            "browser_snapshot failed closed: {}",
            BrowserError::Off.message()
        )));
    }
    match driver.snapshot().await {
        Ok(snap) => {
            let mut body = format!(
                "browser_snapshot ok on this Mac (isolated webview, not cloud, not \
                 computer-use).\nURL: {}\nTitle: {}\n\nVisible text:\n{}",
                snap.url, snap.title, snap.text
            );
            if !snap.clickable.is_empty() {
                body.push_str(&format!("\n\nClickable:\n{}", snap.clickable));
            }
            with_browser_extras(ToolOutcome::ok(body))
        }
        Err(error) => with_browser_extras(ToolOutcome::error(format!(
            "browser_snapshot failed closed: {}",
            error.message()
        ))),
    }
}

/// `browser_click` (AgentCore `BrowserClickTool`).
pub async fn tool_browser_click(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let Some(driver) = runtime.browser.driver.clone() else {
        return with_browser_extras(deny_no_driver());
    };
    let selector = arg_opt_str(args, "selector").unwrap_or("").trim();
    if selector.is_empty() {
        return with_browser_extras(ToolOutcome::error("browser_click: requires selector"));
    }
    if !runtime.browser.policy.enabled {
        return with_browser_extras(ToolOutcome::error(format!(
            "browser_click failed closed: {}",
            BrowserError::Off.message()
        )));
    }
    match driver.click(selector).await {
        Ok(()) => with_browser_extras(ToolOutcome::ok(format!(
            "browser_click ok on this Mac (isolated webview, not cloud) selector={selector}"
        ))),
        Err(error) => with_browser_extras(ToolOutcome::error(format!(
            "browser_click failed closed: {}",
            error.message()
        ))),
    }
}

/// `browser_type` (AgentCore `BrowserTypeTool`).
pub async fn tool_browser_type(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let Some(driver) = runtime.browser.driver.clone() else {
        return with_browser_extras(deny_no_driver());
    };
    let selector = arg_opt_str(args, "selector").unwrap_or("").trim();
    if selector.is_empty() {
        return with_browser_extras(ToolOutcome::error("browser_type: requires selector"));
    }
    let text = arg_opt_str(args, "text").unwrap_or("");
    if text.is_empty() {
        return with_browser_extras(ToolOutcome::error(
            "browser_type: requires non-empty text",
        ));
    }
    if !runtime.browser.policy.enabled {
        return with_browser_extras(ToolOutcome::error(format!(
            "browser_type failed closed: {}",
            BrowserError::Off.message()
        )));
    }
    match driver.type_text(selector, text).await {
        Ok(()) => with_browser_extras(ToolOutcome::ok(format!(
            "browser_type ok on this Mac (isolated webview, not cloud) selector={selector} \
             chars={}",
            text.chars().count()
        ))),
        Err(error) => with_browser_extras(ToolOutcome::error(format!(
            "browser_type failed closed: {}",
            error.message()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoints::CheckpointStore;
    use crate::engine::{EventSink, HarnessSession, SessionOptions};
    use crate::interaction::InteractionDesk;
    use crate::jobs::BackgroundJobs;
    use crate::tools::execute_tool;
    use crate::subagents::SubagentInputs;
    use std::path::Path;
    use tokio_util::sync::CancellationToken;
    use vibe_protocol::{
        BackendConfig, BackendKind, EngineSettings, ExecutionMode, ModelSpec, ToolState,
    };

    /* ── plumbing ─────────────────────────────────────────────────── */

    #[derive(Default)]
    struct CollectingSink {
        events: std::sync::Mutex<Vec<EventMessage>>,
    }

    impl EventSink for CollectingSink {
        fn emit(&self, event: EventMessage) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Visit {
        url: String,
        host: String,
        title: String,
        ok: bool,
        detail: Option<String>,
    }

    fn visits(sink: &CollectingSink) -> Vec<Visit> {
        sink.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                EventMessage::BrowserVisit {
                    id: _,
                    url,
                    host,
                    title,
                    ok,
                    detail,
                } => Some(Visit {
                    url: url.clone(),
                    host: host.clone(),
                    title: title.clone(),
                    ok: *ok,
                    detail: detail.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    struct TestEnv {
        _workspace: tempfile::TempDir,
        _store: tempfile::TempDir,
        runtime: ToolRuntime,
        sink: Arc<CollectingSink>,
    }

    fn browser_test_env(
        policy: BrowserPolicy,
        driver: Option<Arc<dyn BrowserDriver>>,
    ) -> TestEnv {
        let workspace = tempfile::tempdir().expect("workspace tempdir");
        let store = tempfile::tempdir().expect("store tempdir");
        let sink = Arc::new(CollectingSink::default());
        let runtime = ToolRuntime {
            jobs: Arc::new(BackgroundJobs::new()),
            hooks: Arc::new(crate::hooks::HookDispatcher::empty()),
            mcp: None,
            workspace: workspace.path().to_path_buf(),
            project_root: workspace.path().to_path_buf(),
            main_checkout: None,
            store_dir: store.path().to_path_buf(),
            permission: ExecutionMode::Full,
            sandbox_on: false,
            read_paths: Arc::new(std::sync::Mutex::new(HashSet::new())),
            skills: Arc::new(Vec::new()),
            checkpoints: CheckpointStore::new(store.path(), workspace.path()),
            interaction: Arc::new(InteractionDesk::new()),
            sink: sink.clone(),
            turn_id: "turn-browser-test".into(),
            plan: Arc::new(std::sync::Mutex::new(None)),
            conversation_id: "browser-test-conversation".into(),
            disabled_tools: Arc::new(HashSet::new()),
            skill_gate: Arc::new(crate::skillgate::SkillToolGate::new()),
            subagent: SubagentInputs::default(),
            subagent_depth: 0,
            browser: BrowserContext { policy, driver },
            plan_approval_reviewer: None,
        };
        TestEnv {
            _workspace: workspace,
            _store: store,
            runtime,
            sink,
        }
    }

    fn enabled_policy(hosts: &[&str]) -> BrowserPolicy {
        BrowserPolicy {
            enabled: true,
            allowed_hosts: hosts.iter().map(|host| host.to_string()).collect(),
        }
    }

    fn mock_driver() -> Arc<RecordingBrowserDriver> {
        Arc::new(RecordingBrowserDriver::with_page(
            "Example — docs",
            "Welcome to Example.",
            "1. a — link",
        ))
    }

    async fn call(env: &TestEnv, name: &str, args: &str) -> crate::tools::ToolOutcome {
        let cancel = CancellationToken::new();
        execute_tool(name, args, &env.runtime, &cancel).await
    }

    fn make_session(
        workspace: &Path,
        store: &Path,
        browser: Option<BrowserSettings>,
    ) -> Arc<HarnessSession> {
        HarnessSession::new(SessionOptions {
            session_id: "s-browser-test".into(),
            project_root: workspace.to_path_buf(),
            main_checkout: None,
            backend: BackendConfig {
                kind: BackendKind::Custom,
                base_url: None,
                api_key: None,
            },
            model: ModelSpec {
                id: "mock-model".into(),
                display_name: Some("Mock Model".into()),
                context_length: Some(32_768),
                parameter_count_b: None,
                supports_tools: Some(true),
                supports_thinking: Some(false),
                supports_vision: Some(false),
                family: None,
                quantization: None,
                compatibility: None,
            },
            permission: ExecutionMode::Full,
            effort: None,
            rules: Vec::new(),
            engine: EngineSettings {
                tools: None,
                hooks: None,
                skills: None,
                mcp: None,
                memory: None,
                browser,
                computer_use: None,
            },
            history: None,
            store_dir: store.to_path_buf(),
            sandbox: false,
            sink: Arc::new(CollectingSink::default()),
            client: None,
        })
        .expect("session should construct")
    }

    fn browser_patch(enabled: bool, hosts: &[&str]) -> EngineSettings {
        EngineSettings {
            browser: Some(BrowserSettings {
                enabled,
                allowed_hosts: hosts.iter().map(|host| host.to_string()).collect(),
            }),
            ..serde_engine_defaults()
        }
    }

    fn serde_engine_defaults() -> EngineSettings {
        EngineSettings {
            tools: None,
            hooks: None,
            skills: None,
            mcp: None,
            memory: None,
            browser: None,
            computer_use: None,
        }
    }

    /* ── policy ───────────────────────────────────────────────────── */

    #[test]
    fn policy_disabled_refuses_everything() {
        let disabled = BrowserPolicy::disabled();
        assert!(!disabled.allows(Some("example.com")));
        assert!(!disabled.allows(None));
        // Fail-closed by construction: enabled with an empty list allows
        // nothing either.
        let empty_list = BrowserPolicy {
            enabled: true,
            allowed_hosts: Vec::new(),
        };
        assert!(!empty_list.allows(Some("example.com")));
        // A missing host never matches.
        assert!(!enabled_policy(&["example.com"]).allows(None));
    }

    #[test]
    fn policy_matches_exact_hosts_only() {
        let policy = enabled_policy(&["example.com", "docs.example.org"]);
        assert!(policy.allows(Some("example.com")));
        assert!(policy.allows(Some("EXAMPLE.COM")));
        assert!(!policy.allows(Some("www.example.com")), "no subdomain match");
        assert!(!policy.allows(Some("example.org")));
        assert!(!policy.allows(Some("")));
        // Wildcards are not hostnames, so they can never be listed — and a
        // local address is refused even when someone managed to list it.
        let with_local_hosts = BrowserPolicy {
            enabled: true,
            allowed_hosts: vec!["127.0.0.1".into(), "localhost".into()],
        };
        assert!(!with_local_hosts.allows(Some("127.0.0.1")));
        assert!(!with_local_hosts.allows(Some("localhost")));
    }

    #[test]
    fn settings_validation_rejects_over_max_and_invalid_hosts() {
        let hosts: Vec<String> = (0..MAX_BROWSER_HOSTS).map(|i| format!("host{i}.example")).collect();
        let ok = validated_browser_settings(&BrowserSettings {
            enabled: true,
            allowed_hosts: hosts.clone(),
        })
        .unwrap();
        assert_eq!(ok.allowed_hosts.len(), MAX_BROWSER_HOSTS);

        let mut too_many = hosts;
        too_many.push("one-more.example".into());
        let error = validated_browser_settings(&BrowserSettings {
            enabled: true,
            allowed_hosts: too_many,
        })
        .unwrap_err();
        assert_eq!(error, "at most 60 browser hosts");

        let error = validated_browser_settings(&BrowserSettings {
            enabled: true,
            allowed_hosts: vec!["example.com".into(), "not a host".into()],
        })
        .unwrap_err();
        assert_eq!(error, "not a browser hostname: not a host");

        let error = validated_browser_settings(&BrowserSettings {
            enabled: true,
            allowed_hosts: vec!["*.example.com".into()],
        })
        .unwrap_err();
        assert_eq!(error, "not a browser hostname: *.example.com");
    }

    #[test]
    fn host_normalization_matches_the_sidecar_rule() {
        // normalized_host: trimmed, lowercased, labels [a-z0-9-].
        assert_eq!(normalized_host("  Example.COM  "), Some("example.com".into()));
        assert_eq!(normalized_host("a-b.example"), Some("a-b.example".into()));
        assert_eq!(normalized_host("127.0.0.1"), Some("127.0.0.1".into()));
        assert_eq!(normalized_host(""), None);
        assert_eq!(normalized_host("ex_ample.com"), None, "underscore");
        assert_eq!(normalized_host("-leading.example"), None);
        assert_eq!(normalized_host("trailing-.example"), None);
        assert_eq!(normalized_host("a..b"), None);
        assert_eq!(normalized_host(".a"), None);
        assert_eq!(normalized_host(&"a".repeat(64)), None, "label > 63");
        assert_eq!(
            normalized_host(&format!("{}.com", "a".repeat(63))),
            Some(format!("{}.com", "a".repeat(63)))
        );
        assert_eq!(normalized_host(&format!("{}.com", "a".repeat(64))), None);

        // validated_browser_settings dedupes (case-insensitively) and sorts.
        let validated = validated_browser_settings(&BrowserSettings {
            enabled: true,
            allowed_hosts: vec![
                " Zeta.example ".into(),
                "zeta.example".into(),
                "Alpha.example".into(),
            ],
        })
        .unwrap();
        assert_eq!(
            validated.allowed_hosts,
            vec!["alpha.example".to_string(), "zeta.example".to_string()]
        );

        // from_settings is lenient about already-validated input but keeps
        // the same normalization.
        let policy = BrowserPolicy::from_settings(&BrowserSettings {
            enabled: true,
            allowed_hosts: vec![" Example.COM ".into()],
        });
        assert_eq!(policy.allowed_hosts, vec!["example.com".to_string()]);
        assert!(policy.allows(Some("example.com")));
    }

    #[test]
    fn local_address_rule_covers_loopback_private_and_mapped_forms() {
        for blocked in [
            "localhost",
            "127.0.0.1",
            "127.1",
            "10.0.0.5",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "0",
            "2130706433", // 127.0.0.1 in compact numeric form
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
            "0:0:0:0:0:ffff:10.0.0.1",
            "172.16.0.1",
            "172.31.255.1",
            "127.0.0.1.",
        ] {
            assert!(blocks_local_address(blocked), "should block {blocked}");
        }
        for allowed in [
            "example.com",
            "172.15.0.1",
            "172.32.0.1",
            "93.184.216.34",
            "[2001:db8::1]",
        ] {
            assert!(!blocks_local_address(allowed), "should allow {allowed}");
        }
    }

    #[test]
    fn browser_verbs_offered_only_while_browsing_enabled() {
        let disabled: HashSet<String> = HashSet::new();
        assert!(!tool_offered("browser_navigate", &disabled, false));
        assert!(!tool_offered("browser_snapshot", &disabled, false));
        assert!(tool_offered("browser_navigate", &disabled, true));
        assert!(tool_offered("read_file", &disabled, false));
        let mut switched_off = HashSet::new();
        switched_off.insert("browser_click".to_string());
        assert!(!tool_offered("browser_click", &switched_off, true));
        assert!(tool_offered("browser_type", &switched_off, true));
    }

    #[test]
    fn catalog_and_schemas_carry_the_four_verbs_with_network_permission() {
        let catalog = crate::tools::tool_catalog();
        for name in BROWSER_TOOL_NAMES {
            assert!(
                catalog.iter().any(|(known, _, _)| *known == name),
                "{name} missing from the catalog"
            );
            assert_eq!(
                crate::tools::permission_for(name),
                Some(crate::permissions::ToolPermissionKind::Network),
                "{name} must keep AgentCore's .network permission"
            );
        }
        let schemas = crate::tools::tool_schemas();
        for name in BROWSER_TOOL_NAMES {
            assert!(
                schemas.iter().any(|schema| schema.name == name),
                "{name} missing from the schemas"
            );
        }
        // T5: the schema must state the known gap honestly — the
        // allow-list gates navigations, not in-page network requests
        // (the Swift's WKContentRuleList subresource fence is not
        // ported; wry has no content-rule API).
        let navigate = schemas
            .iter()
            .find(|schema| schema.name == "browser_navigate")
            .unwrap();
        assert!(
            navigate
                .description
                .contains("gates navigations, not in-page network requests"),
            "the browser_navigate schema must disclose the subresource gap: {}",
            navigate.description
        );
    }

    /* ── tools with a mock driver ────────────────────────────────── */

    #[tokio::test]
    async fn navigate_emits_ok_visit_and_round_trips_through_the_driver() {
        let mock = mock_driver();
        let env = browser_test_env(enabled_policy(&["example.com"]), Some(mock.clone()));
        let outcome = call(&env, "browser_navigate", r#"{"url":"https://example.com/docs"}"#).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            outcome.content,
            "browser_navigate ok on this Mac (isolated webview, not cloud): Example — docs — https://example.com/docs"
        );
        assert_eq!(mock.state().navigated, vec!["https://example.com/docs"]);
        assert_eq!(
            outcome.extras.get("surface").map(String::as_str),
            Some("this-mac-webview")
        );
        assert_eq!(
            outcome.extras.get("cloud").map(String::as_str),
            Some("false")
        );
        let events = visits(&env.sink);
        assert_eq!(events.len(), 1, "one visit line per navigation");
        assert_eq!(
            events[0],
            Visit {
                url: "https://example.com/docs".into(),
                host: "example.com".into(),
                title: "Example — docs".into(),
                ok: true,
                detail: None,
            }
        );
    }

    #[tokio::test]
    async fn refused_navigation_writes_a_durable_visit_journal_row() {
        // W8: the visit row is durable evidence — a refused navigation
        // must land in the per-session JSONL even though the only other
        // record was a fire-and-forget UI broadcast.
        let mock = mock_driver();
        let env = browser_test_env(enabled_policy(&["example.com"]), Some(mock));
        let outcome = call(
            &env,
            "browser_navigate",
            r#"{"url":"https://evil.example/docs"}"#,
        )
        .await;
        assert!(outcome.is_error);
        let journal = env
            ._store
            .path()
            .join("engine")
            .join("browser-visits-browser-test-conversation.jsonl");
        let rows: Vec<Value> = std::fs::read_to_string(&journal)
            .expect("visit journal must exist")
            .lines()
            .map(|line| serde_json::from_str(line).expect("journal row is JSON"))
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["host"], "evil.example");
        assert_eq!(rows[0]["ok"], false);
        assert!(rows[0]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("not on this project's browsing allow-list")));
    }

    #[tokio::test]
    async fn navigate_to_host_off_the_allow_list_is_refused_before_the_driver() {
        let mock = mock_driver();
        let env = browser_test_env(enabled_policy(&["example.com"]), Some(mock.clone()));
        let outcome = call(&env, "browser_navigate", r#"{"url":"https://evil.example/docs"}"#).await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            "browser_navigate failed closed: host evil.example is not on this project's browsing \
             allow-list; nothing was loaded"
        );
        // The driver was never reached.
        assert!(mock.state().navigated.is_empty());
        // …and the refusal is still a visit line (ok=false), like the sidecar.
        let events = visits(&env.sink);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0],
            Visit {
                url: "https://evil.example/docs".into(),
                host: "evil.example".into(),
                title: String::new(),
                ok: false,
                detail: Some(
                    "host evil.example is not on this project's browsing allow-list; nothing was \
                     loaded"
                        .into()
                ),
            }
        );
        // The wire form matches the transcript renderer's contract:
        // { type: "browser.visit", id, url, host, title, ok, detail? }.
        let raw = serde_json::to_value(
            env.sink
                .events
                .lock()
                .unwrap()
                .iter()
                .find(|event| matches!(event, EventMessage::BrowserVisit { .. }))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(raw["type"], "browser.visit");
        assert_eq!(raw["host"], "evil.example");
        assert_eq!(raw["ok"], false);
        assert!(raw["detail"].is_string());
        assert!(raw["id"].as_str().is_some_and(|id| !id.is_empty()));
    }

    #[tokio::test]
    async fn navigate_with_browsing_off_records_the_refusal_and_never_loads() {
        let mock = mock_driver();
        let env = browser_test_env(BrowserPolicy::disabled(), Some(mock.clone()));
        let outcome = call(&env, "browser_navigate", r#"{"url":"https://example.com/docs"}"#).await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            "browser_navigate failed closed: browsing is not allowed for this project"
        );
        assert!(mock.state().navigated.is_empty());
        let events = visits(&env.sink);
        assert_eq!(events.len(), 1);
        assert!(!events[0].ok);
        assert_eq!(events[0].host, "example.com");
        assert_eq!(
            events[0].detail.as_deref(),
            Some("browsing is not allowed for this project")
        );
    }

    #[tokio::test]
    async fn navigate_rejects_non_http_urls_without_a_visit_line() {
        let mock = mock_driver();
        let env = browser_test_env(enabled_policy(&["example.com"]), Some(mock.clone()));
        for bad in [
            r#"{"url":"example.com/docs"}"#,
            r#"{"url":"ftp://example.com"}"#,
            r#"{"url":"not a url"}"#,
            "{}",
        ] {
            let outcome = call(&env, "browser_navigate", bad).await;
            assert!(outcome.is_error, "{bad}");
            assert_eq!(
                outcome.content,
                "browser_navigate: requires an absolute http:// or https:// URL"
            );
        }
        // An http(s) URL without a host parses at the tool layer (scheme
        // only, like AgentCore's check) and is refused at the driver layer
        // with the sidecar's invalid-URL wording — still no visit line.
        let outcome = call(&env, "browser_navigate", r#"{"url":"http://"}"#).await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            "browser_navigate failed closed: not an http(s) URL: http://"
        );
        assert!(visits(&env.sink).is_empty());
        assert!(mock.state().navigated.is_empty());
    }

    #[tokio::test]
    async fn navigate_refuses_local_addresses_before_anything_loads() {
        let mock = mock_driver();
        let env = browser_test_env(enabled_policy(&["example.com"]), Some(mock.clone()));
        for local in [
            r#"{"url":"https://127.0.0.1/"}"#,
            r#"{"url":"http://10.0.0.1/"}"#,
            r#"{"url":"http://localhost:3000/"}"#,
            r#"{"url":"http://[::1]/"}"#,
        ] {
            let outcome = call(&env, "browser_navigate", local).await;
            assert!(outcome.is_error, "{local}");
            assert!(
                outcome.content.starts_with(
                    "browser use failed closed: refusing '"
                ),
                "{}",
                outcome.content
            );
            assert!(
                outcome
                    .content
                    .contains("local or private addresses are blocked"),
                "{}",
                outcome.content
            );
        }
        assert!(mock.state().navigated.is_empty());
        assert!(visits(&env.sink).is_empty());
    }

    #[tokio::test]
    async fn navigate_reports_driver_failures_as_refused_visits() {
        let failing = Arc::new(RecordingBrowserDriver::failing(BrowserError::Timeout));
        let env = browser_test_env(enabled_policy(&["example.com"]), Some(failing));
        let outcome = call(&env, "browser_navigate", r#"{"url":"https://example.com"}"#).await;
        assert!(outcome.is_error);
        assert_eq!(
            outcome.content,
            "browser_navigate failed closed: navigation timed out"
        );
        let events = visits(&env.sink);
        assert_eq!(events.len(), 1);
        assert!(!events[0].ok);
        assert_eq!(events[0].detail.as_deref(), Some("navigation timed out"));
    }

    #[tokio::test]
    async fn snapshot_round_trips_with_the_sidecars_body() {
        let mock = mock_driver();
        let env = browser_test_env(enabled_policy(&["example.com"]), Some(mock.clone()));
        call(&env, "browser_navigate", r#"{"url":"https://example.com"}"#).await;
        let outcome = call(&env, "browser_snapshot", "{}").await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            outcome.content,
            "browser_snapshot ok on this Mac (isolated webview, not cloud, not \
             computer-use).\nURL: https://example.com\nTitle: Example — docs\n\nVisible text:\n\
             Welcome to Example.\n\nClickable:\n1. a — link"
        );
        // Reads never raise visit lines.
        assert_eq!(visits(&env.sink).len(), 1);
    }

    #[tokio::test]
    async fn click_and_type_round_trip_through_the_driver() {
        let mock = mock_driver();
        let env = browser_test_env(enabled_policy(&["example.com"]), Some(mock.clone()));
        call(&env, "browser_navigate", r#"{"url":"https://example.com"}"#).await;

        let outcome = call(&env, "browser_click", r##"{"selector":"#go"}"##).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            outcome.content,
            "browser_click ok on this Mac (isolated webview, not cloud) selector=#go"
        );
        assert_eq!(mock.state().clicks, vec!["#go".to_string()]);

        let outcome = call(&env, "browser_type", r##"{"selector":"#q","text":"hello"}"##).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            outcome.content,
            "browser_type ok on this Mac (isolated webview, not cloud) selector=#q chars=5"
        );
        assert_eq!(
            mock.state().typed,
            vec![("#q".to_string(), "hello".to_string())]
        );

        // Argument validation keeps AgentCore's wording.
        let outcome = call(&env, "browser_click", r#"{"selector":"   "}"#).await;
        assert_eq!(outcome.content, "browser_click: requires selector");
        let outcome = call(&env, "browser_type", r#"{"selector":""}"#).await;
        assert_eq!(outcome.content, "browser_type: requires selector");
        let outcome = call(&env, "browser_type", r##"{"selector":"#q","text":""}"##).await;
        assert_eq!(outcome.content, "browser_type: requires non-empty text");
    }

    #[tokio::test]
    async fn mutation_and_read_verbs_refuse_when_browsing_is_off() {
        let mock = mock_driver();
        let env = browser_test_env(BrowserPolicy::disabled(), Some(mock.clone()));
        for (name, args, verb) in [
            (
                "browser_snapshot",
                "{}",
                "browser_snapshot failed closed: browsing is not allowed for this project",
            ),
            (
                "browser_click",
                r##"{"selector":"#go"}"##,
                "browser_click failed closed: browsing is not allowed for this project",
            ),
            (
                "browser_type",
                r##"{"selector":"#q","text":"hi"}"##,
                "browser_type failed closed: browsing is not allowed for this project",
            ),
        ] {
            let outcome = call(&env, name, args).await;
            assert!(outcome.is_error, "{name}");
            assert_eq!(outcome.content, verb);
        }
        assert!(mock.state().clicks.is_empty());
        assert!(mock.state().typed.is_empty());
        // Reads and mutations never raise visit lines — only navigations do.
        assert!(visits(&env.sink).is_empty());
    }

    /* ── the honest gap ───────────────────────────────────────────── */

    #[tokio::test]
    async fn no_driver_fails_closed_with_the_explicit_error() {
        // Browsing is ON and the host is allowed — the tools still fail,
        // because no host driver is connected. This is today's state for
        // every harness session.
        let env = browser_test_env(enabled_policy(&["example.com"]), None);
        for (name, args) in [
            ("browser_navigate", r#"{"url":"https://example.com"}"#),
            ("browser_snapshot", "{}"),
            ("browser_click", r##"{"selector":"#go"}"##),
            ("browser_type", r##"{"selector":"#q","text":"hi"}"##),
        ] {
            let outcome = call(&env, name, args).await;
            assert!(outcome.is_error, "{name}");
            assert_eq!(
                outcome.content,
                "browser use failed closed: no this-Mac browser host is installed (WKWebView in \
                 the app). Not cloud. Not computer-use of the desktop. Not phone/LAN remote."
            );
            // Honest metadata travels on refusals too.
            assert_eq!(outcome.extras.get("kind").map(String::as_str), Some("this-mac"));
        }
        // Nothing loaded, so nothing is reported as a visit.
        assert!(visits(&env.sink).is_empty());
    }

    /* ── settings end-to-end ─────────────────────────────────────── */

    #[test]
    fn settings_patch_enables_browsing_end_to_end_and_the_report_gates_the_verbs() {
        let workspace = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let session = make_session(
            workspace.path(),
            store.path(),
            Some(BrowserSettings {
                enabled: true,
                allowed_hosts: vec![" Example.COM ".into(), "example.com".into()],
            }),
        );

        // The stored policy is normalized: enabled, deduped, lowercase.
        let report = session.inspect_capabilities();
        assert!(report.browser.enabled);
        assert_eq!(report.browser.allowed_hosts, vec!["example.com".to_string()]);

        // The report offers the four verbs, in the "browser" group, default
        // on (sidecar effectiveExplicit), and not "Recommended".
        let browser_tools: Vec<&ToolState> = report
            .tools
            .iter()
            .filter(|tool| tool.group.as_deref() == Some("browser"))
            .collect();
        let mut names: Vec<&str> = browser_tools.iter().map(|tool| tool.name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            ["browser_click", "browser_navigate", "browser_snapshot", "browser_type"]
        );
        assert!(browser_tools.iter().all(|tool| tool.enabled));
        assert!(browser_tools.iter().all(|tool| !tool.recommended));

        // Disabling through the settings patch hides the verbs again.
        let report = session
            .update_settings(&browser_patch(false, &[]))
            .unwrap();
        assert!(!report.browser.enabled);
        assert!(
            report
                .tools
                .iter()
                .all(|tool| tool.group.as_deref() != Some("browser"))
        );
    }

    #[test]
    fn settings_patch_validates_hosts_on_update() {
        let workspace = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let session = make_session(workspace.path(), store.path(), None);

        // A bad hostname refuses the whole value — a half-saved allow-list
        // is worse than none — and nothing is stored.
        let error = session
            .update_settings(&browser_patch(true, &["not a host"]))
            .unwrap_err();
        assert!(
            error.message().contains("not a browser hostname: not a host"),
            "{}",
            error.message()
        );
        assert!(!session.inspect_capabilities().browser.enabled);

        let too_many: Vec<String> = (0..=MAX_BROWSER_HOSTS)
            .map(|i| format!("host{i}.example"))
            .collect();
        let error = session
            .update_settings(&EngineSettings {
                browser: Some(BrowserSettings {
                    enabled: true,
                    allowed_hosts: too_many,
                }),
                ..serde_engine_defaults()
            })
            .unwrap_err();
        assert_eq!(error.message(), "at most 60 browser hosts");
    }

    #[test]
    fn browser_toggles_are_dropped_while_browsing_is_off_and_default_on_again() {
        let workspace = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let session = make_session(workspace.path(), store.path(), None);
        let browser_state = |enabled: bool, hosts: &[&str]| browser_patch(enabled, hosts);

        // A browser toggle in the same patch that enables browsing is live.
        let mut patch = browser_state(true, &["example.com"]);
        patch.tools = Some(vec![vibe_protocol::ToolToggle {
            name: "browser_navigate".into(),
            enabled: false,
        }]);
        let report = session.update_settings(&patch).unwrap();
        let navigate = report
            .tools
            .iter()
            .find(|tool| tool.name == "browser_navigate")
            .unwrap();
        assert!(!navigate.enabled, "user switched the verb off");

        // A browser toggle sent while browsing is off is dropped, not an
        // error, and not remembered…
        let mut patch = browser_state(false, &[]);
        patch.tools = Some(vec![vibe_protocol::ToolToggle {
            name: "browser_navigate".into(),
            enabled: false,
        }]);
        let report = session.update_settings(&patch).unwrap();
        assert!(report
            .tools
            .iter()
            .all(|tool| tool.name != "browser_navigate"));

        // …so the verbs default on again when browsing is turned back on.
        let report = session.update_settings(&browser_state(true, &[])).unwrap();
        let navigate = report
            .tools
            .iter()
            .find(|tool| tool.name == "browser_navigate")
            .unwrap();
        assert!(navigate.enabled);
    }

    #[test]
    fn turning_browsing_off_clears_an_injected_driver() {
        let workspace = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let session = make_session(
            workspace.path(),
            store.path(),
            Some(BrowserSettings {
                enabled: true,
                allowed_hosts: vec!["example.com".into()],
            }),
        );
        assert!(session.browser_driver().is_none(), "no driver yet");

        // The shell injects a driver while browsing is on…
        session.set_browser_driver(Some(mock_driver()));
        assert!(session.browser_driver().is_some());

        // …and a settings update that leaves browsing off clears it (Swift
        // syncBrowserDriver shuts the WKWebView down the same way).
        session.update_settings(&browser_patch(false, &[])).unwrap();
        assert!(session.browser_driver().is_none());
    }
}
