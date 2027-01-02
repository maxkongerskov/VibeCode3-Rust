//! Auto-update IPC over `tauri-plugin-updater`: the `check_for_updates` and
//! `install_update` Tauri commands plus honest, always-resolving status views.
//!
//! Production builds read the endpoint from `plugins > updater > endpoints`
//! in `tauri.conf.json`: GitHub Releases hosting (decision log §12 entry 18),
//! `releases/latest/download/latest-mac.json`, published atomically per
//! release by `scripts/publish-update.mjs --github-release`. The
//! `VIBECODE3_UPDATE_ENDPOINT` environment variable (one `latest-mac.json`
//! URL) overrides or supplies the endpoint at runtime so dev builds can
//! exercise the whole flow against a local manifest. The update package
//! itself is always minisign-verified against the
//! `plugins > updater > pubkey` pinned in the config — the endpoint only
//! decides where to look, never what is trusted.
//!
//! Flow: `check_for_updates` reports availability without touching anything;
//! `install_update` re-checks (the manifest may have moved on), then streams
//! the signed `.app.tar.gz`, verifies it, swaps the bundle and relaunches.
//! On success `install_update` never returns — the process restarts into
//! the new build.

use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tauri_plugin_updater::UpdaterExt;
use url::Url;

/// Environment variable that overrides the update endpoint at runtime.
pub const ENDPOINT_ENV: &str = "VIBECODE3_UPDATE_ENDPOINT";

/// Event emitted while an update downloads: `{ downloadedBytes, contentLength }`.
pub const PROGRESS_EVENT: &str = "updater:progress";

/// One `check_for_updates` result. The command always resolves — a missing
/// endpoint or a network failure is reported in the payload, never thrown.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    /// False when no endpoint is configured (config + env both empty).
    pub configured: bool,
    /// True when the manifest advertises a newer version than this build.
    pub available: bool,
    /// Version of the running build.
    pub current_version: String,
    /// Version the manifest announced.
    pub version: Option<String>,
    /// `pub_date` from the raw manifest, passed through verbatim.
    pub date: Option<String>,
    /// Release notes (`notes` field of the manifest, if any).
    pub notes: Option<String>,
    /// Human-readable failure reason when the check could not complete.
    pub error: Option<String>,
}

/// Parses one or more comma-separated manifest URLs from a raw string.
/// Empty input is `None`; every non-empty entry must be a valid URL.
pub fn parse_endpoint_urls(raw: &str) -> Result<Option<Vec<Url>>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut urls = Vec::new();
    for entry in trimmed.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let url = Url::parse(entry)
            .map_err(|error| format!("invalid update endpoint {entry:?}: {error}"))?;
        if url.scheme() != "https" && url.scheme() != "http" {
            return Err(format!("invalid update endpoint {entry:?}: scheme must be https"));
        }
        urls.push(url);
    }
    Ok((!urls.is_empty()).then_some(urls))
}

/// The endpoints to use: `VIBECODE3_UPDATE_ENDPOINT` wins over the config.
/// When the variable is unset, the plugin's own builder reads
/// `plugins > updater > endpoints` from the embedded tauri.conf.json.
fn resolve_endpoints() -> Result<Option<Vec<Url>>, String> {
    match std::env::var(ENDPOINT_ENV) {
        Ok(raw) => parse_endpoint_urls(&raw),
        Err(_) => Ok(None),
    }
}

/// True when the config carries at least one endpoint and no env override.
fn config_endpoints_configured(app: &AppHandle) -> bool {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|updater| updater.get("endpoints"))
        .and_then(Value::as_array)
        .is_some_and(|endpoints| !endpoints.is_empty())
}

/// Builds the updater, applying the endpoint override when present.
fn build_updater(app: &AppHandle) -> Result<tauri_plugin_updater::Updater, String> {
    let mut builder = app.updater_builder();
    if let Some(endpoints) = resolve_endpoints()? {
        builder = builder.endpoints(endpoints).map_err(|error| error.to_string())?;
    }
    builder.build().map_err(|error| error.to_string())
}

