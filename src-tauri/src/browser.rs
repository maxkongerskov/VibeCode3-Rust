//! The host browser driver: the piece that actually drives a webview.
//!
//! This is the Rust port of the Swift sidecar's `SessionBrowserDriver` +
//! `WebBox` (`vibecode2-headless/Browser.swift`, Phase 9). The harness
//! owns the portable half — policy, visit events, fail-closed tool errors
//! (`vibe-harness/src/browser.rs`) — and injects the host half here
//! through [`vibe_harness::engine::HarnessSession::set_browser_driver`].
//! Until this driver is installed, every `browser_*` tool call fails
//! closed with the explicit no-driver error; nothing here fakes a
//! navigation, snapshot or mutation result either.
//!
//! # Host approach — wry `WebviewWindow` (WKWebView on macOS)
//!
//! Tauri already embeds wry, which is WKWebView on macOS, so the driver
//! lazily creates a **hidden** `WebviewWindow` per chat (the Swift's
//! off-screen, borderless `NSWindow` holding a 1280×800 `WKWebView`)
//! and drives it through three wry surfaces:
//!
//!   • `WebviewWindow::navigate` + the `on_page_load` hook — the Swift's
//!     `WKNavigationDelegate` (`didFinish` completes the pending load;
//!     the wait ignores `about:blank` finishes, which on wry only ever
//!     belong to the window's own never-committed initial page — see
//!     [`NAV_FINISH_EXCLUDES`]).
//!   • `WebviewWindow::eval_with_callback` — the Swift's
//!     `evaluateJavaScript`. Results come back JSON-serialized, so every
//!     snippet runs inside a try/catch envelope that returns
//!     `JSON.stringify({__vc3eval, value|error})` and Rust unwraps it.
//!   • `on_navigation` decides every navigation the webview attempts —
//!     the Swift's `decidePolicyFor`: `about:` allowed, otherwise an
//!     exact allow-list host that is not a loopback/private literal.
//!     The allow-list is installed into the gate **before** the window
//!     exists (wry runs the gate on the window's own initial load too —
//!     an empty list would cancel it and leave the webview inert). A
//!     denied page-initiated navigation is cancelled and reported as a
//!     refused `browser.visit` line, exactly like the Swift's
//!     `WebBox.refuse` → `reportBlockedNavigation`.
//!
//! # Ported exactly
//!
//!   • The snapshot/click/type/element-signature JavaScript — the same
//!     selectors (`a, button, input, textarea, select, [role="button"],
//!     [onclick]`), the same limits (8000-char text, 60 elements, 80-char
//!     labels, 120/200-char signature pieces), the same `'ok'`/`'missing'`
//!     protocol, the same `jsString` escaping.
//!   • The mutation flow: policy gate, element signature, a fresh
//!     `approval.requested` row per mutation (through the session's
//!     interaction desk, marked `permissionRequestAlreadyEvaluated`),
//!     then the TOCTOU revalidation — policy still on, host still
//!     allowed, same page URL, same page generation, same element
//!     signature — and only then the mutation.
//!   • Non-persistent storage (`incognito(true)`, the Swift's
//!     `.nonPersistent()` data store), popups refused (wry returns no
//!     webview from `createWebViewWith` when no new-window handler is
//!     installed, the Swift returns nil), the 20s navigation timeout,
//!     the 250ms post-load settle, superseding an in-flight load, and
//!     `shutdown()` closing the window when browsing goes off or the
//!     session closes.
//!
//! # Honest differences from the Swift
//!
//!   • **macOS-only for now.** The code compiles wherever wry does, but
//!     it is verified against WKWebView on macOS only (this shell ships
//!     a macOS bundle); other platforms are untested.
//!   • **Hidden windows work, with one trap.** A `visible(false)`
//!     WKWebView loads and evaluates scripts fine (the smoke test proves
//!     it) — but the navigation gate must already carry the allow-list
//!     when the window's initial load is decided, or the webview cancels
//!     its own first navigation and stays inert.
//!   • **The initial `about:blank` page never commits under wry** —
//!     no policy, no page-load events, no script execution. That page is
//!     the Swift's empty resting state; here it is a placeholder that
//!     simply sits there until the first real `navigate()` replaces it.
//!     Every driver call refuses before that ([`BrowserError::NotLoaded`]),
//!     so nothing reads it.
//!   • **No content rule lists.** WebKit's `WKContentRuleList` (the
//!     Swift's subresource fence: a page on an allowed host cannot
//!     image/script/fetch another host) has no wry API. wry's
//!     `on_navigation` still decides every *navigation* (main frame and
//!     iframes), so documents stay on the allow-list, but subresource
//!     loads are not fenced: a loaded page's own `fetch`/XHR/WebSocket
//!     can reach any host — including local/private addresses that the
//!     navigation gate would refuse — with no visit row. Known gap
//!     tracked as audit T5; the harness-side `browser.rs` module doc and
//!     the `browser_navigate` tool schema state it so neither the user
//!     nor the model is misled about what the allow-list confines. The
//!     eventual fix is `WebviewWindow::with_webview` at creation to
//!     compile and install the same content-rule JSON via
//!     `WKContentRuleListStore` (macOS).
//!   • **No navigation-failure events.** wry does not surface
//!     `didFail`/`didFailProvisionalNavigation`, so a load that errors
//!     (DNS, TLS) surfaces as `BrowserError::Timeout` after 20 seconds
//!     instead of WebKit's error text.
//!   • **Iframe loads can complete the waiter early.** The Swift matches
//!     its navigation identity; wry's page-load events carry only the
//!     webview's URL, so the *first* non-`about:` finished load of any
//!     frame completes the wait. The 250ms settle covers simple pages.
//!   • **Page state comes from the page.** The Swift reads
//!     `webView.url`/`webView.title` synchronously; wry has no
//!     synchronous accessor, so after a load settles the page reports
//!     them itself over the eval channel.
//!   • **Approval waits are per-driver.** The desk settles them fail-closed
//!     on turn cancel/session close (`InteractionDesk::cancel_all`), but
//!     the driver cannot see the turn's cancellation token, so it waits
//!     on a private token that is never cancelled.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tauri::webview::PageLoadEvent;
use tauri::{AppHandle, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vibe_harness::browser::{
    blocks_local_address, BrowserDriver, BrowserError, BrowserPageState, BrowserPolicy,
    BrowserSnapshot,
};
use vibe_harness::engine::{EventSink, HarnessSession};
use vibe_harness::interaction::{ApprovalPrompt, ApprovalSettle, InteractionDesk};
use vibe_protocol::{ApprovalDecision, BrowserSettings, EventMessage};

/// Hidden driver windows are labelled with this prefix so the app's
/// window-destroyed cleanup can tell them from the main window.
pub const WINDOW_LABEL_PREFIX: &str = "vibe-browser-";

/// The Swift's navigation timeout (`Task.sleep(20s)` in `WebBox.load`).
const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(20);
/// The Swift's post-load settle ("let simple pages paint").
const NAVIGATION_SETTLE: Duration = Duration::from_millis(250);
/// A script evaluation that never answers (page navigated away mid-eval)
/// fails after this instead of hanging the tool call.
const EVAL_TIMEOUT: Duration = Duration::from_secs(10);
/// `about:blank` loads never complete a navigation wait — the window is
/// created on `about:blank`, so its own initial load must not be mistaken
/// for the driver's first real navigation (the Swift matches navigation
/// identity instead; wry only reports URLs).
const NAV_FINISH_EXCLUDES: &str = "about:blank";

/* ─────────────────────── shared webview box state ─────────────────────── */

/// The state shared between the driver's async side and the two wry
/// callbacks (navigation policy + page load), which run on the main
/// thread. Locks are always held briefly and never across an await.
#[derive(Default)]
struct WebBoxState {
    window: Option<WebviewWindow>,
    /// The Swift `WebBox.loaded` flag: a page finished loading and the
    /// reads/mutations may run.
    loaded: bool,
    /// The Swift `WebBox.loadGeneration`: monotonic counter an approval
    /// is bound to — a page that navigated while the row was open cannot
    /// inherit the grant.
    generation: u64,
    /// The in-flight navigation's waiter (the Swift `pending`
    /// continuation). Replaced by a newer load, which fails the old one
    /// with `Superseded`.
    nav_waiter: Option<oneshot::Sender<Result<(), BrowserError>>>,
    /// The allow-list the navigation policy enforces (the Swift's
    /// `allowedHosts` + content rules, re-installed per load).
    allowed_hosts: Vec<String>,
    /// Last known committed URL / title (the Swift's `pageState()`).
    current_url: String,
    current_title: String,
    /// W8: per-session visit journal for page-initiated refusals — the
    /// driver records them durably even though it is not the tool layer
    /// that owns `record_visit`. `None` in tests and when no journal path
    /// was supplied.
    visit_journal: Option<PathBuf>,
}

/* ─────────────────────────────── the driver ───────────────────────────── */

/// The concrete [`BrowserDriver`]: one hidden `WebviewWindow` per chat,
/// driven through wry (WKWebView on macOS). See the module docs for what
/// is ported exactly and what differs from the Swift `WebBox`.
pub struct WryBrowserDriver {
    app: AppHandle,
    /// Hidden window label (`vibe-browser-<slug>`); also how the
    /// window-destroyed cleanup recognizes driver windows.
    label: String,
    /// The session's interaction desk — browser mutations raise the same
    /// `approval.requested` rows as shell tools (Swift
    /// `SessionBrowserDriver.desk`).
    desk: Arc<InteractionDesk>,
    /// The session's event sink — approval rows and refused-visit lines
    /// ride the same `engine:event` channel as everything else.
    sink: Arc<dyn EventSink>,
    /// Project root for approval rows (Swift `projectRoot`).
    project_root: PathBuf,
    /// The browsing policy the driver re-checks on every call (Swift
    /// `policyProvider()`); the shell refreshes it on settings updates.
    policy: Mutex<BrowserPolicy>,
    box_state: Arc<Mutex<WebBoxState>>,
}

impl WryBrowserDriver {
    pub fn new(
        app: AppHandle,
        chat_key: &str,
        desk: Arc<InteractionDesk>,
        sink: Arc<dyn EventSink>,
        project_root: PathBuf,
        policy: BrowserPolicy,
        visit_journal: Option<PathBuf>,
    ) -> Self {
        Self {
            app,
            label: window_label(chat_key),
            desk,
            sink,
            project_root,
            policy: Mutex::new(policy),
            box_state: Arc::new(Mutex::new(WebBoxState {
                visit_journal,
                ..WebBoxState::default()
            })),
        }
    }

    /// Refresh the browsing policy (the Swift re-reads the policy per
    /// call; the shell re-reads it per settings update and per start).
    pub fn update_policy(&self, settings: &BrowserSettings) {
        if let Ok(mut policy) = self.policy.lock() {
            *policy = BrowserPolicy::from_settings(settings);
        }
    }

    /// The hidden window's label.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Close the hidden webview (Swift `SessionBrowserDriver.shutdown` +
    /// `WebBox.close`): fail any in-flight navigation with `Off`, drop the
    /// loaded-page flag and close the window. Called when browsing is
    /// switched off and when the session closes.
    pub fn shutdown(&self) {
        let (window, waiter) = match self.box_state.lock() {
            Ok(mut state) => {
                let waiter = state.nav_waiter.take();
                state.loaded = false;
                (state.window.take(), waiter)
            }
            Err(_) => return,
        };
        if let Some(waiter) = waiter {
            let _ = waiter.send(Err(BrowserError::Off));
        }
        if let Some(window) = window {
            let _ = window.close();
        }
    }

    fn current_policy(&self) -> BrowserPolicy {
        self.policy
            .lock()
            .map(|policy| policy.clone())
            .unwrap_or_default()
    }

    fn internal_lock_failed() -> BrowserError {
        BrowserError::Javascript("the browser driver state is unavailable".into())
    }

    fn current_window(&self) -> Result<WebviewWindow, BrowserError> {
        self.box_state
            .lock()
            .ok()
            .and_then(|state| state.window.clone())
            .ok_or(BrowserError::NotLoaded)
    }

    /// Create the hidden webview window on first use (Swift
    /// `ensureBox`/`WebBox.init`): 1280×800, non-persistent, invisible,
    /// with the navigation policy and page-load hooks installed. The
    /// current allow-list goes in **before** the window exists: wry's
    /// navigation policy gate decides the window's own initial load
    /// too, so an empty list would cancel it and the webview would
    /// never commit a page.
    fn ensure_window(&self) -> Result<WebviewWindow, BrowserError> {
        if let Some(window) = self
            .box_state
            .lock()
            .ok()
            .and_then(|state| state.window.clone())
        {
            return Ok(window);
        }
        {
            let mut state = self.box_state.lock().map_err(|_| Self::internal_lock_failed())?;
            state.allowed_hosts = self.current_policy().allowed_hosts.clone();
        }
        let policy_shared = Arc::clone(&self.box_state);
        let load_shared = Arc::clone(&self.box_state);
        let sink = Arc::clone(&self.sink);
        let window = WebviewWindowBuilder::new(
            &self.app,
            &self.label,
            WebviewUrl::External(Url::parse("about:blank").expect("about:blank parses")),
        )
        .title("VibeCode3 Browser Host")
        .inner_size(1280.0, 800.0)
        .resizable(false)
        .visible(false)
        // WKWebView nonPersistent data store (Swift
        // `config.websiteDataStore = .nonPersistent()`).
        .incognito(true)
        // The Swift's WKNavigationDelegate decidePolicy gate.
        .on_navigation(move |url| decide_navigation(&policy_shared, &sink, url))
        // The Swift's didFinish → pending continuation resume.
        .on_page_load(move |_window, payload| note_page_load(&load_shared, payload))
        .build()
        .map_err(|error| {
            BrowserError::Rules(format!("could not create the hidden browser window: {error}"))
        })?;
        let mut state = self.box_state.lock().map_err(|_| Self::internal_lock_failed())?;
        state.window = Some(window.clone());
        Ok(window)
    }

    /// The Swift `WebBox.evaluate`: run `js` and return its string result.
    /// The snippet runs inside the envelope so exceptions and values both
    /// come back through wry's JSON-serialized callback.
    pub async fn evaluate(&self, js: &str) -> Result<String, BrowserError> {
        let window = self.current_window()?;
        let (sender, receiver) = oneshot::channel::<String>();
        let slot = Mutex::new(Some(sender));
        window
            .eval_with_callback(wrap_for_eval(js), move |raw| {
                // Runs on the main thread: hand the result over and return.
                if let Some(sender) = slot.lock().ok().and_then(|mut slot| slot.take()) {
                    let _ = sender.send(raw);
                }
            })
            .map_err(|error| {
                BrowserError::Javascript(format!("could not evaluate the script: {error}"))
            })?;
        let raw = tokio::time::timeout(EVAL_TIMEOUT, receiver)
            .await
            .map_err(|_| {
                BrowserError::Javascript("timed out waiting for the script result".into())
            })?
            .map_err(|_| BrowserError::Javascript("the script result channel closed".into()))?;
        parse_eval_result(&raw)
    }

    /// Read the live page state (Swift `WebBox.pageState`: `webView.url`
    /// + `webView.title` — wry cannot read either synchronously, so the
    /// page reports them itself).
    async fn page_state(&self) -> Result<BrowserPageState, BrowserError> {
        let raw = self.evaluate(PAGE_STATE_JS).await?;
        let value: Value = serde_json::from_str(&raw)
            .map_err(|_| BrowserError::Javascript("the page state was not JSON".into()))?;
        Ok(BrowserPageState {
            url: value
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            title: value
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
    }

    /// The Swift `WebBox.load`: install the current allow-list as the
    /// navigation gate, bump the generation, supersede any in-flight
    /// load, start the navigation and wait for its page-load event
    /// (20s timeout), then let simple pages paint.
    async fn load(&self, url: Url) -> Result<BrowserPageState, BrowserError> {
        let policy = self.current_policy();
        let window = self.ensure_window()?;
        let receiver = {
            let mut state = self.box_state.lock().map_err(|_| Self::internal_lock_failed())?;
            state.generation += 1;
            state.loaded = false;
            state.allowed_hosts = policy.allowed_hosts.clone();
            let (sender, receiver) = oneshot::channel();
            // The Swift: a newer navigation supersedes the old load.
            let old = state.nav_waiter.replace(sender);
            if let Some(old) = old {
                // oneshot send is non-blocking; safe under the lock.
                let _ = old.send(Err(BrowserError::Superseded));
            }
            receiver
        };
        if let Err(error) = window.navigate(url) {
            // The load never started: drop the waiter so a stray page
            // event cannot complete a dead navigation.
            if let Ok(mut state) = self.box_state.lock() {
                state.nav_waiter = None;
            }
            return Err(BrowserError::Javascript(format!(
                "could not start the load: {error}"
            )));
        }
        let settled = tokio::time::timeout(NAVIGATION_TIMEOUT, receiver).await;
        match settled {
            Err(_elapsed) => {
                // The Swift's 20s watchdog resumes the pending load with
                // a timeout; clean the waiter up so nothing completes it late.
                if let Ok(mut state) = self.box_state.lock() {
                    state.nav_waiter = None;
                }
                return Err(BrowserError::Timeout);
            }
            Ok(Err(_dropped)) => {
                return Err(BrowserError::Javascript(
                    "the navigation wait was dropped".into(),
                ));
            }
            Ok(Ok(Err(error))) => return Err(error),
            Ok(Ok(Ok(()))) => {}
        }
        // Let simple pages paint before snapshot/click (Swift `load`).
        tokio::time::sleep(NAVIGATION_SETTLE).await;
        let page = self.page_state().await?;
        let mut state = self.box_state.lock().map_err(|_| Self::internal_lock_failed())?;
        state.loaded = true;
        state.current_url = page.url.clone();
        state.current_title = page.title.clone();
        Ok(page)
    }

    /// The loaded page's host (Swift `WebBox.currentHost`), lowercased;
    /// `about:blank` has none.
    fn current_host(url: &str) -> String {
        Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(|host| host.to_lowercase()))
            .unwrap_or_default()
    }

    /// A consistent read of the box state: loaded flag, current URL,
    /// title and generation (the pieces the Swift reads live off the
    /// webview).
    fn box_reading(&self) -> Result<(bool, String, String, u64), BrowserError> {
        let state = self
            .box_state
            .lock()
            .map_err(|_| Self::internal_lock_failed())?;
        Ok((
            state.loaded,
            state.current_url.clone(),
            state.current_title.clone(),
            state.generation,
        ))
    }

    /// The Swift approval-row title: the page's title, or its URL when
    /// the title is empty (`page.title.isEmpty ? page.url : page.title`).
    fn page_display_title(&self) -> String {
        self.box_reading()
            .map(|(_, url, title, _)| {
                if title.is_empty() {
                    url
                } else {
                    title
                }
            })
            .unwrap_or_default()
    }

    /// The Swift `mutationBox`: browsing on, a page loaded, and the loaded
    /// page's host still on the allow-list — a refused host never becomes
    /// an approval row.
    fn mutation_box(&self) -> Result<(BrowserPolicy, String, String, u64), BrowserError> {
        let policy = self.current_policy();
        if !policy.enabled {
            return Err(BrowserError::Off);
        }
        let (loaded, url, _title, generation) = self.box_reading()?;
        if !loaded {
            return Err(BrowserError::NotLoaded);
        }
        let host = Self::current_host(&url);
        if !policy.allows(Some(&host)) {
            return Err(BrowserError::HostNotAllowed(host));
        }
        Ok((policy, url, host, generation))
    }

    /// Raise a fresh approval row for the mutation and wait for the user
    /// (Swift `SessionBrowserDriver.approve`). Nothing is remembered
    /// across calls — `Always` answers this one action only. The `host`
    /// parameter is kept for the Swift signature even though the callers
    /// bake it into `reason` (exactly like the Swift).
    async fn approve(
        &self,
        verb: &str,
        _host: &str,
        reason: &str,
        detail: &str,
    ) -> ApprovalDecision {
        // The desk settles fail-closed on turn cancel / session close / idle
        // timeout; the driver's private token is never cancelled itself.
        let cancel = CancellationToken::new();
        let never_cancelled = cancel.clone();
        let settle = self
            .desk
            .wait_approval(
                self.sink.as_ref(),
                &never_cancelled,
                ApprovalPrompt {
                    tool_name: verb,
                    reason,
                    command: None,
                    detail,
                    project_root: &self.project_root,
                    worktree_root: None,
                    // Permission was already decided by the engine (the
                    // project allows browsing) — Swift sets this on browser
                    // rows so the desk does not re-evaluate it.
                    permission_request_already_evaluated: true,
                },
            )
            .await;
        match settle {
            ApprovalSettle::Decision(decision) => decision,
            // W6: an expiry denies fail-closed (the mutation does not run).
            ApprovalSettle::TimedOut => ApprovalDecision::Deny,
        }
    }

    /// The Swift `revalidateMutation`: re-check policy, loaded page,
    /// generation and target element immediately after the user answers
    /// and before the mutation runs.
    async fn revalidate_mutation(
        &self,
        selector: &str,
        page_url: &str,
        generation: u64,
        signature: &str,
    ) -> Result<(), BrowserError> {
        let policy = self.current_policy();
        if !policy.enabled {
            return Err(BrowserError::Off);
        }
        let (loaded, current_url, _title, current_generation) = self.box_reading()?;
        let host = Self::current_host(&current_url);
        if !policy.allows(Some(&host)) {
            return Err(BrowserError::HostNotAllowed(host));
        }
        if !loaded || current_url != page_url || current_generation != generation {
            return Err(BrowserError::Superseded);
        }
        let current = self.element_signature(selector).await?;
        match current {
            Some(current) if current == signature => Ok(()),
            Some(_) => Err(BrowserError::Superseded),
            None => Err(BrowserError::MissingElement(selector.to_string())),
        }
    }

    /// Stable-enough fingerprint of the target element (Swift
    /// `WebBox.elementSignature`) for TOCTOU binding across the approval
    /// wait; `None` when no element matches.
    async fn element_signature(&self, selector: &str) -> Result<Option<String>, BrowserError> {
        let raw = self.evaluate(&element_signature_js(selector)).await?;
        Ok(if raw.is_empty() { None } else { Some(raw) })
    }
}

/* ───────────────────── the BrowserDriver trait ───────────────────────── */

#[async_trait::async_trait]
impl BrowserDriver for WryBrowserDriver {
    /// Load the URL and return the settled page state (Swift
    /// `SessionBrowserDriver.navigate` + `WebBox.load`). The tool layer
    /// already policy-checked the URL; the driver re-checks against its
    /// own policy exactly like the Swift driver does.
    async fn navigate(&self, raw: &str) -> Result<BrowserPageState, BrowserError> {
        let trimmed = raw.trim();
        let policy = self.current_policy();
        if !policy.enabled {
            return Err(BrowserError::Off);
        }
        let parsed = Url::parse(trimmed)
            .map_err(|_| BrowserError::InvalidURL(trimmed.to_string()))?;
        let host = parsed
            .host_str()
            .unwrap_or_default()
            .to_lowercase();
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(BrowserError::InvalidURL(trimmed.to_string()));
        }
        if host.is_empty() {
            return Err(BrowserError::InvalidURL(trimmed.to_string()));
        }
        if !policy.allows(Some(&host)) {
            return Err(BrowserError::HostNotAllowed(host));
        }
        self.load(parsed).await
    }

    /// Read the loaded page (Swift `WebBox.snapshot`): the same JS the
    /// Swift injects — visible text, clickable selectors — parsed from
    /// the page's own JSON, falling back to the raw string like the Swift.
    async fn snapshot(&self) -> Result<BrowserSnapshot, BrowserError> {
        let policy = self.current_policy();
        if !policy.enabled {
            return Err(BrowserError::Off);
        }
        let (loaded, url, title, _generation) = self.box_reading()?;
        if !loaded {
            return Err(BrowserError::NotLoaded);
        }
        let host = Self::current_host(&url);
        if !policy.allows(Some(&host)) {
            return Err(BrowserError::HostNotAllowed(host));
        }
        let raw = self.evaluate(SNAPSHOT_JS).await?;
        match serde_json::from_str::<Value>(&raw) {
            Ok(object) => Ok(BrowserSnapshot {
                url: object
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or(&url)
                    .to_string(),
                title: object
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(&title)
                    .to_string(),
                text: object
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                clickable: object
                    .get("clickable")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            }),
            // Swift: a non-JSON answer still snapshots, as raw text.
            Err(_) => Ok(BrowserSnapshot {
                url,
                title,
                text: raw,
                clickable: String::new(),
            }),
        }
    }

    /// Click the element (Swift `SessionBrowserDriver.click`: signature →
    /// approval row → revalidation → `WebBox.click`).
    async fn click(&self, selector: &str) -> Result<(), BrowserError> {
        let (_policy, page_url, host, generation) = self.mutation_box()?;
        let page_title = self.page_display_title();
        let signature = self
            .element_signature(selector)
            .await?
            .ok_or_else(|| BrowserError::MissingElement(selector.to_string()))?;
        let decision = self
            .approve(
                "browser_click",
                &host,
                &format!("Click inside the project's browser on {host}"),
                &format!("Click {selector} on “{page_title}” — {page_url}"),
            )
            .await;
        if !matches!(decision, ApprovalDecision::Once | ApprovalDecision::Always) {
            return Err(BrowserError::Denied(format!("click on {selector}")));
        }
        self.revalidate_mutation(selector, &page_url, generation, &signature)
            .await?;
        // Swift WebBox.click: 'ok' or the element is missing.
        let raw = self.evaluate(&click_js(selector)).await?;
        if raw != "ok" {
            return Err(BrowserError::MissingElement(selector.to_string()));
        }
        Ok(())
    }

    /// Type into the element (Swift `SessionBrowserDriver.typeText`).
    async fn type_text(&self, selector: &str, text: &str) -> Result<(), BrowserError> {
        let (_policy, page_url, host, generation) = self.mutation_box()?;
        let page_title = self.page_display_title();
        let signature = self
            .element_signature(selector)
            .await?
            .ok_or_else(|| BrowserError::MissingElement(selector.to_string()))?;
        let preview = data_preview(text, 120);
        let decision = self
            .approve(
                "browser_type",
                &host,
                &format!("Type into a field in the project's browser on {host}"),
                &format!("Type “{preview}” into {selector} on “{page_title}” — {page_url}"),
            )
            .await;
        if !matches!(decision, ApprovalDecision::Once | ApprovalDecision::Always) {
            return Err(BrowserError::Denied(format!("typing into {selector}")));
        }
        self.revalidate_mutation(selector, &page_url, generation, &signature)
            .await?;
        // Swift WebBox.type: 'ok' or the element is missing.
        let raw = self.evaluate(&type_js(selector, text)).await?;
        if raw != "ok" {
            return Err(BrowserError::MissingElement(selector.to_string()));
        }
        Ok(())
    }
}

/* ─────────────────── wry callbacks (main thread) ─────────────────────── */

/// The Swift `WebBox.allows` gate, enforced on every navigation the
/// webview attempts (decidePolicyFor): `about:` allowed, otherwise an
/// exact allow-list host that is not a loopback/private literal. A denied
/// page-initiated navigation is reported as a refused visit line (the
/// driver's own loads are policy-checked before they start, so anything
/// cancelled here was started by the page — Swift `WebBox.refuse` →
/// `reportBlockedNavigation`).
fn decide_navigation(
    state: &Arc<Mutex<WebBoxState>>,
    sink: &Arc<dyn EventSink>,
    url: &Url,
) -> bool {
    let mut state = match state.lock() {
        Ok(state) => state,
        Err(_) => return false,
    };
    let allowed_hosts = state.allowed_hosts.clone();
    let page_title = state.current_title.clone();
    if navigation_allowed(&allowed_hosts, url) {
        return true;
    }
    let host = url
        .host_str()
        .map(|host| host.to_lowercase())
        .unwrap_or_default();
    // The driver's own load was redirected off the list: fail the pending
    // load fast with the true reason (Swift `WebBox.refuse` resumes the
    // pending continuation with hostNotAllowed) instead of letting the
    // caller hang until the 20 s watchdog reports a fake timeout (W7).
    if let Some(waiter) = state.nav_waiter.take() {
        let _ = waiter.send(Err(BrowserError::HostNotAllowed(host)));
        return false;
    }
    let visit_journal = state.visit_journal.clone();
    drop(state);
    // Page-initiated navigation (no load in flight): report it as a
    // refused visit line. Skip the empty page (Swift `refuse`:
    // about:blank is not reported).
    if url.as_str() != "about:blank" {
        let detail = format!(
            "blocked by this project's browsing allow-list — {} is not on the list",
            if host.is_empty() { "no host" } else { &host }
        );
        // W8: the visit row is durable evidence — the driver journals
        // page-initiated refusals too (it is not the tool layer that owns
        // `record_visit`, so it carries its own journal path).
        if let Some(path) = visit_journal.as_deref() {
            let event = EventMessage::BrowserVisit {
                id: Uuid::new_v4().to_string(),
                url: url.to_string(),
                host: host.clone(),
                title: page_title.clone(),
                ok: false,
                detail: Some(detail.clone()),
            };
            match serde_json::to_string(&event) {
                Ok(line) => {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    match std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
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
                        Err(error) => eprintln!(
                            "browser visit journal open failed for {}: {error}",
                            path.display()
                        ),
                    }
                }
                Err(error) => {
                    eprintln!("browser visit serialization failed: {error}");
                }
            }
        }
        sink.emit(EventMessage::BrowserVisit {
            id: Uuid::new_v4().to_string(),
            url: url.to_string(),
            host: host.clone(),
            title: page_title,
            ok: false,
            detail: Some(detail),
        });
    }
    false
}

