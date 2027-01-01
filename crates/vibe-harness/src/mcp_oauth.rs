//! MCP OAuth layer, ported from AgentCore's Swift MCP OAuth files.
//!
//! Ported pieces and their Swift sources:
//!
//! | Rust                                   | Swift                                  |
//! |----------------------------------------|----------------------------------------|
//! | [`McpPkcePair`] / [`generate_state_token`] | `MCPPKCE.swift` (`MCPPKCEPair`)    |
//! | [`McpOAuthConfig`]                     | `MCPOAuthCoordinator.swift` (`MCPOAuthConfig`) |
//! | [`McpOAuthCredential`] / [`McpTokenStore`] | `MCPTokenStore.swift` (`MCPOAuthCredential`, `MCPTokenStore`) |
//! | [`McpCallbackServer`] / [`McpOAuthCallback`] | `MCPCallbackServer.swift`          |
//! | [`McpOAuthCoordinator`] / [`McpPendingAuthorization`] | `MCPOAuthCoordinator.swift` |
//! | [`McpSessionHolder`]                   | `MCPSessionHolder.swift`                |
//!
//! Constants preserved from Swift:
//! - PKCE verifier: **32 random bytes → 43 base64url chars** (the RFC 7636
//!   §4.1 minimum); challenge is `BASE64URL(SHA256(verifier))`, method
//!   **S256** (`MCPPKCEPair.generate`).
//! - state token: **32 random bytes → 43 base64url chars**
//!   (`generateStateToken`).
//! - proactive refresh buffer: **30 s** before expiry
//!   (`MCPOAuthCredential.isExpired(refreshBuffer: 30)`, Grok's
//!   `REFRESH_BUFFER_SECS`).
//! - callback wait timeout: **300 s** (`runInteractiveFlow` passes
//!   `timeout: 300` to `waitForCallback`).
//! - callback path `/callback` on `127.0.0.1` (RFC 8252 loopback
//!   redirects; `MCPCallbackServer.path`).
//! - token store key: `"serverName:serverURL"` (`MCPOAuthCoordinator.tokenKey`).
//!
//! Deviations from Swift (each honest about what moved where):
//!
//! - **No user-agent opening.** Swift's `runInteractiveFlow` opens the
//!   authorize URL via `NSWorkspace` (`openInBrowser`). The harness has no
//!   browser: [`McpOAuthCoordinator::begin_authorization`] starts the
//!   callback server and returns the authorize URL to the caller (the
//!   Tauri shell opens it later), and
//!   [`McpOAuthCoordinator::complete_authorization`] finishes the flow.
//!   `ensure_authenticated` therefore only performs the non-interactive
//!   load/refresh path plus the in-process dedup wait — it never opens a
//!   browser.
//! - **No metadata discovery.** Swift's `MCPOAuthCoordinator` has no
//!   `/.well-known/oauth-protected-resource` or
//!   `/oauth-authorization-server` discovery either — the client id,
//!   authorize URL and token URL arrive statically via
//!   [`McpOAuthConfig`], stored alongside the server config. Nothing is
//!   stubbed for a flow Swift does not implement.
//! - **Token store path.** Swift stores `~/.vibecoder/mcp_credentials.json`
//!   (a process-global home-directory file). The harness keeps all
//!   engine state under the session-owned store directory, the way
//!   `hooks.rs` (`<store_dir>/engine/hooks.json`) and `journal.rs`
//!   (`<store_dir>/recovery-*/…`) do, so the default path here is
//!   `<store_dir>/engine/mcp_credentials.json` (see
//!   [`McpTokenStore::default_path`]). File format and keying are
//!   identical to Swift.
//! - **No cross-process lock.** Swift's Layer-1 dedup (`MCPCrossProcessLock`,
//!   flock on `~/.vibecoder/mcp_auth_{name}.lock`) coordinates *multiple
//!   VibeCoder processes sharing one home token store*. The Rust store is
//!   per-session-store-dir, so there is nothing cross-process to share;
//!   the layer is absent, not stubbed. The Layer-2 in-process dedup
//!   (`inFlight` task map keyed by server name) **is** ported — as a
//!   per-server async mutex held across the interactive flow.
//! - **Coordinator scope.** Swift uses process-global singletons
//!   (`MCPOAuthCoordinator.shared`, `MCPSessionHolder.shared`). The
//!   harness owns one coordinator + holder per `HarnessSession`, because
//!   each session owns its own store dir (and therefore its own token
//!   file). Cross-turn pool sharing — the actual point of
//!   `MCPSessionHolder` — is preserved.
//! - **Transport wire names in the holder fingerprint.** Swift
//!   interpolates `MCPServerTransport.rawValue` (`"streamableHttp"`);
//!   the Rust protocol wire name for that transport is `"http"`. The
//!   fingerprint is process-internal (it only has to discriminate
//!   configs), so the Rust wire name is used.
//!
//! Tauri shell integration is out of scope for this port: the status /
//! begin / complete hooks live on [`McpOAuthCoordinator`] (and are
//! reachable from the engine via `HarnessSession::mcp_oauth`), but no UI
//! drives them here.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::Duration;
use uuid::Uuid;

use crate::mcp::{McpPool, McpServerConfig};
use crate::tools::ToolSchema;

// ───────────────────────────── constants ─────────────────────────────

/// Random bytes behind the PKCE verifier and the state token
/// (Swift: `SecRandomCopyBytes(kSecRandomDefault, 32, …)`).
pub const OAUTH_RANDOM_BYTES: usize = 32;

/// Seconds before expiry at which a credential counts as expired so we
/// proactively refresh (Swift `MCPOAuthCredential.isExpired` default
/// `refreshBuffer: 30`, matching Grok's `REFRESH_BUFFER_SECS`).
pub const REFRESH_BUFFER_SECS: f64 = 30.0;

/// How long the interactive flow waits for the loopback redirect
/// (Swift `runInteractiveFlow`: `callbackServer.waitForCallback(timeout: 300)`).
pub const OAUTH_CALLBACK_TIMEOUT_SECS: f64 = 300.0;

/// The loopback path the callback server answers
/// (Swift `MCPCallbackServer.path`).
pub const CALLBACK_PATH: &str = "/callback";

/// The "you can close this tab" page served on a successful callback
/// (Swift `MCPCallbackServer.handle(connection:)`, byte-for-byte).
const AUTHORIZED_HTML: &str = concat!(
    "<!DOCTYPE html><html><head><meta charset=\"utf-8\">",
    "<title>Authorized</title>",
    "<style>body{font-family:-apple-system,sans-serif;",
    "text-align:center;padding:3rem;color:#333;}",
    "h1{color:#34c759;}</style></head>",
    "<body><h1>✅ Authorized</h1>",
    "<p>You can close this tab and return to VibeCode.</p>",
    "</body></html>"
);

// ───────────────────────────── PKCE ─────────────────────────────

/// PKCE (RFC 7636) code challenge + verifier pair, using the S256 method
/// (Swift `MCPPKCEPair`).
///
/// - `verifier`: random 43-char URL-safe string stored client-side only,
///   sent to the token endpoint with the authorization code.
/// - `challenge`: `BASE64URL(SHA256(verifier))`, sent in the authorize URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpPkcePair {
    pub verifier: String,
    pub challenge: String,
}

impl McpPkcePair {
    /// S256 code challenge method string — the only method we support
    /// (Swift `MCPPKCEPair.method`).
    pub const METHOD: &'static str = "S256";

    /// Generate a new random PKCE pair (S256 method). 32 raw bytes → 43
    /// base64url chars, the RFC 7636 §4.1 minimum-length verifier.
    ///
    /// Swift falls back to `UInt8.random` if `SecRandomCopyBytes` fails;
    /// the Rust port treats OS randomness failure as unrecoverable
    /// (getrandom only fails on broken systems).
    pub fn generate() -> Self {
        let mut bytes = [0u8; OAUTH_RANDOM_BYTES];
        getrandom::getrandom(&mut bytes).expect("OS randomness unavailable for PKCE");
        let verifier = base64url(&bytes);
        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = base64url(&digest);
        Self { verifier, challenge }
    }

    /// Validate the pair — the challenge must equal S256(verifier)
    /// (Swift `isValid()`).
    pub fn is_valid(&self) -> bool {
        let digest = Sha256::digest(self.verifier.as_bytes());
        base64url(&digest) == self.challenge
    }
}

/// URL-safe unpadded Base64 (RFC 4648 §5) — Swift `base64URLEncode`
/// (`+`→`-`, `/`→`_`, padding stripped).
pub fn base64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// Random alphanumeric state token for CSRF protection (OAuth 2.0 state
/// parameter, RFC 6749 §10.12). 32 bytes → 43 url-safe chars
/// (Swift `generateStateToken`).
pub fn generate_state_token() -> String {
    let mut bytes = [0u8; OAUTH_RANDOM_BYTES];
    getrandom::getrandom(&mut bytes).expect("OS randomness unavailable for state token");
    base64url(&bytes)
}

// ───────────────────────────── errors ─────────────────────────────

/// Ported from Swift `MCPOAuthError`. The `lockAcquisitionFailed` case is
/// not ported — it belongs to the (deliberately absent) cross-process
/// flock lock; see the module docs.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum McpOAuthError {
    /// Swift `.callbackServerStartFailed` —
    /// "Could not start OAuth callback server: {0}".
    #[error("Could not start OAuth callback server: {0}")]
    CallbackServerStartFailed(String),
    /// Swift `.tokenExchangeFailed` —
    /// "OAuth token exchange failed: {0}". Carries the authorize-URL,
    /// callback-timeout, state-mismatch, token-endpoint and parsing
    /// failures, exactly like Swift.
    #[error("OAuth token exchange failed: {0}")]
    TokenExchangeFailed(String),
    /// Swift `.noRefreshToken` —
    /// "No refresh token available — user must re-authenticate".
    #[error("No refresh token available — user must re-authenticate")]
    NoRefreshToken,
    /// Swift `.missingOAuthConfig` —
    /// "Server has no OAuth configuration (client ID, auth/token URLs)".
    #[error("Server has no OAuth configuration (client ID, auth/token URLs)")]
    MissingOAuthConfig,
}

// ───────────────────────────── config ─────────────────────────────

/// OAuth configuration for a single MCP server (Swift `MCPOAuthConfig`,
/// including its exact wire keys). Stored alongside `McpServerConfig` —
/// per-provider values (client id, authorize/token URLs, scopes) arrive
/// statically; Swift has no discovery step and neither does this port.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpOAuthConfig {
    /// Client ID registered with the authorization server.
    #[serde(rename = "client_id")]
    pub client_id: String,
    /// Authorization endpoint URL (where the browser goes for consent).
    #[serde(rename = "authorization_url")]
    pub authorization_url: String,
    /// Token endpoint URL (where we exchange the code for tokens).
    #[serde(rename = "token_url")]
    pub token_url: String,
    /// OAuth scopes to request, space-separated when serialized
    /// (e.g. "repo issues"). Defaults to empty on decode.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Optional client secret (confidential clients). Most MCP servers
    /// use public clients (native apps) where this is `None`.
    #[serde(
        rename = "client_secret",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub client_secret: Option<String>,
    /// Optional fixed callback port. If `None`, an ephemeral port is used.
    #[serde(
        rename = "callback_port",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub callback_port: Option<u16>,
}