/// Checks the update channel without downloading anything.
///
/// This is the command the renderer calls (bridge: `window.vibe.updater.check()`).
#[tauri::command]
pub async fn check_for_updates(app: AppHandle) -> Result<UpdateStatus, String> {
    let current_version = app.package_info().version.to_string();
    let configured =
        config_endpoints_configured(&app) || std::env::var(ENDPOINT_ENV).is_ok_and(|raw| !raw.trim().is_empty());
    let mut status = UpdateStatus {
        configured,
        available: false,
        current_version,
        version: None,
        date: None,
        notes: None,
        error: None,
    };
    if !configured {
        // Fail honestly instead of throwing: the renderer shows an explicit
        // "updates not configured" state rather than a generic IPC error.
        status.error = Some(
            "no update endpoint configured: set plugins > updater > endpoints in tauri.conf.json \
             or the VIBECODE3_UPDATE_ENDPOINT environment variable"
                .into(),
        );
        return Ok(status);
    }
    let updater = match build_updater(&app) {
        Ok(updater) => updater,
        Err(error) => {
            status.error = Some(error);
            return Ok(status);
        }
    };
    match updater.check().await {
        Ok(Some(update)) => {
            status.available = true;
            status.version = Some(update.version.clone());
            status.date = update
                .raw_json
                .get("pub_date")
                .and_then(Value::as_str)
                .map(str::to_string);
            status.notes = update.body.clone();
        }
        Ok(None) => {}
        Err(error) => status.error = Some(error.to_string()),
    }
    Ok(status)
}

/// Downloads, verifies, installs and relaunches. Never returns on success.
///
/// Re-checks the channel first: the manifest an earlier `check_for_updates`
/// saw may have been superseded between the user clicking "install" and now.
#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), String> {
    let updater = build_updater(&app)?;
    let update = updater
        .check()
        .await
        .map_err(|error| format!("update check failed: {error}"))?
        .ok_or("no update available")?;
    let progress_app = app.clone();
    let mut downloaded: u64 = 0;
    update
        .download_and_install(
            move |chunk_len, content_length| {
                // Stream progress so the UI can show a real byte counter
                // instead of an indeterminate spinner. The plugin reports
                // per-chunk sizes, so accumulate before emitting.
                downloaded += chunk_len as u64;
                let _ = progress_app.emit(
                    PROGRESS_EVENT,
                    json!({
                        "downloadedBytes": downloaded,
                        "contentLength": content_length,
                    }),
                );
            },
            || {},
        )
        .await
        .map_err(|error| format!("update install failed: {error}"))?;
    // macOS: the bundle has been swapped; only a relaunch runs the new build.
    // `restart` exits the process, so this command never resolves on success.
    app.restart();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(raw: &str) -> Option<Vec<Url>> {
        parse_endpoint_urls(raw).expect("parse should succeed")
    }

    #[test]
    fn empty_endpoint_is_none() {
        assert!(urls("").is_none());
        assert!(urls("   ").is_none());
    }

    #[test]
    fn single_endpoint_parses() {
        let parsed = urls("https://updates.example.invalid/latest-mac.json").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].as_str(), "https://updates.example.invalid/latest-mac.json");
    }

    #[test]
    fn comma_separated_endpoints_parse() {
        let parsed = urls(
            "https://primary.example.invalid/latest-mac.json, https://mirror.example.invalid/latest-mac.json",
        )
        .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].host_str(), Some("mirror.example.invalid"));
    }

    #[test]
    fn invalid_url_is_rejected() {
        assert!(parse_endpoint_urls("not a url").is_err());
    }

    #[test]
    fn insecure_scheme_is_rejected() {
        assert!(parse_endpoint_urls("ftp://example.invalid/latest-mac.json").is_err());
    }

    #[test]
    fn status_serializes_with_camel_case_fields() {
        let status = UpdateStatus {
            configured: true,
            available: true,
            current_version: "0.0.1".into(),
            version: Some("0.0.2".into()),
            date: Some("2026-12-31T12:00:00Z".into()),
            notes: Some("release notes".into()),
            error: None,
        };
        let value = serde_json::to_value(&status).expect("serialize");
        for key in [
            "configured",
            "available",
            "currentVersion",
            "version",
            "date",
            "notes",
            "error",
        ] {
            assert!(value.get(key).is_some(), "missing key {key}");
        }
        assert_eq!(value["currentVersion"], "0.0.1");
        assert_eq!(value["version"], "0.0.2");
    }
}