/// The Swift `WebBox.allows(_:)` rule.
fn navigation_allowed(allowed_hosts: &[String], url: &Url) -> bool {
    if url.scheme() == "about" {
        return true;
    }
    let Some(host) = url.host_str().map(|host| host.to_lowercase()) else {
        return false;
    };
    if host.is_empty() {
        return false;
    }
    allowed_hosts.iter().any(|allowed| allowed == &host) && !blocks_local_address(&host)
}

/// The Swift's `didFinish` → pending continuation resume. wry reports the
/// webview's URL, not the navigation identity, so the wait completes on
/// the first finished load that is not the window's own `about:blank`
/// (see [`NAV_FINISH_EXCLUDES`]).
fn note_page_load(state: &Arc<Mutex<WebBoxState>>, payload: tauri::webview::PageLoadPayload<'_>) {
    let url = payload.url().to_string();
    let mut waiter = None;
    if let Ok(mut state) = state.lock() {
        state.current_url = url.clone();
        if payload.event() == PageLoadEvent::Finished && url != NAV_FINISH_EXCLUDES {
            waiter = state.nav_waiter.take();
        }
    }
    if let Some(waiter) = waiter {
        let _ = waiter.send(Ok(()));
    }
}

/* ───────────────────────── JavaScript (Swift ports) ──────────────────── */