// ───────────────────────────── credential + token store ─────────────────────────────

/// A stored OAuth credential entry (Swift `MCPOAuthCredential`, mirroring
/// rmcp's `StoredCredentials`). Wire field names match Swift's
/// synthesized Codable keys exactly (`clientID`, `accessToken`, …).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpOAuthCredential {
    /// Client ID used to obtain this token (for refresh).
    #[serde(rename = "clientID")]
    pub client_id: String,
    /// Bearer access token sent in the `Authorization` header.
    #[serde(rename = "accessToken")]
    pub access_token: String,
    /// Optional refresh token (RFC 6749 §6) for renewing access.
    #[serde(rename = "refreshToken")]
    pub refresh_token: Option<String>,
    /// Granted scopes (for display / debugging).
    #[serde(rename = "scopes")]
    pub scopes: Vec<String>,
    /// Token expiry as a UTC epoch timestamp (seconds). `None` = no expiry.
    #[serde(rename = "expiresAt")]
    pub expires_at: Option<f64>,
    /// When the token was last refreshed (epoch seconds).
    #[serde(rename = "receivedAt")]
    pub received_at: f64,
}

impl McpOAuthCredential {
    pub fn new(
        client_id: impl Into<String>,
        access_token: impl Into<String>,
        refresh_token: Option<String>,
        scopes: Vec<String>,
        expires_at: Option<f64>,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            access_token: access_token.into(),
            refresh_token,
            scopes,
            expires_at,
            received_at: now_secs(),
        }
    }

    /// Whether the token has expired, with a refresh buffer so we
    /// proactively refresh before the server returns 401
    /// (Swift `isExpired(refreshBuffer:)`: `now + buffer >= expiresAt`).
    pub fn is_expired_with_buffer(&self, refresh_buffer: f64) -> bool {
        match self.expires_at {
            Some(expires_at) => now_secs() + refresh_buffer >= expires_at,
            None => false,
        }
    }

    /// Expired with the default 30 s refresh buffer
    /// (Swift `isExpired()` default parameter).
    pub fn is_expired(&self) -> bool {
        self.is_expired_with_buffer(REFRESH_BUFFER_SECS)
    }

    /// Time until expiry, in seconds. `None` if no expiry is known
    /// (Swift `timeUntilExpiry`).
    pub fn time_until_expiry(&self) -> Option<f64> {
        self.expires_at.map(|expires_at| (expires_at - now_secs()).max(0.0))
    }
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or_default()
}

/// File-based credential store for MCP OAuth tokens (Swift `MCPTokenStore`).
///
/// One JSON file holding a map of `"serverName:serverURL"` →
/// [`McpOAuthCredential`], with atomic temp+rename writes and 0600
/// permissions (no window where secrets are world-readable). A missing,
/// empty or corrupt file is treated as "no credentials": Swift returns
/// `[:]`/`nil` and lets the next save replace the file, and so does this
/// port.
///
/// Swift's shared singleton lives at `~/.vibecoder/mcp_credentials.json`;
/// this port anchors the file under the engine-owned store dir (see
/// [`McpTokenStore::default_path`]).
pub struct McpTokenStore {
    path: PathBuf,
    /// Serializes load/save within the process (Swift's serial DispatchQueue).
    io: Mutex<()>,
}

impl McpTokenStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            io: Mutex::new(()),
        }
    }

    /// Default store location for a harness session's store dir,
    /// mirroring where `hooks.rs` anchors `hooks.json`:
    /// `<store_dir>/engine/mcp_credentials.json`. Swift's path
    /// (`~/.vibecoder/mcp_credentials.json`) is home-global; the harness
    /// keeps all engine state session-scoped — see the module docs.
    pub fn default_path(store_dir: &Path) -> PathBuf {
        store_dir.join("engine").join("mcp_credentials.json")
    }

    /// The store's file path (for diagnostics + tests; Swift `url`).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load a credential by key (`"serverName:serverURL"`).
    pub fn load(&self, key: &str) -> Option<McpOAuthCredential> {
        let _guard = self.io.lock().expect("mcp token store lock");
        self.read_all().and_then(|entries| {
            entries
                .get(key)
                .and_then(|value| serde_json::from_value(value.clone()).ok())
        })
    }

    /// Save a credential under `key`. Atomically rewrites the whole file
    /// (load existing entries, update this one, temp+rename).
    pub fn save(&self, key: &str, credential: &McpOAuthCredential) -> Result<(), String> {
        let _guard = self.io.lock().expect("mcp token store lock");
        let mut entries = self.read_all().unwrap_or_default();
        let value = serde_json::to_value(credential)
            .map_err(|error| format!("failed to encode credentials JSON: {error}"))?;
        entries.insert(key.to_string(), value);
        self.write_all(&entries)
    }

    /// Clear a single server's stored credentials (sign-out).
    pub fn clear(&self, key: &str) -> Result<(), String> {
        let _guard = self.io.lock().expect("mcp token store lock");
        let mut entries = self.read_all().unwrap_or_default();
        entries.remove(key);
        self.write_all(&entries)
    }

    /// Whether any credential exists for this server (UI status display).
    pub fn has_credential(&self, key: &str) -> bool {
        self.load(key).is_some()
    }

    /// Read all entries from disk. `None` if the file is missing, empty
    /// or corrupt (a corrupt store is treated as empty — re-auth will
    /// replace it, exactly like Swift's `readAll`).
    fn read_all(&self) -> Option<Map<String, Value>> {
        let data = std::fs::read(&self.path).ok()?;
        if data.is_empty() {
            return None;
        }
        serde_json::from_slice(&data).ok()
    }

    /// Atomic write: temp file with 0600 perms in the same directory
    /// (same filesystem → rename is atomic), then rename over the
    /// target, then re-assert 0600 on the final file (Swift `writeAll` —
    /// permissions are set *before* the rename so the final file is
    /// never world-readable, even for a moment).
    fn write_all(&self, entries: &Map<String, Value>) -> Result<(), String> {
        let directory = self
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&directory)
            .map_err(|error| format!("could not create credentials directory: {error}"))?;

        let data = serde_json::to_vec(entries)
            .map_err(|error| format!("failed to encode credentials JSON: {error}"))?;

        let tmp = directory.join(format!(".mcp_credentials.tmp.{}", Uuid::new_v4()));
        let result = (|| {
            std::fs::write(&tmp, &data).map_err(|error| error.to_string())?;
            set_owner_only(&tmp);
            // rename over an existing destination is atomic on unix; Swift
            // uses replaceItemAt for the same effect.
            std::fs::rename(&tmp, &self.path).map_err(|error| error.to_string())?;
            set_owner_only(&self.path);
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

#[cfg(unix)]
fn set_owner_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_owner_only(_path: &Path) {}

// ───────────────────────────── callback server ─────────────────────────────

/// The parsed OAuth callback: authorization code + state token
/// (Swift `MCPOAuthCallback`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpOAuthCallback {
    pub code: String,
    pub state: String,
}

struct CallbackShared {
    /// Armed at `start` so a redirect that lands before anyone waits is
    /// buffered — the observable behavior of Swift's `pendingCallback`
    /// slot, implemented by the oneshot channel itself.
    callback_tx: Mutex<Option<oneshot::Sender<McpOAuthCallback>>>,
    callback_rx: Mutex<Option<oneshot::Receiver<McpOAuthCallback>>>,
    accept: Mutex<Option<tokio::task::AbortHandle>>,
}

/// A loopback HTTP server that receives OAuth callbacks
/// (Swift `MCPCallbackServer`).
///
/// Listens on `127.0.0.1` with an OS-assigned ephemeral port (or a fixed
/// port when configured — `McpOAuthConfig::callback_port`). When a browser
/// redirect arrives at `/callback`, it parses `code` and `state`, signals
/// the waiting coordinator, and responds with a "you can close this tab"
/// page. Loopback redirects for native apps are authorized by
/// RFC 8252 §7.3 — the OS prevents other hosts from binding our port.
///
/// Port strategy: Swift binds a throwaway BSD socket to `127.0.0.1:0`,
/// reads the assigned port back via `getsockname`, closes it, and
/// re-listens on that port (NWListener cannot report its bound endpoint).
/// tokio's `TcpListener` reports the OS-assigned port directly, so a
/// single bind to `127.0.0.1:0` achieves the same guarantee without the
/// discover-then-rebind race.
pub struct McpCallbackServer {
    port: u16,
    redirect_uri: String,
    shared: Arc<CallbackShared>,
}

impl McpCallbackServer {
    /// Path the server responds to (Swift `MCPCallbackServer.path`).
    pub const PATH: &'static str = CALLBACK_PATH;

    /// Start the listener. `preferred_port == 0` asks the OS for an
    /// ephemeral loopback port (Swift `start(preferredPort:)`). Returns
    /// the started server whose [`McpOAuthCallbackServer::redirect_uri`]
    /// is what the authorize URL must carry.
    pub async fn start(preferred_port: u16) -> Result<Self, McpOAuthError> {
        let bind_addr = if preferred_port == 0 {
            "127.0.0.1:0".to_string()
        } else {
            format!("127.0.0.1:{preferred_port}")
        };
        let listener = TcpListener::bind(&bind_addr)
            .await
            .map_err(|error| McpOAuthError::CallbackServerStartFailed(error.to_string()))?;
        let port = listener
            .local_addr()
            .map_err(|error| McpOAuthError::CallbackServerStartFailed(error.to_string()))?
            .port();

        let (sender, receiver) = oneshot::channel();
        let shared = Arc::new(CallbackShared {
            callback_tx: Mutex::new(Some(sender)),
            callback_rx: Mutex::new(Some(receiver)),
            accept: Mutex::new(None),
        });
        let accept_shared = Arc::clone(&shared);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let shared = Arc::clone(&accept_shared);
                tokio::spawn(async move {
                    handle_callback_connection(socket, shared).await;
                });
            }
        });
        shared
            .accept
            .lock()
            .expect("callback server lock")
            .replace(accept_task.abort_handle());

        Ok(Self {
            port,
            redirect_uri: format!("http://127.0.0.1:{port}{}", Self::PATH),
            shared,
        })
    }

    /// The redirect URI to send in the authorize URL —
    /// `http://127.0.0.1:{port}/callback` (Swift `redirectURI`).
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// The actual bound port (Swift `port`).
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Await the OAuth callback. Resolves with `code` + `state`, or fails
    /// on timeout (Swift: `MCPOAuthError.tokenExchangeFailed("OAuth
    /// callback timed out after {n}s")`). One-shot: the server answers a
    /// single redirect; a second call is a caller bug and fails closed.
    pub async fn wait_for_callback(&self, timeout_secs: f64) -> Result<McpOAuthCallback, McpOAuthError> {
        let receiver = self
            .shared
            .callback_rx
            .lock()
            .expect("callback server lock")
            .take();
        let Some(receiver) = receiver else {
            return Err(McpOAuthError::TokenExchangeFailed(
                "OAuth callback was already consumed".into(),
            ));
        };
        match tokio::time::timeout(Duration::from_secs_f64(timeout_secs.max(0.0)), receiver).await
        {
            Ok(Ok(callback)) => Ok(callback),
            // Sender dropped: the server was stopped before the redirect arrived.
            Ok(Err(_)) => Err(McpOAuthError::TokenExchangeFailed(
                "OAuth callback server stopped before the redirect arrived".into(),
            )),
            Err(_) => Err(McpOAuthError::TokenExchangeFailed(format!(
                "OAuth callback timed out after {}s",
                timeout_secs as i64
            ))),
        }
    }

    /// Stop the server and release its resources. Anyone still awaiting
    /// a callback fails closed (Swift `stop` resumes the continuation
    /// with `CancellationError`).
    pub fn stop(&self) {
        if let Some(handle) = self
            .shared
            .accept
            .lock()
            .expect("callback server lock")
            .take()
        {
            handle.abort();
        }
        // Dropping the sender resolves any waiter with a "stopped" error.
        self.shared
            .callback_tx
            .lock()
            .expect("callback server lock")
            .take();
    }
}