/// The Swift `WebBox.jsString`: a single-quoted JS string literal with
/// backslash, apostrophe, newline and carriage-return escaped.
fn js_string(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!("'{escaped}'")
}

/// Wrap a snippet so its value (or exception) comes back through wry's
/// JSON-serialized eval callback as the `__vc3eval` envelope.
fn wrap_for_eval(body: &str) -> String {
    format!(
        r#"(() => {{
  try {{
    const value = {body};
    return JSON.stringify({{ __vc3eval: true, value: typeof value === 'string' ? value : String(value) }});
  }} catch (error) {{
    return JSON.stringify({{ __vc3eval: true, error: String(error) }});
  }}
}})()"#
    )
}

/// Unwrap the envelope wry delivered (the script result arrives as the
/// JSON text of the snippet's string return value).
fn parse_eval_result(raw: &str) -> Result<String, BrowserError> {
    let raw = raw.trim();
    if raw.is_empty() {
        // WKWebView hands an empty result when the script threw or the
        // page navigated away mid-evaluation.
        return Err(BrowserError::Javascript(
            "script evaluation produced no result".into(),
        ));
    }
    let outer = serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .ok_or_else(|| {
            BrowserError::Javascript("script evaluation returned a non-string result".into())
        })?;
    let envelope = serde_json::from_str::<Value>(&outer).map_err(|_| {
        BrowserError::Javascript("the script result was not the eval envelope".into())
    })?;
    match envelope.get("error").and_then(Value::as_str) {
        Some(error) => Err(BrowserError::Javascript(format!("script raised: {error}"))),
        None => Ok(envelope
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()),
    }
}

/// The Swift `WebBox.snapshot` JS, verbatim: title, URL, up to 8000
/// characters of visible body text and up to 60 clickable elements as
/// numbered CSS selectors with 80-char labels. Public so the smoke test
/// drives the exact snippet the driver ships over a real webview.
pub const SNAPSHOT_JS: &str = r#"(() => {
  const title = document.title || '';
  const url = location.href || '';
  const text = (document.body && document.body.innerText)
    ? document.body.innerText.slice(0, 8000) : '';
  const nodes = Array.from(document.querySelectorAll(
    'a, button, input, textarea, select, [role="button"], [onclick]'
  )).slice(0, 60);
  const esc = (s) => {
    try { return CSS.escape(s); } catch (e) {
      return String(s).replace(/[^a-zA-Z0-9_-]/g, '');
    }
  };
  const clickable = nodes.map((el, i) => {
    const sel = el.id
      ? ('#' + esc(el.id))
      : (el.name ? (el.tagName.toLowerCase() + '[name="' + String(el.name).replace(/"/g, '') + '"]') : el.tagName.toLowerCase());
    const label = (el.innerText || el.value || el.getAttribute('aria-label') || el.getAttribute('placeholder') || '').trim().slice(0, 80);
    return (i + 1) + '. ' + sel + (label ? (' — ' + label) : '');
  }).join('\n');
  return JSON.stringify({title, url, text, clickable});
})()"#;