impl Drop for McpCallbackServer {
    fn drop(&mut self) {
        // Swift deinit cancels the listener.
        self.stop();
    }
}

/// Handle a single incoming connection: read the request head (capped at
/// 8 KiB, Swift's `receive(maximumLength: 8192)`), enforce method/path,
/// extract `code` + `state`, respond, then deliver the callback to the
/// waiter exactly once.
async fn handle_callback_connection(mut socket: TcpStream, shared: Arc<CallbackShared>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if buffer.len() >= 8192 {
            buffer.truncate(8192);
            break;
        }
        match socket.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let Ok(text) = String::from_utf8(buffer) else {
        respond(&mut socket, 400, "Bad request").await;
        return;
    };

    // Parse the request line (e.g. "GET /callback?code=X&state=Y HTTP/1.1").
    let first_line = text.split("\r\n").next().unwrap_or_default();
    let mut parts = first_line.split(' ').filter(|part| !part.is_empty());
    let (method, target) = (parts.next(), parts.next());
    if method != Some("GET") || target.is_none() {
        respond(&mut socket, 405, "Method not allowed").await;
        return;
    }
    let target = target.expect("checked above");
    if !target.starts_with(CALLBACK_PATH) {
        respond(&mut socket, 404, "Not found").await;
        return;
    }

    let query = target
        .split_once('?')
        .map(|(_, query)| query)
        .unwrap_or_default();
    let params = parse_query_string(query);
    let (Some(code), Some(state)) = (params.get("code"), params.get("state")) else {
        respond(&mut socket, 400, "Missing code or state").await;
        return;
    };

    // Respond with the success page, then signal the waiting coordinator
    // (Swift responds before resuming the continuation).
    respond(&mut socket, 200, AUTHORIZED_HTML).await;
    if let Some(sender) = shared
        .callback_tx
        .lock()
        .expect("callback server lock")
        .take()
    {
        let _ = sender.send(McpOAuthCallback {
            code: code.clone(),
            state: state.clone(),
        });
    }
}