/// The Swift `WebBox.click` JS: find, scroll into view, click, 'ok' or
/// 'missing'. Public for the smoke test.
pub fn click_js(selector: &str) -> String {
    format!(
        r#"(() => {{
  const el = document.querySelector({selector});
  if (!el) return 'missing';
  el.scrollIntoView({{block:'center', inline:'center'}});
  el.click();
  return 'ok';
}})()"#,
        selector = js_string(selector)
    )
}

/// The Swift `WebBox.type` JS: focus, set the value with input/change
/// events (or textContent), 'ok' or 'missing'. Public for the smoke test.
pub fn type_js(selector: &str, text: &str) -> String {
    format!(
        r#"(() => {{
  const el = document.querySelector({selector});
  if (!el) return 'missing';
  el.focus();
  if ('value' in el) {{
    el.value = {text};
    el.dispatchEvent(new Event('input', {{bubbles:true}}));
    el.dispatchEvent(new Event('change', {{bubbles:true}}));
  }} else {{
    el.textContent = {text};
  }}
  return 'ok';
}})()"#,
        selector = js_string(selector),
        text = js_string(text)
    )
}

/// The Swift `WebBox.elementSignature` JS: tag, id, name, aria-label,
/// text (120) and value (200) joined with pipes. Public for the smoke
/// test.
pub fn element_signature_js(selector: &str) -> String {
    format!(
        r#"(() => {{
  const el = document.querySelector({selector});
  if (!el) return '';
  const text = (el.textContent || '').trim().slice(0, 120);
  const value = ('value' in el) ? String(el.value).slice(0, 200) : '';
  const label = el.getAttribute('aria-label') || '';
  return [el.tagName, el.id || '', el.getAttribute('name') || '', label, text, value].join('|');
}})()"#,
        selector = js_string(selector)
    )
}