/// Send an HTTP response and close the connection (Swift `respond`).
async fn respond(socket: &mut TcpStream, status: u16, body: &str) {
    let status_text = if (200..=299).contains(&status) { "OK" } else { "Error" };
    let response = format!(
        "HTTP/1.1 {status} {status_text}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

/// Parse a URL query string into a map: `key=value` pairs separated by
/// `&`, values percent-decoded; pairs without `=` are skipped
/// (Swift `parseQueryString` — keys stay raw, malformed encodings fall
/// back to the raw value, and `+` is *not* treated as space).
fn parse_query_string(query: &str) -> HashMap<String, String> {
    let mut result = HashMap::new();
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let decoded = percent_decode(value).unwrap_or_else(|| value.to_string());
        result.insert(key.to_string(), decoded);
    }
    result
}

/// Percent-decode `%XX` sequences. Returns `None` on malformed input so
/// callers keep the raw string — the same contract as Swift's
/// `removingPercentEncoding` (which also rejects invalid UTF-8 results).
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let pair = bytes.get(index + 1..index + 3)?;
            let high = hex_value(pair[0])?;
            let low = hex_value(pair[1])?;
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// ───────────────────────────── coordinator ─────────────────────────────

/// Token-provider closure handed to the HTTP/SSE clients (Swift's
/// `setOAuthTokenProvider`): returns a fresh (possibly just-refreshed)
/// access token, or `None` when no credentials exist — the request then
/// goes out without an `Authorization` header and the server 401s.
pub type McpOAuthTokenProvider =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;

/// 401 hook handed to the HTTP/SSE clients (Swift's `setOAuthOnUnauthorized`):
/// marks the access token expired so the next provider call runs a refresh
/// instead of re-sending the same still-"valid" token.
pub type McpOAuthOnUnauthorized =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// What [`McpOAuthCoordinator::begin_authorization`] returns: either a
/// reusable valid token found in the store (another flow finished while
/// we waited — Swift's "token-before snapshot"), or the pending flow the
/// caller (the Tauri shell) must drive to completion.
pub enum McpAuthorizationStart {
    /// A valid access token already existed; no flow was started.
    AlreadyAuthenticated(String),
    /// The flow is armed: open [`McpPendingAuthorization::authorize_url`]
    /// in a browser, then call
    /// [`McpOAuthCoordinator::complete_authorization`].
    Pending(McpPendingAuthorization),
}

/// An armed Authorization Code + PKCE flow awaiting its browser redirect.
/// The Tauri shell opens [`authorize_url`](Self::authorize_url) in the
/// system browser; the loopback callback then lands on the harness-owned
/// [`McpCallbackServer`] and `complete_authorization` finishes the flow.
pub struct McpPendingAuthorization {
    /// Server name (token-store key part 1).
    pub server_name: String,
    /// Server base URL (token-store key part 2).
    pub server_url: String,
    /// The OAuth config the flow was started with.
    pub config: McpOAuthConfig,
    /// The authorize URL to open in a browser (Swift builds this and
    /// hands it to `NSWorkspace`; here it is returned to the caller).
    pub authorize_url: String,
    /// CSRF state token expected on the redirect.
    pub state: String,
    /// The PKCE pair; the verifier travels to the token endpoint.
    pub pkce: McpPkcePair,
    /// Loopback redirect URI (`http://127.0.0.1:{port}/callback`) — must
    /// be replayed verbatim at the token exchange.
    pub redirect_uri: String,
    key: String,
    callback: Arc<McpCallbackServer>,
    /// Held for its lifetime, never read: owning the guard keeps the
    /// per-server in-flight slot taken until the flow completes or the
    /// pending is dropped (Swift's `inFlight` registration/unregistration).
    #[allow(dead_code)]
    flight_guard: tokio::sync::OwnedMutexGuard<()>,
}

/// The OAuth coordinator (Swift `MCPOAuthCoordinator`). One instance is
/// shared across all MCP HTTP connections of a session so the in-process
/// dedup layer works.
///
/// The flow, split for a harness that has no browser of its own:
///
/// 1. [`ensure_authenticated`](Self::ensure_authenticated) — load +
///    proactive refresh; the non-interactive path used by the token
///    provider on every HTTP/SSE request.
/// 2. [`begin_authorization`](Self::begin_authorization) — the interactive
///    entry point (status/begin hook for the Tauri shell): starts the
///    loopback callback server, generates PKCE + state, and returns the
///    authorize URL to the caller. Swift runs this plus a browser open
///    inside `runInteractiveFlow`; here the caller opens the URL.
/// 3. [`complete_authorization`](Self::complete_authorization) — awaits
///    the redirect, validates state, exchanges the code, returns the
///    access token.
pub struct McpOAuthCoordinator {
    token_store: McpTokenStore,
    /// In-flight interactive flows, keyed by server name (Swift's
    /// `inFlight` map). The mutex is held for the duration of a flow;
    /// concurrent callers await it, then re-read the store.
    in_flight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    http: reqwest::Client,
}

impl McpOAuthCoordinator {
    pub fn new(token_store_path: impl Into<PathBuf>) -> Self {
        Self {
            token_store: McpTokenStore::new(token_store_path),
            in_flight: Mutex::new(HashMap::new()),
            http: reqwest::Client::new(),
        }
    }

    /// Build the token-store key for a server
    /// (Swift `tokenKey`: `"serverName:serverURL"`).
    pub fn token_key(server_name: &str, server_url: &str) -> String {
        format!("{server_name}:{server_url}")
    }

    /// Ensure we have a valid access token for the given server,
    /// refreshing if possible (Swift `ensureAuthenticated`).
    ///
    /// - `interactive: false` — exactly Swift's non-interactive path:
    ///   load → proactive refresh → `None` if no credentials. This is
    ///   what the token provider uses.
    /// - `interactive: true` — additionally waits for any in-flight
    ///   interactive flow for this server and re-reads the store
    ///   (Swift's Layer-2 dedup). Swift would then open the system
    ///   browser; the harness has no user agent, so nothing further is
    ///   started here — the shell drives
    ///   [`begin_authorization`](Self::begin_authorization) /
    ///   [`complete_authorization`](Self::complete_authorization)
    ///   instead.
    pub async fn ensure_authenticated(
        &self,
        server_name: &str,
        server_url: &str,
        config: &McpOAuthConfig,
        interactive: bool,
    ) -> Result<Option<String>, McpOAuthError> {
        let key = Self::token_key(server_name, server_url);

        // 1. Try to load + refresh existing credentials.
        if let Some(cred) = self.token_store.load(&key) {
            // Proactive refresh — 30 s buffer before expiry.
            if !cred.is_expired() {
                return Ok(Some(cred.access_token));
            }
            // Try refresh first (no browser needed).
            if let Some(refreshed) = self.try_refresh(&key, &cred, config).await {
                return Ok(Some(refreshed));
            }
            // Refresh failed — fall through to the interactive path.
        }

        if !interactive {
            return Ok(None);
        }

        // 2. In-process dedup: if another flow is already authenticating
        //    this server, wait for it and read the token from disk.
        let flight = self.flight_for(server_name);
        let _guard = flight.lock_owned().await;
        if let Some(cred) = self.token_store.load(&key) {
            if !cred.is_expired() {
                return Ok(Some(cred.access_token));
            }
        }

        // Swift runs the browser flow here. The harness returns without a
        // user agent; the caller drives begin/complete for the
        // interactive continuation.
        Ok(None)
    }

    /// Sign out of a server — clear its stored credentials
    /// (Swift `signOut`).
    pub fn sign_out(&self, server_name: &str, server_url: &str) {
        let _ = self.token_store.clear(&Self::token_key(server_name, server_url));
    }

    /// Whether a server has a usable OAuth session (Swift `isAuthenticated`):
    /// true when credentials exist and the access token is still valid
    /// (no buffer), or a refresh token exists so we can renew.
    pub fn is_authenticated(&self, server_name: &str, server_url: &str) -> bool {
        let key = Self::token_key(server_name, server_url);
        let Some(cred) = self.token_store.load(&key) else {
            return false;
        };
        if !cred.is_expired_with_buffer(0.0) {
            return true;
        }
        cred.refresh_token.is_some()
    }

    /// Force the next `ensure_authenticated` / token-provider call to
    /// treat the access token as expired so a refresh is attempted
    /// (Swift `invalidateAccessToken`, used on HTTP 401).
    pub fn invalidate_access_token(&self, server_name: &str, server_url: &str) {
        let key = Self::token_key(server_name, server_url);
        let Some(mut cred) = self.token_store.load(&key) else {
            return;
        };
        // Past expiry → isExpired() true → tryRefresh path on next ensure.
        cred.expires_at = Some(now_secs() - 1.0);
        let _ = self.token_store.save(&key, &cred);
    }

    /// Force a fresh interactive flow ("user clicked Re-authenticate";
    /// Swift `forceReauthenticate` — clear credentials, then start the
    /// interactive flow. Swift awaited its in-process browser flow and
    /// returned a success bool; here the started flow is handed back for
    /// the shell to drive).
    pub async fn force_reauthenticate(
        self: &Arc<Self>,
        server_name: &str,
        server_url: &str,
        config: &McpOAuthConfig,
    ) -> Result<McpAuthorizationStart, McpOAuthError> {
        self.sign_out(server_name, server_url);
        self.begin_authorization(server_name, server_url, config).await
    }

    /// Begin the interactive Authorization Code + PKCE flow
    /// (Swift `runInteractiveFlow`, minus the browser open):
    ///
    /// 1. Take the per-server in-flight slot (in-process dedup — a second
    ///    begin for the same server waits for the first).
    /// 2. Token-before snapshot: if a fresh token appeared while waiting,
    ///    reuse it — no flow needed.
    /// 3. Start the loopback callback server, generate PKCE + state, and
    ///    build the authorize URL.
    ///
    /// Returns the authorize URL for the caller to open (the Tauri shell
    /// owns the user agent); keep the returned pending flow and finish
    /// with [`complete_authorization`](Self::complete_authorization).
    pub async fn begin_authorization(
        self: &Arc<Self>,
        server_name: &str,
        server_url: &str,
        config: &McpOAuthConfig,
    ) -> Result<McpAuthorizationStart, McpOAuthError> {
        let key = Self::token_key(server_name, server_url);
        let flight = self.flight_for(server_name);
        let flight_guard = flight.lock_owned().await;

        // Token-before snapshot: another flow may have finished while we
        // waited for the in-flight slot — reuse its token, no flow needed.
        if let Some(cred) = self.token_store.load(&key) {
            if !cred.is_expired() {
                return Ok(McpAuthorizationStart::AlreadyAuthenticated(cred.access_token));
            }
        }

        // PKCE → state → callback server → authorize URL (Swift's order).
        let pkce = McpPkcePair::generate();
        let state = generate_state_token();
        let callback = McpCallbackServer::start(config.callback_port.unwrap_or(0)).await?;
        let authorize_url =
            build_authorize_url(config, callback.redirect_uri(), &state, &pkce)?;

        Ok(McpAuthorizationStart::Pending(McpPendingAuthorization {
            server_name: server_name.to_string(),
            server_url: server_url.to_string(),
            config: config.clone(),
            authorize_url,
            state,
            pkce,
            redirect_uri: callback.redirect_uri().to_string(),
            key,
            callback: Arc::new(callback),
            flight_guard,
        }))
    }

    /// Finish the interactive flow: await the loopback redirect (the
    /// caller passes Swift's 300 s timeout — [`OAUTH_CALLBACK_TIMEOUT_SECS`]),
    /// validate state (CSRF protection), exchange the code for tokens,
    /// and return the new access token (re-read from the store, like
    /// Swift's post-flow check).
    pub async fn complete_authorization(
        &self,
        pending: McpPendingAuthorization,
        timeout_secs: f64,
    ) -> Result<Option<String>, McpOAuthError> {
        let McpPendingAuthorization {
            config,
            state,
            pkce,
            redirect_uri,
            key,
            callback,
            ..
        } = pending;

        let callback = callback.wait_for_callback(timeout_secs).await?;

        // Validate state (CSRF protection).
        if callback.state != state {
            return Err(McpOAuthError::TokenExchangeFailed(format!(
                "State mismatch — possible CSRF attack. Expected {}…, got {}…",
                state.chars().take(8).collect::<String>(),
                callback.state.chars().take(8).collect::<String>(),
            )));
        }

        // Exchange the code for tokens. Must use the *same* redirect_uri
        // that was sent on the authorize request (OAuth 2.0 exact match).
        self.exchange_code(&callback.code, &pkce, &config, &key, &redirect_uri)
            .await?;

        // Read the token the flow just wrote.
        if let Some(cred) = self.token_store.load(&key) {
            if !cred.is_expired() {
                return Ok(Some(cred.access_token));
            }
        }
        Ok(None)
    }

    /// Build a closure returning a valid access token for this server,
    /// refreshing if necessary — the hook the HTTP/SSE clients call on
    /// each request (Swift `tokenProvider`). Non-interactive: if no token
    /// exists it returns `None`, so the request goes out without a token
    /// and the server 401s (fail-closed non-interactive mode).
    pub fn token_provider(
        self: &Arc<Self>,
        server_name: &str,
        server_url: &str,
        config: McpOAuthConfig,
    ) -> McpOAuthTokenProvider {
        let coordinator = Arc::clone(self);
        let server_name = server_name.to_string();
        let server_url = server_url.to_string();
        Arc::new(move || {
            let coordinator = Arc::clone(&coordinator);
            let server_name = server_name.clone();
            let server_url = server_url.clone();
            let config = config.clone();
            Box::pin(async move {
                // Non-interactive — swallow errors and return None so the
                // HTTP request goes out without a token (server will 401).
                coordinator
                    .ensure_authenticated(&server_name, &server_url, &config, false)
                    .await
                    .ok()
                    .flatten()
            })
        })
    }

    /// Build the 401 hook the HTTP/SSE clients call once before their
    /// single retry: invalidate the access token so the next provider
    /// call runs a refresh (Swift's pool wires
    /// `MCPOAuthCoordinator.shared.invalidateAccessToken` here).
    pub fn on_unauthorized(
        self: &Arc<Self>,
        server_name: &str,
        server_url: &str,
    ) -> McpOAuthOnUnauthorized {
        let coordinator = Arc::clone(self);
        let server_name = server_name.to_string();
        let server_url = server_url.to_string();
        Arc::new(move || {
            let coordinator = Arc::clone(&coordinator);
            let server_name = server_name.clone();
            let server_url = server_url.clone();
            Box::pin(async move {
                coordinator.invalidate_access_token(&server_name, &server_url);
            })
        })
    }

    /// The token store (for diagnostics + tests; Swift exposes
    /// `tokenStore`).
    pub fn token_store(&self) -> &McpTokenStore {
        &self.token_store
    }

    // ── token exchange (Swift `exchangeCode`) ──

    /// The `application/x-www-form-urlencoded` parameters for the token
    /// exchange. Exposed for tests so `redirect_uri` can be asserted to
    /// match the loopback callback (never a hard-coded port).
    pub fn token_exchange_parameters(
        code: &str,
        client_id: &str,
        redirect_uri: &str,
        code_verifier: &str,
        client_secret: Option<&str>,
    ) -> Vec<(String, String)> {
        let mut params = vec![
            ("grant_type".to_string(), "authorization_code".to_string()),
            ("code".to_string(), code.to_string()),
            ("client_id".to_string(), client_id.to_string()),
            // Must equal the authorize-time redirect_uri exactly.
            ("redirect_uri".to_string(), redirect_uri.to_string()),
            ("code_verifier".to_string(), code_verifier.to_string()),
        ];
        if let Some(secret) = client_secret {
            params.push(("client_secret".to_string(), secret.to_string()));
        }
        params
    }

    /// Exchange an authorization code for access + refresh tokens and
    /// persist them (Swift `exchangeCode`). Errors map to
    /// [`McpOAuthError::TokenExchangeFailed`] with Swift's messages.
    async fn exchange_code(
        &self,
        code: &str,
        pkce: &McpPkcePair,
        config: &McpOAuthConfig,
        key: &str,
        redirect_uri: &str,
    ) -> Result<(), McpOAuthError> {
        let url = reqwest::Url::parse(&config.token_url).map_err(|_| {
            McpOAuthError::TokenExchangeFailed(format!("Invalid token URL: {}", config.token_url))
        })?;

        let params = Self::token_exchange_parameters(
            code,
            &config.client_id,
            redirect_uri,
            &pkce.verifier,
            config.client_secret.as_deref(),
        );
        let json = self
            .post_form(&url, &params)
            .await
            .map_err(McpOAuthError::TokenExchangeFailed)?;

        let access_token = json
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                McpOAuthError::TokenExchangeFailed("Token response missing access_token".into())
            })?;

        let refresh_token = json.get("refresh_token").and_then(Value::as_str);
        let expires_in = json.get("expires_in").and_then(Value::as_f64);
        let scopes: Vec<String> = match json.get("scope").and_then(Value::as_str) {
            Some(scope) => scope.split(' ').filter(|s| !s.is_empty()).map(str::to_string).collect(),
            None => config.scopes.clone(),
        };
        let expires_at = expires_in.map(|expires_in| now_secs() + expires_in);

        let cred = McpOAuthCredential {
            client_id: config.client_id.clone(),
            access_token: access_token.to_string(),
            refresh_token: refresh_token.map(str::to_string),
            scopes,
            expires_at,
            received_at: now_secs(),
        };
        // Swift logs-and-continues when the token cannot be persisted;
        // the in-memory exchange result still flows back to the caller.
        let _ = self.token_store.save(key, &cred);
        Ok(())
    }

    // ── refresh (Swift `tryRefresh`) ──

    /// Try to refresh an expired token. Returns the new access token on
    /// success, `None` on failure (the caller falls through to the
    /// interactive path). Per RFC 6749 §6, a response that omits a new
    /// refresh token preserves the old one.
    async fn try_refresh(
        &self,
        key: &str,
        cred: &McpOAuthCredential,
        config: &McpOAuthConfig,
    ) -> Option<String> {
        let refresh_token = cred.refresh_token.as_deref()?;
        let url = reqwest::Url::parse(&config.token_url).ok()?;

        let mut params = vec![
            ("grant_type".to_string(), "refresh_token".to_string()),
            ("refresh_token".to_string(), refresh_token.to_string()),
            ("client_id".to_string(), config.client_id.clone()),
        ];
        if let Some(secret) = config.client_secret.clone() {
            params.push(("client_secret".to_string(), secret));
        }

        let json = self.post_form(&url, &params).await.ok()?;
        let new_access = json.get("access_token").and_then(Value::as_str)?;

        // RFC 6749 §6: if the response omits a new refresh token,
        // preserve the old one.
        let new_refresh = json
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or(refresh_token);
        let expires_at = json
            .get("expires_in")
            .and_then(Value::as_f64)
            .map(|expires_in| now_secs() + expires_in);

        let refreshed = McpOAuthCredential {
            client_id: cred.client_id.clone(),
            access_token: new_access.to_string(),
            refresh_token: Some(new_refresh.to_string()),
            scopes: cred.scopes.clone(),
            expires_at,
            received_at: now_secs(),
        };
        let _ = self.token_store.save(key, &refreshed);
        Some(new_access.to_string())
    }

    // ── helpers ──

    /// POST an `application/x-www-form-urlencoded` body to a token
    /// endpoint and return the parsed JSON object. Non-2xx answers carry
    /// Swift's "Token endpoint returned {status}: {body}" message;
    /// transport failures fold into the same error type (Swift lets the
    /// URLSession error propagate, but the coordinator's error surface is
    /// `MCPOAuthError`).
    async fn post_form(
        &self,
        url: &reqwest::Url,
        params: &[(String, String)],
    ) -> Result<Map<String, Value>, String> {
        let body = encode_form_params(params);
        let response = self
            .http
            .post(url.clone())
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|error| format!("Token endpoint request failed: {error}"))?;
        let status = response.status().as_u16();
        let data = response
            .bytes()
            .await
            .map_err(|error| format!("Token endpoint response failed: {error}"))?;
        if !(200..=299).contains(&status) {
            let snippet = String::from_utf8(data.to_vec())
                .map(|text| text.chars().take(200).collect())
                .unwrap_or_else(|_| "<binary>".to_string());
            return Err(format!("Token endpoint returned {status}: {snippet}"));
        }
        // Swift: `JSONSerialization … as? [String: Any]` — only a JSON
        // *object* counts; arrays, strings, etc. are "not valid JSON".
        serde_json::from_slice(&data)
            .map_err(|_| "Token response is not valid JSON".to_string())
    }

    fn flight_for(&self, server_name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.in_flight.lock().expect("mcp oauth in-flight lock");
        Arc::clone(map.entry(server_name.to_string()).or_default())
    }
}

/// Build the authorize URL (Swift `runInteractiveFlow`'s URLComponents
/// block): `response_type=code`, `client_id`, `redirect_uri`, `state`,
/// `code_challenge`, `code_challenge_method=S256`, plus `scope` when the
/// config has scopes. An unparseable authorization URL fails with
/// Swift's "Invalid authorization URL" message.
fn build_authorize_url(
    config: &McpOAuthConfig,
    redirect_uri: &str,
    state: &str,
    pkce: &McpPkcePair,
) -> Result<String, McpOAuthError> {
    let mut url = reqwest::Url::parse(&config.authorization_url).map_err(|_| {
        McpOAuthError::TokenExchangeFailed(format!(
            "Invalid authorization URL: {}",
            config.authorization_url
        ))
    })?;
    let mut query = String::new();
    let push = |query: &mut String, key: &str, value: &str| {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(key);
        query.push('=');
        query.push_str(&percent_encode_component(value));
    };
    push(&mut query, "response_type", "code");
    push(&mut query, "client_id", &config.client_id);
    push(&mut query, "redirect_uri", redirect_uri);
    push(&mut query, "state", state);
    push(&mut query, "code_challenge", &pkce.challenge);
    push(&mut query, "code_challenge_method", McpPkcePair::METHOD);
    if !config.scopes.is_empty() {
        push(&mut query, "scope", &config.scopes.join(" "));
    }
    // Setting the query replaces any existing one — the same as Swift's
    // `components?.queryItems = queryItems`.
    url.set_query(Some(&query));
    Ok(url.to_string())
}

/// Percent-encode a URL component keeping only RFC 3988 unreserved
/// characters (`A-Za-z0-9-._~`). Swift builds both query values and form
/// bodies through `URLComponents`, whose query-allowed set is wider; this
/// encoding is strictly more conservative and decodes identically on
/// every spec-compliant server.
fn percent_encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char)
            }            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// URL-encode form parameters for a POST body
/// (Swift `encodeFormParams`: `k=v` pairs joined with `&`).
pub fn encode_form_params(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                percent_encode_component(key),
                percent_encode_component(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

// ───────────────────────────── session holder ─────────────────────────────

/// Holds the live [`McpPool`] so consecutive turns reuse stdio/HTTP/SSE
/// clients instead of re-spawning processes and re-running `tools/list`
/// on every send (Swift `MCPSessionHolder`).
///
/// Keyed by a stable, order-insensitive fingerprint of the resolved
/// enabled server configs — including auth material, so header / env /
/// OAuth edits invalidate the pool. Swift keeps one process-global
/// holder; the harness owns one per `HarnessSession` (sessions own
/// separate store dirs, so a global holder could share a pool wired to
/// another session's token store — see the module docs).
pub struct McpSessionHolder {
    coordinator: Option<Arc<McpOAuthCoordinator>>,
    state: tokio::sync::Mutex<HolderState>,
}

#[derive(Default)]
struct HolderState {
    pool: Option<Arc<McpPool>>,
    fingerprint: String,
    last_schemas: Vec<ToolSchema>,
}

impl McpSessionHolder {
    pub fn new(coordinator: Option<Arc<McpOAuthCoordinator>>) -> Self {
        Self {
            coordinator,
            state: tokio::sync::Mutex::new(HolderState::default()),
        }
    }

    /// Fingerprint for resolved server configs (Swift `fingerprint(of:)`):
    /// order-insensitive, and includes auth material so header / env /
    /// OAuth edits invalidate the pool. Per-server string layout and the
    /// `h:`/`e:`/`o:`/`b:` markers are Swift's, byte-for-byte.
    pub fn fingerprint(servers: &[McpServerConfig]) -> String {
        let mut per_server: Vec<String> = servers
            .iter()
            .map(|server| {
                let command = server.command.as_deref().unwrap_or("");
                let url = server.url.as_deref().unwrap_or("");
                let args = server.args.as_deref().unwrap_or(&[]).join(" ");
                let headers = stable_headers(server.headers.as_ref());
                let env = stable_env(server.env.as_deref());
                let oauth = oauth_fingerprint(server.oauth.as_ref());
                let bearer = server.bearer_token_env_var.as_deref().unwrap_or("");
                format!(
                    "{name}|{transport}|{command}|{url}|{args}|{enabled}|h:{headers}|e:{env}|o:{oauth}|b:{bearer}",
                    name = server.id,
                    transport = transport_wire(server.transport),
                    enabled = server.enabled,
                )
            })
            .collect();
        per_server.sort();
        per_server.join("\n")
    }

    /// Borrow (or create) a connected pool for these servers
    /// (Swift `acquire`). Returns `(pool, schemas)` — the pool is already
    /// connected when `Some`, and schemas are the last-discovered set for
    /// a fingerprint-matched reuse.
    ///
    /// W9: this no-cua convenience arms a `cua_driver` gate with the
    /// Swift's missing-env default (default-allow, no rules, audit off) —
    /// production callers must use [`acquire_with_cua`] so the gate is
    /// policy-carrying and audited. Kept for pool-shape tests only.
    pub async fn acquire(
        &self,
        servers: Vec<McpServerConfig>,
    ) -> (Option<Arc<McpPool>>, Vec<ToolSchema>) {
        self.acquire_with_cua(servers, None).await
    }

    /// [`McpSessionHolder::acquire`], carrying the per-app computer-use
    /// policy for the `cua_driver` server. The policy is part of the pool
    /// fingerprint, so a `computerUse` settings change invalidates the
    /// cached pool — the in-process stand-in for the Swift's
    /// `VIBECODE2_CUA_POLICY` env var riding on the proxy-wrapped server
    /// config (an env change rebuilt the config and forced a reconnect).
    pub async fn acquire_with_cua(
        &self,
        servers: Vec<McpServerConfig>,
        cua: Option<crate::cua::CuaPolicyConfig>,
    ) -> (Option<Arc<McpPool>>, Vec<ToolSchema>) {
        let enabled: Vec<McpServerConfig> = servers
            .into_iter()
            .filter(|server| server.enabled)
            .collect();
        let mut state = self.state.lock().await;
        if enabled.is_empty() {
            release_state(&mut state);
            return (None, Vec::new());
        }
        let fingerprint = format!(
            "{}\n{}",
            Self::fingerprint(&enabled),
            cua_fingerprint(cua.as_ref())
        );
        if state.fingerprint == fingerprint && state.pool.is_some() {
            return (state.pool.clone(), state.last_schemas.clone());
        }
        release_state(&mut state);
        let pool = Arc::new(McpPool::connect_with_cua(enabled, self.coordinator.clone(), cua).await);
        let schemas = pool.tools();
        state.pool = Some(Arc::clone(&pool));
        state.fingerprint = fingerprint;
        state.last_schemas = schemas.clone();
        (Some(pool), schemas)
    }

    /// Disconnect and clear the cached pool (Swift `release` — app quit /
    /// settings change; the engine calls it from session close).
    pub async fn release(&self) {
        let mut state = self.state.lock().await;
        release_state(&mut state);
    }

    /// Force reconnect on next acquire (Swift `invalidate`).
    pub async fn invalidate(&self) {
        self.release().await;
    }
}

/// Swift disconnects the pool's clients explicitly (`disconnectAll`);
/// here the taken `Arc`'s teardown happens via `Drop` — the stdio
/// children are killed by `kill_on_drop` and the HTTP/SSE connections
/// close with their clients, which is exactly what `McpPool::disconnect`
/// does internally. If a turn still holds a clone, it keeps the pool
/// alive until that turn ends (a deliberate `Arc` refinement of the
/// Swift actor's forceful teardown).
fn release_state(state: &mut HolderState) {
    let _ = state.pool.take();
    state.fingerprint.clear();
    state.last_schemas.clear();
}

/// Swift interpolates `MCPServerTransport.rawValue`; the Rust protocol
/// wire names differ for the streamable transport (`http`, not
/// `streamableHttp`) — internal-only discriminator, see module docs.
fn transport_wire(transport: vibe_protocol::MCPServerTransport) -> &'static str {
    match transport {
        vibe_protocol::MCPServerTransport::Stdio => "stdio",
        vibe_protocol::MCPServerTransport::Http => "http",
        vibe_protocol::MCPServerTransport::Sse => "sse",
    }
}

/// The cua segment of the pool fingerprint: the desk's policy (sorted-key
/// JSON, like the Swift's `encodeComputerUsePolicy` env value) plus the
/// audit path, so either change forces a reconnect. `cua:none` is the
/// no-policy pool (the Swift's server without the policy env).
fn cua_fingerprint(cua: Option<&crate::cua::CuaPolicyConfig>) -> String {
    match cua {
        None => "cua:none".to_string(),
        Some(config) => format!(
            "cua:{}|{}",
            serde_json::to_string(&config.policy).unwrap_or_default(),
            config.audit_path.display()
        ),
    }
}

/// Swift `stableMap`: sorted `k=v` pairs joined with `,`. The Rust
/// headers field is a `BTreeMap`, already key-sorted.
fn stable_headers(headers: Option<&std::collections::BTreeMap<String, String>>) -> String {
    headers
        .map(|map| {
            map.iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default()
}

/// Swift env is a `[String: String]` dict stabilized by key; the Rust
/// config models env as a `NameValue` list, so sort it by name to get
/// the same order-insensitivity.
fn stable_env(env: Option<&[vibe_protocol::NameValue]>) -> String {
    env.map(|entries| {
        let mut pairs: Vec<(String, String)> = entries
            .iter()
            .map(|entry| (entry.name.clone(), entry.value.clone()))
            .collect();
        pairs.sort();
        pairs
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join(",")
    })
    .unwrap_or_default()
}

/// Swift's OAuth fingerprint segment:
/// `clientID|authorizationURL|tokenURL|scopes|clientSecret|callbackPort`.
fn oauth_fingerprint(config: Option<&McpOAuthConfig>) -> String {
    config
        .map(|config| {
            format!(
                "{client_id}|{authorization_url}|{token_url}|{scopes}|{client_secret}|{callback_port}",
                client_id = config.client_id,
                authorization_url = config.authorization_url,
                token_url = config.token_url,
                scopes = config.scopes.join(" "),
                client_secret = config.client_secret.as_deref().unwrap_or(""),
                callback_port = config
                    .callback_port
                    .map(|port| port.to_string())
                    .unwrap_or_default(),
            )
        })
        .unwrap_or_default()
}

// ───────────────────────────── test support ─────────────────────────────

/// Shared helpers for this module's tests and the MCP transport tests in
/// `mcp.rs` (the 401-retry flows need the same token-endpoint mock).
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// A minimal mock OAuth token endpoint: captures every POST's
    /// headers + body, answering each with the (status, body) the
    /// responder closure builds for that request (so tests can branch on
    /// grant_type or produce failures).
    pub(crate) async fn spawn_token_mock(
        respond: impl Fn(&str, &HashMap<String, String>) -> (u16, String) + Send + 'static,
    ) -> (
        std::net::SocketAddr,
        Arc<Mutex<Vec<(HashMap<String, String>, String)>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<(HashMap<String, String>, String)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let seen_writer = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let (headers, body, _method, _path) = read_http(&mut socket).await;
                let Some((headers, body)) = headers.zip(body) else {
                    continue;
                };
                let parsed = parse_form_body(&body);
                let (status, response) = respond(&body, &parsed);
                let reason = if (200..=299).contains(&status) { "OK" } else { "Error" };
                let reply = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
                seen_writer.lock().unwrap().push((headers, body));
            }
        });
        (addr, seen)
    }

    /// A token mock answering refresh grants with
    /// `{"access_token":"refreshed-access","expires_in":3600}` and
    /// authorization_code grants with a full token set.
    pub(crate) async fn spawn_standard_token_mock(
    ) -> (
        std::net::SocketAddr,
        Arc<Mutex<Vec<(HashMap<String, String>, String)>>>,
    ) {
        spawn_token_mock(|_body, params| {
            if params.get("grant_type").map(String::as_str) == Some("refresh_token") {
                (
                    200,
                    json!({"access_token": "refreshed-access", "expires_in": 3600}).to_string(),
                )
            } else {
                (
                    200,
                    json!({
                        "access_token": "exchanged-access",
                        "refresh_token": "rt-1",
                        "expires_in": 3600,
                        "scope": "repo issues",
                    })
                    .to_string(),
                )
            }
        })
        .await
    }

    /// Read one HTTP request off the socket: returns
    /// `(headers, body, method, path)`; borrows so the caller keeps the
    /// socket for writing the response.
    pub(crate) async fn read_http(
        socket: &mut TcpStream,
    ) -> (
        Option<HashMap<String, String>>,
        Option<String>,
        String,
        String,
    ) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buffer[..position]).to_string();
                let mut lines = head.split("\r\n");
                let request_line = lines.next().unwrap_or_default();
                let mut parts = request_line.split(' ');
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let mut headers = HashMap::new();
                for line in lines {
                    if let Some((key, value)) = line.split_once(':') {
                        headers.insert(key.trim().to_lowercase(), value.trim().to_string());
                    }
                }
                let content_length: usize = headers
                    .get("content-length")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
                let mut body_bytes = buffer[position + 4..].to_vec();
                while body_bytes.len() < content_length {
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => body_bytes.extend_from_slice(&chunk[..read]),
                    }
                }
                body_bytes.truncate(content_length);
                let body = String::from_utf8(body_bytes).ok();
                return (Some(headers), body, method, path);
            }
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => {
                    return (None, None, String::new(), String::new());
                }
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            }
        }
    }

    /// Parse an `application/x-www-form-urlencoded` body into pairs,
    /// percent-decoding values (the harness encodes more conservatively
    /// than Swift's URLComponents — see `percent_encode_component` — so
    /// decoding here mirrors what any real server does).
    pub(crate) fn parse_form_body(body: &str) -> HashMap<String, String> {
        body.split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(key, value)| {
                let decoded = super::percent_decode(value).unwrap_or_else(|| value.to_string());
                (key.to_string(), decoded)
            })
            .collect()
    }

    /// Seed a credential directly in a store.
    pub(crate) fn seed_credential(
        store: &McpTokenStore,
        key: &str,
        access_token: &str,
        refresh_token: Option<&str>,
        expires_at: Option<f64>,
    ) {
        store
            .save(
                key,
                &McpOAuthCredential::new(
                    "cid",
                    access_token,
                    refresh_token.map(str::to_string),
                    vec!["repo".into()],
                    expires_at,
                ),
            )
            .unwrap();
    }

    pub(crate) fn test_oauth_config(
        authorization_url: String,
        token_url: String,
    ) -> McpOAuthConfig {
        McpOAuthConfig {
            client_id: "cid".into(),
            authorization_url,
            token_url,
            scopes: vec!["repo".into(), "issues".into()],
            client_secret: None,
            callback_port: None,
        }
    }
}