/// The page reports its own URL/title (the Swift reads `webView.url` /
/// `webView.title` directly; wry has no synchronous accessor).
const PAGE_STATE_JS: &str = r#"(() => {
  return JSON.stringify({url: location.href || '', title: document.title || ''});
})()"#;

/// The Swift `SessionBrowserDriver.dataPreview`: a bounded single-line
/// preview of typed text for the approval row.
fn data_preview(text: &str, limit: usize) -> String {
    let clean = text
        .replace('\n', "↵")
        .replace('\r', "")
        .replace('\t', " ");
    if clean.chars().count() <= limit {
        return clean;
    }
    let mut prefix: String = clean.chars().take(limit).collect();
    prefix.push('…');
    prefix
}

/* ─────────────── chat registry + shell sync (sidecar glue) ────────────── */

/// The shell's installed drivers, one per chat key (the Swift's
/// sidecar keeps one `SessionBrowserDriver` per session). The registry
/// owns window cleanup: sessions drop their `Arc` clones when they
/// close, but the window is only destroyed on an explicit shutdown.
#[derive(Default)]
pub struct DriverRegistry {
    drivers: Mutex<HashMap<String, Arc<WryBrowserDriver>>>,
}

impl DriverRegistry {
    pub fn get(&self, chat_key: &str) -> Option<Arc<WryBrowserDriver>> {
        self.drivers
            .lock()
            .ok()
            .and_then(|drivers| drivers.get(chat_key).cloned())
    }

    pub fn put(&self, chat_key: &str, driver: Arc<WryBrowserDriver>) {
        if let Ok(mut drivers) = self.drivers.lock() {
            drivers.insert(chat_key.to_string(), driver);
        }
    }

    /// Remove the chat's driver and shut its window down.
    pub fn remove(&self, chat_key: &str) {
        if let Ok(mut drivers) = self.drivers.lock() {
            if let Some(driver) = drivers.remove(chat_key) {
                driver.shutdown();
            }
        }
    }

    /// Shut every driver down (app quit).
    pub fn clear(&self) {
        if let Ok(mut drivers) = self.drivers.lock() {
            for (_, driver) in drivers.drain() {
                driver.shutdown();
            }
        }
    }
}

/// The hidden window label for a chat key: prefix + sanitized slug +
/// a short hash so two messy keys never collide on one label.
fn window_label(chat_key: &str) -> String {
    let mut slug: String = chat_key
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() { ch } else { '-' }
        })
        .collect();
    slug.truncate(32);
    let hash = format!("{:x}", seahash(chat_key.as_bytes()));
    format!("{WINDOW_LABEL_PREFIX}{slug}-{}", &hash[hash.len().saturating_sub(8)..])
}

/// FNV-1a (the Swift `WebBox.ruleIdentifier` uses the same constants).
fn seahash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// The sidecar's `syncBrowserDriver`: keep a host driver installed for the
/// chat exactly while the project's browsing switch is on. The harness
/// clears its driver slot itself when browsing goes off (see
/// `HarnessSession::update_settings`); this also shuts the hidden window
/// down, and re-installs the driver (with a refreshed policy) whenever
/// browsing is on — including after an off → on cycle.
pub fn sync_session_driver(
    app: &AppHandle,
    registry: &DriverRegistry,
    session: &HarnessSession,
    chat_key: &str,
    settings: Option<&BrowserSettings>,
    visit_journal: Option<PathBuf>,
) {
    let Some(settings) = settings.filter(|settings| settings.enabled) else {
        registry.remove(chat_key);
        return;
    };
    match registry.get(chat_key) {
        Some(driver) => driver.update_policy(settings),
        None => {
            let driver = Arc::new(WryBrowserDriver::new(
                app.clone(),
                chat_key,
                Arc::clone(session.interaction()),
                Arc::clone(session.sink()),
                session.project_root_path().to_path_buf(),
                BrowserPolicy::from_settings(settings),
                visit_journal,
            ));
            registry.put(chat_key, driver);
        }
    }
    // Re-assert the session slot: a settings update that left browsing
    // off cleared it, and the shell is the only one that reinstalls.
    if session.browser_driver().is_none() {
        if let Some(driver) = registry.get(chat_key) {
            session.set_browser_driver(Some(driver));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collecting event sink for navigation-policy tests.
    struct CollectingSink {
        events: std::sync::Mutex<Vec<EventMessage>>,
    }

    impl EventSink for CollectingSink {
        fn emit(&self, event: EventMessage) {
            self.events.lock().unwrap().push(event);
        }
    }

    impl CollectingSink {
        fn take(&self) -> Vec<EventMessage> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }
    }

    fn test_state(allowed_hosts: Vec<String>) -> Arc<Mutex<WebBoxState>> {
        Arc::new(Mutex::new(WebBoxState {
            window: None,
            loaded: false,
            generation: 1,
            nav_waiter: None,
            allowed_hosts,
            current_url: String::new(),
            current_title: String::new(),
            visit_journal: None,
        }))
    }

    #[test]
    fn denied_redirect_fails_the_pending_load_with_host_not_allowed() {
        // W7: the driver's own load redirected off-list must fail fast
        // with HostNotAllowed, not hang until the 20 s watchdog reports
        // a fake timeout.
        let state = test_state(vec!["example.com".to_string()]);
        let (sender, receiver) = oneshot::channel();
        state.lock().unwrap().nav_waiter = Some(sender);
        let sink_arc = Arc::new(CollectingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let sink: Arc<dyn EventSink> = sink_arc.clone();
        let allowed = decide_navigation(
            &state,
            &sink,
            &Url::parse("https://evil.example/redirect").unwrap(),
        );
        assert!(!allowed);
        assert_eq!(
            receiver.blocking_recv(),
            Ok(Err(BrowserError::HostNotAllowed("evil.example".to_string())))
        );
        assert!(state.lock().unwrap().nav_waiter.is_none());
        // No visit line here: the harness records the refused load from
        // the returned error (see navigate_inner's Err arm).
        assert!(sink_arc.take().is_empty());
    }

    #[test]
    fn denied_page_navigation_without_a_load_emits_a_refused_visit() {
        // No load in flight: a page-initiated off-list navigation is a
        // refused visit line, and no waiter is disturbed.
        let state = test_state(vec!["example.com".to_string()]);
        let sink_arc = Arc::new(CollectingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let sink: Arc<dyn EventSink> = sink_arc.clone();
        let allowed = decide_navigation(
            &state,
            &sink,
            &Url::parse("https://evil.example/").unwrap(),
        );
        assert!(!allowed);
        let events = sink_arc.take();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            EventMessage::BrowserVisit { ok: false, host, .. } if host == "evil.example"
        ));
    }

    #[test]
    fn denied_page_navigation_is_journaled_when_a_journal_path_is_set() {
        // W8 (partial close): page-initiated refusals were broadcast-only —
        // an emit failure lost them. With a journal path the driver
        // records them durably too.
        let temp = tempfile::tempdir().unwrap();
        let journal = temp.path().join("engine/browser-visits-chat.jsonl");
        let state = test_state(vec!["example.com".to_string()]);
        state.lock().unwrap().visit_journal = Some(journal.clone());
        let sink = Arc::new(CollectingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let sink: Arc<dyn EventSink> = sink.clone();
        let allowed = decide_navigation(
            &state,
            &sink,
            &Url::parse("https://evil.example/").unwrap(),
        );
        assert!(!allowed);
        let rows: Vec<Value> = std::fs::read_to_string(&journal)
            .expect("the driver must journal the page-initiated refusal")
            .lines()
            .map(|line| serde_json::from_str(line).expect("journal row is JSON"))
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["host"], "evil.example");
        assert_eq!(rows[0]["ok"], false);
    }

    /* ── the Swift's JS, replicated exactly ───────────────────────── */

    #[test]
    fn js_string_escapes_like_the_swift() {
        assert_eq!(js_string("plain"), "'plain'");
        assert_eq!(js_string("it's"), "'it\\'s'");
        assert_eq!(js_string("a\\b"), "'a\\\\b'");
        assert_eq!(js_string("line\nbreak"), "'line\\nbreak'");
        assert_eq!(js_string("carriage\rreturn"), "'carriage\\rreturn'");
        assert_eq!(js_string(""), "''");
        // Selector with a quote: the escaping keeps the literal valid.
        assert_eq!(
            js_string("input[name=\"q\"]"),
            "'input[name=\"q\"]'"
        );
    }

    #[test]
    fn snapshot_js_matches_the_swift_snippet() {
        // The exact selector list and limits from Browser.swift.
        assert!(SNAPSHOT_JS.contains(
            "'a, button, input, textarea, select, [role=\"button\"], [onclick]'"
        ));
        assert!(SNAPSHOT_JS.contains(".slice(0, 8000)"));
        assert!(SNAPSHOT_JS.contains(".slice(0, 60)"));
        assert!(SNAPSHOT_JS.contains(".slice(0, 80)"));
        assert!(SNAPSHOT_JS.contains("}).join('\\n')"), "newline join");
        assert!(SNAPSHOT_JS.contains("' — '"), "em-dash label separator");
        assert!(SNAPSHOT_JS.contains("CSS.escape(s)"));
        assert!(SNAPSHOT_JS.contains("replace(/[^a-zA-Z0-9_-]/g, '')"));
        assert!(SNAPSHOT_JS
            .contains("el.getAttribute('placeholder')"));
        assert!(SNAPSHOT_JS.contains("JSON.stringify({title, url, text, clickable})"));
    }

    #[test]
    fn click_and_type_js_match_the_swift_snippets() {
        let click = click_js("#docs");
        assert!(click.contains("document.querySelector('#docs')"));
        assert!(click.contains("return 'missing'"));
        assert!(click.contains("el.scrollIntoView({block:'center', inline:'center'});"));
        assert!(click.contains("el.click();"));
        assert!(click.contains("return 'ok'"));

        let typed = type_js("input[name=\"q\"]", "hello\nworld");
        assert!(typed.contains("document.querySelector('input[name=\"q\"]')"));
        assert!(typed.contains("el.focus();"));
        assert!(typed.contains("el.value = 'hello\\nworld';"));
        assert!(typed.contains("new Event('input', {bubbles:true})"));
        assert!(typed.contains("new Event('change', {bubbles:true})"));
        assert!(typed.contains("el.textContent = 'hello\\nworld';"));
        assert!(typed.contains("return 'ok'"));
    }

    #[test]
    fn element_signature_js_matches_the_swift_snippet() {
        let js = element_signature_js("#a-b");
        assert!(js.contains("document.querySelector('#a-b')"));
        assert!(js.contains("return '';"));
        assert!(js.contains(".slice(0, 120)"));
        assert!(js.contains(".slice(0, 200)"));
        assert!(
            js.contains("[el.tagName, el.id || '', el.getAttribute('name') || '', label, text, value].join('|')")
        );
    }

    /* ── the eval envelope ─────────────────────────────────────────── */

    #[test]
    fn wrap_for_eval_builds_the_envelope() {
        let wrapped = wrap_for_eval("(() => 1)()");
        assert!(wrapped.starts_with("(() => {"));
        assert!(wrapped.contains("const value = (() => 1)();"));
        assert!(wrapped.contains("__vc3eval: true"));
        assert!(wrapped.contains("catch (error)"));
    }

    #[test]
    fn parse_eval_result_unwraps_values_and_errors() {
        // A JS string comes back as the JSON text of the envelope string.
        let value = parse_eval_result("\"{\\\"__vc3eval\\\":true,\\\"value\\\":\\\"ok\\\"}\"").unwrap();
        assert_eq!(value, "ok");
        let error = parse_eval_result(
            "\"{\\\"__vc3eval\\\":true,\\\"error\\\":\\\"TypeError: x is not a function\\\"}\"",
        )
        .unwrap_err();
        assert!(error.message().contains("script raised: TypeError"));
        // No result: the script threw or the page navigated away.
        let empty = parse_eval_result("").unwrap_err();
        assert!(empty.message().contains("produced no result"));
        let non_string = parse_eval_result("42").unwrap_err();
        assert!(non_string.message().contains("non-string result"));
        let not_envelope = parse_eval_result("\"just text\"").unwrap_err();
        assert!(not_envelope.message().contains("eval envelope"));
    }

    /* ── the navigation gate ───────────────────────────────────────── */

    #[test]
    fn navigation_gate_matches_the_swift_allows_rule() {
        let hosts = vec!["example.com".to_string()];
        let about = Url::parse("about:blank").unwrap();
        assert!(navigation_allowed(&hosts, &about), "the empty page is allowed");
        assert!(navigation_allowed(&hosts, &Url::parse("https://example.com/docs").unwrap()));
        assert!(navigation_allowed(&hosts, &Url::parse("http://EXAMPLE.com").unwrap()));
        // Off-list hosts, subdomains and empty hosts are refused.
        assert!(!navigation_allowed(&hosts, &Url::parse("https://evil.example").unwrap()));
        assert!(!navigation_allowed(&hosts, &Url::parse("https://www.example.com").unwrap()));
        assert!(!navigation_allowed(&hosts, &Url::parse("data:text/html,hi").unwrap()));
        // A local literal is refused even when someone listed it.
        let with_local = vec!["127.0.0.1".to_string()];
        assert!(!navigation_allowed(&with_local, &Url::parse("http://127.0.0.1:3000").unwrap()));
    }

    /* ── wording helpers ───────────────────────────────────────────── */

    #[test]
    fn data_preview_matches_the_swift() {
        assert_eq!(data_preview("one two", 120), "one two");
        assert_eq!(data_preview("a\nb\rc\td", 120), "a↵bc d");
        let long = "x".repeat(130);
        let preview = data_preview(&long, 120);
        assert_eq!(preview.chars().count(), 121);
        assert!(preview.ends_with('…'));
    }

    #[test]
    fn window_labels_are_prefixed_slugs_with_a_hash() {
        let label = window_label("default");
        assert!(label.starts_with(WINDOW_LABEL_PREFIX));
        assert!(label.len() > WINDOW_LABEL_PREFIX.len());
        assert!(label.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-'));
        assert_eq!(label, window_label("default"), "stable per chat key");
        assert_ne!(label, window_label("other chat"), "distinct per chat key");
        let messy = window_label("chat/with spaces and ✨ unicode");
        assert!(messy.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-'));
    }

    #[test]
    fn seahash_matches_the_swift_fnv_constants() {
        // Swift `WebBox.ruleIdentifier("x")` — FNV-1a over UTF-8.
        let mut hash: u64 = 0xcbf29ce484222325;
        for byte in b"x" {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        assert_eq!(seahash(b"x"), hash);
    }
}