// ───────────────────────────── tests ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::test_support::{parse_form_body, seed_credential, spawn_standard_token_mock, test_oauth_config};
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    // ── PKCE (MCPPKCE.swift) ──

    #[test]
    fn pkce_pair_shape_matches_swift_semantics() {
        let pair = McpPkcePair::generate();
        // 32 bytes → 43 unpadded base64url chars (RFC 7636 §4.1 minimum).
        assert_eq!(pair.verifier.len(), 43);
        assert_eq!(pair.challenge.len(), 43);
        for value in [&pair.verifier, &pair.challenge] {
            assert!(
                value.bytes().all(|byte| byte.is_ascii_alphanumeric()
                    || byte == b'-' || byte == b'_'),
                "base64url alphabet only, no padding: {value}"
            );
        }
        // Fresh randomness each generation.
        let other = McpPkcePair::generate();
        assert_ne!(pair.verifier, other.verifier);
        // State token: same shape, independent of PKCE.
        let state = generate_state_token();
        assert_eq!(state.len(), 43);
        assert_ne!(state, generate_state_token());
        assert_ne!(state, pair.verifier);
    }

    #[test]
    fn pkce_challenge_is_s256_of_verifier() {
        let pair = McpPkcePair::generate();
        // Assert against the ALGORITHM (RFC 7636 §4.2), not a fixture:
        // challenge == BASE64URL(SHA256(verifier)), recomputed here
        // independently of the generation path.
        let digest = Sha256::digest(pair.verifier.as_bytes());
        assert_eq!(pair.challenge, URL_SAFE_NO_PAD.encode(digest));
        assert!(pair.is_valid());
        assert_eq!(McpPkcePair::METHOD, "S256");
        // A doctored verifier no longer matches its challenge.
        let tampered = McpPkcePair {
            verifier: "x".repeat(43),
            challenge: pair.challenge.clone(),
        };
        assert!(!tampered.is_valid());
    }

    // ── token store (MCPTokenStore.swift) ──

    #[test]
    fn token_store_roundtrip_location_and_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = McpTokenStore::default_path(dir.path());
        // Deviation from Swift's ~/.vibecoder path, noted in the docs:
        // anchored under the engine store dir like hooks.json.
        assert_eq!(
            path,
            dir.path().join("engine").join("mcp_credentials.json")
        );
        let store = McpTokenStore::new(&path);
        assert!(!store.has_credential("github:https://mcp.github.com/sse"));

        let key = "github:https://mcp.github.com/sse";
        let cred = McpOAuthCredential::new(
            "cid",
            "at-1",
            Some("rt-1".into()),
            vec!["repo".into()],
            Some(now_secs() + 3600.0),
        );
        store.save(key, &cred).unwrap();
        store
            .save("slack:https://slack.mcp/x", &cred)
            .unwrap();

        assert_eq!(store.load(key), Some(cred.clone()));
        assert!(store.has_credential("slack:https://slack.mcp/x"));

        // File exists at the exact location, in Swift's format: a JSON
        // map keyed "serverName:serverURL" with camelCase credential
        // fields (Swift's synthesized Codable keys).
        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: Map<String, Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.len(), 2);
        let entry = &parsed[key];
        assert_eq!(entry["clientID"], "cid");
        assert_eq!(entry["accessToken"], "at-1");
        assert_eq!(entry["refreshToken"], "rt-1");
        assert_eq!(entry["scopes"], json!(["repo"]));
        assert!(entry["expiresAt"].as_f64().is_some());
        assert!(entry["receivedAt"].as_f64().is_some());

        // clear() removes exactly one server's entry (sign-out).
        store.clear("slack:https://slack.mcp/x").unwrap();
        assert!(store.load(key).is_some());
        assert_eq!(store.load("slack:https://slack.mcp/x"), None);

        // Missing key → None.
        assert_eq!(store.load("nobody:https://x"), None);
    }

    #[test]
    fn token_store_file_permissions_are_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = McpTokenStore::new(McpTokenStore::default_path(dir.path()));
        store
            .save("k", &McpOAuthCredential::new("cid", "at", None, vec![], None))
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "tokens must never be world-readable");
        }
    }

    #[test]
    fn token_store_treats_missing_empty_and_corrupt_files_as_no_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("creds.json");
        let store = McpTokenStore::new(&path);

        // Missing file → no credentials, and save creates it.
        assert_eq!(store.load("k"), None);
        store
            .save("k", &McpOAuthCredential::new("cid", "at", None, vec![], None))
            .unwrap();
        assert!(store.load("k").is_some());

        // Corrupt and empty files decode as "no credentials" (Swift:
        // readAll returns nil → load nil, save replaces).
        std::fs::write(&path, "not json at all").unwrap();
        assert_eq!(store.load("k"), None);
        store
            .save("k", &McpOAuthCredential::new("cid", "at2", None, vec![], None))
            .unwrap();
        assert_eq!(
            store.load("k").map(|cred| cred.access_token),
            Some("at2".into())
        );

        std::fs::write(&path, "").unwrap();
        assert_eq!(store.load("k"), None);
    }

    #[test]
    fn credential_expiry_matches_swift_buffer_semantics() {
        // isExpired: now + 30s >= expiresAt (Swift's refresh buffer).
        let expiring_soon = McpOAuthCredential::new("cid", "at", None, vec![], Some(now_secs() + 10.0));
        assert!(expiring_soon.is_expired(), "10 s left is inside the 30 s buffer");
        let fresh = McpOAuthCredential::new("cid", "at", None, vec![], Some(now_secs() + 3600.0));
        assert!(!fresh.is_expired());
        // Zero buffer: only truly past-due tokens count (isAuthenticated).
        assert!(!expiring_soon.is_expired_with_buffer(0.0));
        let past_due = McpOAuthCredential::new("cid", "at", None, vec![], Some(now_secs() - 1.0));
        assert!(past_due.is_expired_with_buffer(0.0));
        // No expiry → never expired (Swift: nil expiresAt).
        let no_expiry = McpOAuthCredential::new("cid", "at", None, vec![], None);
        assert!(!no_expiry.is_expired());
        assert_eq!(no_expiry.time_until_expiry(), None);
        assert!(fresh.time_until_expiry().unwrap() > 3000.0);
    }

    // ── callback server (MCPCallbackServer.swift) ──

    /// GET a loopback URL and read the response to EOF (the callback
    /// server closes the connection after answering).
    async fn http_get(url: &str) -> (u16, String) {
        let (host, target) = url
            .strip_prefix("http://")
            .unwrap_or(url)
            .split_once('/')
            .map(|(host, rest)| (host.to_string(), format!("/{rest}")))
            .unwrap_or_else(|| (url.to_string(), "/".to_string()));
        let mut stream = TcpStream::connect(&host).await.unwrap();
        let request = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => response.extend_from_slice(&chunk[..read]),
            }
        }
        let text = String::from_utf8_lossy(&response).to_string();
        let status: u16 = text
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        (status, text)
    }

    #[tokio::test]
    async fn callback_server_loopback_roundtrip() {
        let body = async {
            let server = McpCallbackServer::start(0).await.unwrap();
            assert_eq!(server.port() > 0, true);
            assert_eq!(
                server.redirect_uri(),
                format!("http://127.0.0.1:{}{}", server.port(), McpCallbackServer::PATH)
            );

            // Simulate the provider's redirect: GET the redirect URI with
            // code + state.
            let url = format!("{}?code=AUTHCODE&state=st-123", server.redirect_uri());
            let (status, response) = http_get(&url).await;
            assert_eq!(status, 200);
            assert!(response.contains("✅ Authorized"), "{response}");
            assert!(response.contains("close this tab"));

            let callback = server.wait_for_callback(5.0).await.unwrap();
            assert_eq!(callback.code, "AUTHCODE");
            assert_eq!(callback.state, "st-123");
        };
        tokio::time::timeout(Duration::from_secs(15), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn callback_server_honors_preferred_port_and_rejects_bad_requests() {
        let body = async {
            let probe = McpCallbackServer::start(0).await.unwrap();
            let port = probe.port();
            drop(probe); // frees the port asynchronously with the accept task

            // Fixed port strategy (config.callback_port). The probe's
            // accept task drops its listener asynchronously, so retry
            // the bind briefly until the port is free again.
            let server = loop {
                match McpCallbackServer::start(port).await {
                    Ok(server) => break server,
                    Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                }
            };
            assert_eq!(server.port(), port);

            // Wrong method → 405 (Swift: "Method not allowed").
            let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await.unwrap();
            stream
                .write_all(b"POST /callback HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            let mut response = Vec::new();
            let mut chunk = [0u8; 512];
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => response.extend_from_slice(&chunk[..read]),
                }
            }
            assert!(response.starts_with(b"HTTP/1.1 405"), "{}", String::from_utf8_lossy(&response));

            // Wrong path → 404.
            let (status, _) = http_get(&format!("http://127.0.0.1:{port}/elsewhere?code=c")).await;
            assert_eq!(status, 404);

            // Missing code/state → 400, and nothing is delivered.
            let (status, response) =
                http_get(&format!("http://127.0.0.1:{port}/callback?code=only")).await;
            assert_eq!(status, 400);
            assert!(response.contains("Missing code or state"));

            // A correct redirect still works afterwards.
            let (status, _) = http_get(&format!(
                "http://127.0.0.1:{port}/callback?code=c2&state=s2"
            ))
            .await;
            assert_eq!(status, 200);
            let callback = server.wait_for_callback(5.0).await.unwrap();
            assert_eq!((callback.code.as_str(), callback.state.as_str()), ("c2", "s2"));
        };
        tokio::time::timeout(Duration::from_secs(15), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn callback_server_timeout_message_matches_swift() {
        let server = McpCallbackServer::start(0).await.unwrap();
        let error = server.wait_for_callback(0.2).await.unwrap_err();
        assert_eq!(
            error,
            McpOAuthError::TokenExchangeFailed("OAuth callback timed out after 0s".into())
        );
    }

    // ── coordinator (MCPOAuthCoordinator.swift) ──

    fn coordinator(dir: &tempfile::TempDir) -> Arc<McpOAuthCoordinator> {
        Arc::new(McpOAuthCoordinator::new(McpTokenStore::default_path(
            dir.path(),
        )))
    }

    #[tokio::test]
    async fn authorize_url_carries_swift_query_shape() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = coordinator(&dir);
            let config = test_oauth_config(
                "https://auth.example.com/authorize".into(),
                "https://auth.example.com/token".into(),
            );

            let start = coordinator
                .begin_authorization("github", "https://mcp.example.com/sse", &config)
                .await
                .unwrap();
            let McpAuthorizationStart::Pending(pending) = start else {
                panic!("no credentials existed, the flow must start");
            };

            // Query params in Swift's order and shape.
            let query = pending.authorize_url.split_once('?').unwrap().1;
            let pairs: Vec<(&str, &str)> = query
                .split('&')
                .map(|pair| pair.split_once('=').unwrap())
                .collect();
            assert_eq!(pairs[0], ("response_type", "code"));
            assert_eq!(pairs[1], ("client_id", "cid"));
            assert_eq!(pairs[2].0, "redirect_uri");
            assert_eq!(percent_decode(pairs[2].1).unwrap(), pending.redirect_uri);
            assert_eq!(pairs[3], ("state", pending.state.as_str()));
            assert_eq!(pairs[4], ("code_challenge", pending.pkce.challenge.as_str()));
            assert_eq!(pairs[5], ("code_challenge_method", "S256"));
            // scopes joined with a space (percent-encoded as %20).
            assert_eq!(pairs[6], ("scope", "repo%20issues"));
            assert!(pending.authorize_url.starts_with("https://auth.example.com/authorize?"));
            // PKCE pair backing the challenge.
            assert!(pending.pkce.is_valid());
        };
        tokio::time::timeout(Duration::from_secs(15), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn authorize_url_omits_scope_when_config_has_none() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = coordinator(&dir);
            let config = test_oauth_config("https://auth.example.com/authorize".into(), "https://t/x".into());
            let bare = McpOAuthConfig { scopes: vec![], ..config };
            let start = coordinator
                .begin_authorization("github", "https://mcp/sse", &bare)
                .await
                .unwrap();
            let McpAuthorizationStart::Pending(pending) = start else {
                panic!("flow must start");
            };
            assert!(!pending.authorize_url.contains("scope="));
        };
        tokio::time::timeout(Duration::from_secs(15), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn complete_flow_validates_state_exchanges_code_and_stores_tokens() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = coordinator(&dir);
            let (token_addr, seen) = spawn_standard_token_mock().await;
            let config = test_oauth_config(
                format!("http://{token_addr}/authorize"),
                format!("http://{token_addr}/token"),
            );
            let server_url = "https://mcp.example.com/sse";
            let key = McpOAuthCoordinator::token_key("github", server_url);

            // ── wrong state is rejected (CSRF protection) ──
            let start = coordinator
                .begin_authorization("github", server_url, &config)
                .await
                .unwrap();
            let McpAuthorizationStart::Pending(pending) = start else {
                panic!("flow must start");
            };
            let csrf_url = format!(
                "{}?code=EVIL&state=attacker-state",
                pending.redirect_uri
            );
            let (status, _) = http_get(&csrf_url).await;
            assert_eq!(status, 200); // the server accepts the redirect…
            let error = coordinator
                .complete_authorization(pending, 5.0)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("State mismatch"),
                "unexpected: {error}"
            );
            assert_eq!(coordinator.token_store().load(&key), None);
            assert!(
                seen.lock().unwrap().is_empty(),
                "no token exchange may happen on a state mismatch"
            );

            // ── the real flow: redirect → exchange → store ──
            let start = coordinator
                .begin_authorization("github", server_url, &config)
                .await
                .unwrap();
            let McpAuthorizationStart::Pending(pending) = start else {
                panic!("flow must start");
            };
            let challenge = pending.pkce.challenge.clone();
            let redirect = format!(
                "{}?code=AUTHCODE123&state={}",
                pending.redirect_uri,
                pending.state
            );
            let (status, _) = http_get(&redirect).await;
            assert_eq!(status, 200);

            let token = coordinator
                .complete_authorization(pending, 5.0)
                .await
                .unwrap();
            assert_eq!(token, Some("exchanged-access".into()));

            // The token endpoint saw the exact Swift exchange body:
            // grant_type / code / client_id / redirect_uri (the loopback
            // URI, never a hard-coded port) / code_verifier.
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let (headers, body) = &requests[0];
            assert_eq!(
                headers.get("content-type").map(String::as_str),
                Some("application/x-www-form-urlencoded")
            );
            let params = parse_form_body(body);
            assert_eq!(params.get("grant_type").unwrap(), "authorization_code");
            assert_eq!(params.get("code").unwrap(), "AUTHCODE123");
            assert_eq!(params.get("client_id").unwrap(), "cid");
            assert!(params.get("redirect_uri").unwrap().starts_with("http://127.0.0.1:"));
            assert!(params.get("redirect_uri").unwrap().ends_with("/callback"));
            // The verifier pairs with the challenge that traveled in the
            // authorize URL: S256(verifier) == challenge.
            let verifier = params.get("code_verifier").unwrap();
            let digest = Sha256::digest(verifier.as_bytes());
            assert_eq!(URL_SAFE_NO_PAD.encode(digest), challenge);

            // Stored credential carries the full token set.
            let cred = coordinator.token_store().load(&key).unwrap();
            assert_eq!(cred.access_token, "exchanged-access");
            assert_eq!(cred.refresh_token.as_deref(), Some("rt-1"));
            assert_eq!(cred.client_id, "cid");
            // scope string "repo issues" split on spaces.
            assert_eq!(cred.scopes, vec!["repo".to_string(), "issues".to_string()]);
            assert!(cred.expires_at.unwrap() > now_secs() + 3000.0);
            assert!(coordinator.is_authenticated("github", server_url));
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn token_endpoint_failures_surface_swift_messages() {
        async fn run_flow<F>(responder: F, expected: &str)
        where
            F: Fn(&str, &HashMap<String, String>) -> (u16, String) + Send + 'static,
        {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = coordinator(&dir);
            let (token_addr, _) =
                crate::mcp_oauth::test_support::spawn_token_mock(responder).await;
            let config = test_oauth_config(
                format!("http://{token_addr}/authorize"),
                format!("http://{token_addr}/token"),
            );
            let start = coordinator
                .begin_authorization("github", "https://mcp/sse", &config)
                .await
                .unwrap();
            let McpAuthorizationStart::Pending(pending) = start else {
                panic!("flow must start");
            };
            let redirect = format!(
                "{}?code=C&state={}",
                pending.redirect_uri,
                pending.state
            );
            let (status, _) = http_get(&redirect).await;
            assert_eq!(status, 200);
            let error = coordinator
                .complete_authorization(pending, 5.0)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "expected {expected:?} in: {error}"
            );
        }

        let body = async {
            // Non-2xx: Swift's "Token endpoint returned {status}: {body}".
            run_flow(
                |_body, _params| (400u16, "invalid_grant".to_string()),
                "Token endpoint returned 400: invalid_grant",
            )
            .await;

            // 200 but not a JSON object: "Token response is not valid JSON".
            run_flow(
                |_body, _params| (200u16, "text not json".to_string()),
                "Token response is not valid JSON",
            )
            .await;

            // JSON object without access_token: "Token response missing access_token".
            run_flow(
                |_body, _params| (200u16, json!({"refresh_token": "rt"}).to_string()),
                "Token response missing access_token",
            )
            .await;
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ensure_authenticated_refreshes_expired_token_and_preserves_refresh_token() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = coordinator(&dir);
            let (token_addr, seen) = spawn_standard_token_mock().await;
            let config = test_oauth_config(
                "https://auth.example.com/authorize".into(),
                format!("http://{token_addr}/token"),
            );
            let server = "https://mcp.example.com/sse";
            let key = McpOAuthCoordinator::token_key("github", server);

            // Expired credential with a refresh token.
            seed_credential(
                coordinator.token_store(),
                &key,
                "stale-access",
                Some("rt-1"),
                Some(now_secs() - 10.0),
            );

            // Non-interactive ensure → proactive refresh, no browser flow.
            let token = coordinator
                .ensure_authenticated("github", server, &config, false)
                .await
                .unwrap();
            assert_eq!(token, Some("refreshed-access".into()));

            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let params = parse_form_body(&requests[0].1);
            assert_eq!(params.get("grant_type").unwrap(), "refresh_token");
            assert_eq!(params.get("refresh_token").unwrap(), "rt-1");
            assert_eq!(params.get("client_id").unwrap(), "cid");
            assert!(!params.contains_key("redirect_uri"));

            // RFC 6749 §6: response omitted refresh_token → old one kept.
            let cred = coordinator.token_store().load(&key).unwrap();
            assert_eq!(cred.refresh_token.as_deref(), Some("rt-1"));
            assert_eq!(cred.access_token, "refreshed-access");
            assert_eq!(cred.scopes, vec!["repo".to_string()]);
            assert!(coordinator.is_authenticated("github", server));
        };
        tokio::time::timeout(Duration::from_secs(15), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ensure_authenticated_noninteractive_is_fail_closed() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = coordinator(&dir);
            let (token_addr, seen) = spawn_standard_token_mock().await;
            let config = test_oauth_config(
                "https://auth.example.com/authorize".into(),
                format!("http://{token_addr}/token"),
            );

            // No credentials → None; no token endpoint request happens.
            let token = coordinator
                .ensure_authenticated("github", "https://mcp/sse", &config, false)
                .await
                .unwrap();
            assert_eq!(token, None);
            assert!(seen.lock().unwrap().is_empty());

            // The token provider closure is the same non-interactive path.
            let provider = coordinator.token_provider("github", "https://mcp/sse", config);
            assert_eq!((provider)().await, None);
        };
        tokio::time::timeout(Duration::from_secs(15), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn invalidate_access_token_forces_refresh_on_next_provider_call() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = coordinator(&dir);
            let (token_addr, seen) = spawn_standard_token_mock().await;
            let config = test_oauth_config(
                "https://auth.example.com/authorize".into(),
                format!("http://{token_addr}/token"),
            );
            let server = "https://mcp.example.com/sse";
            let key = McpOAuthCoordinator::token_key("github", server);

            // A still-valid token: the provider returns it without any
            // network traffic.
            seed_credential(
                coordinator.token_store(),
                &key,
                "live-access",
                Some("rt-1"),
                Some(now_secs() + 3600.0),
            );
            let provider = coordinator.token_provider("github", server, config.clone());
            assert_eq!((provider)().await, Some("live-access".into()));
            assert!(seen.lock().unwrap().is_empty());

            // 401 arrives: invalidate → next provider call refreshes.
            let on_unauthorized = coordinator.on_unauthorized("github", server);
            (on_unauthorized)().await;
            assert_eq!(
                (provider)().await,
                Some("refreshed-access".into()),
                "invalidation must route through tryRefresh"
            );
            assert_eq!(seen.lock().unwrap().len(), 1);
        };
        tokio::time::timeout(Duration::from_secs(15), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sign_out_clears_and_status_reflects_missing_and_refreshable_states() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = coordinator(&dir);
        let server = "https://mcp.example.com/sse";
        assert!(!coordinator.is_authenticated("github", server));

        let key = McpOAuthCoordinator::token_key("github", server);
        // Dead credentials (expired access, no refresh) → not signed in.
        seed_credential(coordinator.token_store(), &key, "old", None, Some(now_secs() - 5.0));
        assert!(!coordinator.is_authenticated("github", server));

        // Expired access + refresh token → usable (can renew).
        seed_credential(
            coordinator.token_store(),
            &key,
            "old",
            Some("rt"),
            Some(now_secs() - 5.0),
        );
        assert!(coordinator.is_authenticated("github", server));

        coordinator.sign_out("github", server);
        assert!(!coordinator.is_authenticated("github", server));
        assert_eq!(coordinator.token_store().load(&key), None);
    }

    #[tokio::test]
    async fn in_flight_flow_dedups_and_second_begin_reuses_token() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let coordinator = coordinator(&dir);
            let (token_addr, _seen) = spawn_standard_token_mock().await;
            let config = test_oauth_config(
                format!("http://{token_addr}/authorize"),
                format!("http://{token_addr}/token"),
            );
            let server = "https://mcp.example.com/sse";

            // Start a flow and complete it.
            let start = coordinator
                .begin_authorization("github", server, &config)
                .await
                .unwrap();
            let McpAuthorizationStart::Pending(pending) = start else {
                panic!("flow must start");
            };
            let redirect = format!(
                "{}?code=CODE1&state={}",
                pending.redirect_uri,
                pending.state
            );
            let (status, _) = http_get(&redirect).await;
            assert_eq!(status, 200);
            let token = coordinator
                .complete_authorization(pending, 5.0)
                .await
                .unwrap();
            assert_eq!(token, Some("exchanged-access".into()));

            // The next begin sees the fresh token via the token-before
            // snapshot — no second flow, no second callback server.
            let start = coordinator
                .begin_authorization("github", server, &config)
                .await
                .unwrap();
            assert_eq!(
                matches!(start, McpAuthorizationStart::AlreadyAuthenticated(_)),
                true,
                "a fresh token must short-circuit the interactive flow"
            );

            // ensure(interactive=true) also finds the fresh token.
            let token = coordinator
                .ensure_authenticated("github", server, &config, true)
                .await
                .unwrap();
            assert_eq!(token, Some("exchanged-access".into()));
        };
        tokio::time::timeout(Duration::from_secs(30), body)
            .await
            .unwrap();
    }

    // ── session holder (MCPSessionHolder.swift) ──

    const HOLDER_MOCK_PY: &str = r#"
import json, sys
def send(obj):
    sys.stdout.write(json.dumps(obj))
    sys.stdout.write("\n")
    sys.stdout.flush()
for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    mid = msg["id"]
    if msg.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {}}})
    elif msg.get("method") == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "echo", "description": "Echo", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}
        ]}})
    elif msg.get("method") == "tools/call":
        text = msg.get("params", {}).get("arguments", {}).get("text", "")
        send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "echo: " + text}]}})
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "nope"}})
"#;

    fn holder_config(dir: &tempfile::TempDir, id: &str) -> McpServerConfig {
        let script = dir.path().join("holder_mock.py");
        if !script.exists() {
            std::fs::write(&script, HOLDER_MOCK_PY).unwrap();
        }
        McpServerConfig {
            id: id.into(),
            transport: vibe_protocol::MCPServerTransport::Stdio,
            command: Some("python3".into()),
            args: Some(vec![script.to_string_lossy().to_string()]),
            url: None,
            env: None,
            enabled: true,
            headers: None,
            bearer_token_env_var: None,
            startup_timeout: crate::mcp::DEFAULT_STARTUP_TIMEOUT_SECS,
            tool_timeout: crate::mcp::DEFAULT_TOOL_TIMEOUT_SECS,
            tool_timeouts: HashMap::new(),
            oauth: None,
        }
    }

    #[test]
    fn fingerprint_is_order_insensitive_and_config_sensitive() {
        let dir = tempfile::tempdir().unwrap();
        let a = holder_config(&dir, "alpha");
        let mut b = holder_config(&dir, "beta");
        b.url = Some("https://mcp.example.com/sse".into());

        let order_one = McpSessionHolder::fingerprint(&[a.clone(), b.clone()]);
        let order_two = McpSessionHolder::fingerprint(&[b.clone(), a.clone()]);
        assert_eq!(order_one, order_two, "order must not matter");

        // Content changes invalidate: url, enabled, oauth, bearer, header, env.
        let mut changed = b.clone();
        changed.url = Some("https://changed.example.com/sse".into());
        assert_ne!(order_one, McpSessionHolder::fingerprint(&[a.clone(), changed]));

        let mut flipped = b.clone();
        flipped.enabled = false;
        assert_ne!(order_one, McpSessionHolder::fingerprint(&[a.clone(), flipped]));

        let mut oauthed = b.clone();
        oauthed.oauth = Some(test_oauth_config(
            "https://auth/x".into(),
            "https://tok/x".into(),
        ));
        assert_ne!(order_one, McpSessionHolder::fingerprint(&[a.clone(), oauthed]));

        let mut bearer = b.clone();
        bearer.bearer_token_env_var = Some("TOKEN_ENV".into());
        assert_ne!(order_one, McpSessionHolder::fingerprint(&[a.clone(), bearer]));

        let mut env = b.clone();
        env.env = Some(vec![vibe_protocol::NameValue {
            name: "K".into(),
            value: "V".into(),
        }]);
        assert_ne!(order_one, McpSessionHolder::fingerprint(&[a.clone(), env]));
    }

    #[tokio::test]
    async fn holder_shares_pool_across_acquires_and_reconnects_on_change() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let holder = McpSessionHolder::new(None);
            let config = holder_config(&dir, "mock");

            // First acquire connects and discovers tools.
            let (pool, schemas) = holder.acquire(vec![config.clone()]).await;
            let pool = pool.expect("pool connects");
            assert!(pool.connection_errors().is_empty(), "{:?}", pool.connection_errors());
            assert_eq!(schemas.len(), 1);
            assert_eq!(schemas[0].name, "mock__echo");

            // Second acquire with the same config → the SAME pool, no
            // reconnect (cross-turn reuse).
            let (again, again_schemas) = holder.acquire(vec![config.clone()]).await;
            assert!(Arc::ptr_eq(&pool, again.as_ref().unwrap()), "same config must share the pool");
            assert_eq!(again_schemas.len(), 1);

            // A config change reconnects: different pool instance.
            let mut changed = config.clone();
            changed.url = Some("https://different.example.com/mcp".into());
            changed.transport = vibe_protocol::MCPServerTransport::Http;
            let (reconnected, _) = holder.acquire(vec![changed]).await;
            assert!(!Arc::ptr_eq(&pool, reconnected.as_ref().unwrap()), "config change must invalidate the pool");

            // Empty (or all-disabled) servers → (None, []) and release.
            let mut disabled = config.clone();
            disabled.enabled = false;
            let (empty, schemas) = holder.acquire(vec![disabled]).await;
            assert!(empty.is_none());
            assert!(schemas.is_empty());

            // After a release, the next acquire builds a fresh pool.
            holder.release().await;
            let (fresh, _) = holder.acquire(vec![config]).await;
            assert!(!Arc::ptr_eq(&pool, fresh.as_ref().unwrap()), "release must clear the cached pool");
        };
        tokio::time::timeout(Duration::from_secs(60), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn holder_pool_stays_usable_across_acquires() {
        let body = async {
            let dir = tempfile::tempdir().unwrap();
            let holder = McpSessionHolder::new(None);
            let config = holder_config(&dir, "mock");
            let (pool, _) = holder.acquire(vec![config.clone()]).await;
            let pool = pool.unwrap();
            let result = pool
                .invoke("mock__echo", json!({"text": "shared"}))
                .await
                .unwrap();
            assert_eq!(result.content, "echo: shared");

            // The shared pool remains callable on later acquires.
            let (same, _) = holder.acquire(vec![config]).await;
            let result = same
                .unwrap()
                .invoke("mock__echo", json!({"text": "again"}))
                .await
                .unwrap();
            assert_eq!(result.content, "echo: again");
            let _ = pool;
        };
        tokio::time::timeout(Duration::from_secs(60), body)
            .await
            .unwrap();
    }
}
