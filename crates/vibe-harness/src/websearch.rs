//! `web_search` + `apple_docs` — port of AgentCore `WebSearchTool` and
//! `AppleDocsTool`.
//!
//! Three providers, selected via args or environment:
//!   • Brave Search — paid free tier (2000 q/mo), reliable JSON.
//!   • SerpAPI      — paid, JSON, very reliable.
//!   • DuckDuckGo   — no key, scrapes html.duckduckgo.com (fragile).
//!
//! API keys are NOT hardcoded. Resolution order: `apiKey` arg (per-call
//! override), then the provider-specific env var
//! (BRAVE_SEARCH_API_KEY / SERPAPI_KEY), then the DuckDuckGo fallback.
//! Messages the Swift tool surfaces as plain `ToolResult` content (no-key
//! notices, "No results", auth failures) stay non-error results here too.

use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use crate::tools::{arg_opt_str, arg_str, ToolOutcome, ToolRuntime};

/// Swift `FetchURLTool`/`WebSearchTool` share this Chrome-on-macOS UA.
pub(crate) const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Endpoints per provider. Production callers pass `None` for the real
/// hosts; loopback tests point these at a local mock server.
#[derive(Clone)]
pub(crate) struct SearchEndpoints {
    pub brave: String,
    pub serpapi: String,
    pub duckduckgo: String,
}

impl Default for SearchEndpoints {
    fn default() -> Self {
        Self {
            brave: "https://api.search.brave.com".into(),
            serpapi: "https://serpapi.com".into(),
            duckduckgo: "https://html.duckduckgo.com".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchProvider {
    Brave,
    SerpApi,
    DuckDuckGo,
}

/// `SearchResult` — serialized in declaration order (title, url, snippet),
/// matching Swift's `Codable` field order.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

// ───────────────────────────── tool entries ───────────────────────────────

pub(crate) async fn tool_web_search(_runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let query = match arg_str(args, "query") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("web_search: {error}")),
    };
    let provider = arg_opt_str(args, "provider");
    let api_key = arg_opt_str(args, "apiKey").unwrap_or("");
    let body = run_search(provider, api_key, query, None).await;
    ToolOutcome::ok(body)
}

pub(crate) async fn tool_apple_docs(_runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let raw = match arg_str(args, "query") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("apple_docs: {error}")),
    };
    let query = raw.trim();
    if query.is_empty() {
        return ToolOutcome::error("Error: query is empty.");
    }
    let framework = arg_opt_str(args, "framework").map(|raw| raw.trim().to_lowercase());
    apple_docs_search(
        query,
        framework.as_deref(),
        arg_opt_str(args, "provider"),
        arg_opt_str(args, "apiKey"),
        None,
    )
    .await
}

/// Build the `site:developer.apple.com/documentation[/framework]` query and
/// delegate to the web_search provider machinery (Swift AppleDocsTool).
pub(crate) async fn apple_docs_search(
    query: &str,
    framework: Option<&str>,
    provider: Option<&str>,
    api_key: Option<&str>,
    endpoints: Option<&SearchEndpoints>,
) -> ToolOutcome {
    let mut site_path = "site:developer.apple.com/documentation".to_string();
    if let Some(framework) = framework.filter(|framework| !framework.is_empty()) {
        // Swift keeps letters, numbers, '-' and '.' only.
        let sanitized: String = framework
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '.')
            .collect();
        if !sanitized.is_empty() {
            site_path = format!("{site_path}/{sanitized}");
        }
    }
    let combined = format!("{site_path} {query}");
    let body = run_search(provider, api_key.unwrap_or(""), &combined, endpoints).await;
    ToolOutcome::ok(body)
}

// ────────────────────────────── providers ─────────────────────────────────

/// Resolve provider + key, then fetch. Mirrors `WebSearchTool.execute`:
/// notices and failures come back as plain content (never `isError`), except
/// the thrown invalid-argument paths handled by the tool entries above.
pub(crate) async fn run_search(
    provider_arg: Option<&str>,
    api_key_arg: &str,
    query: &str,
    endpoints: Option<&SearchEndpoints>,
) -> String {
    let provider = match provider_arg.map(str::to_lowercase).as_deref() {
        Some("brave") => SearchProvider::Brave,
        Some("serpapi") => SearchProvider::SerpApi,
        Some("duckduckgo") => SearchProvider::DuckDuckGo,
        _ => {
            // Auto: prefer brave if a key is present, else DDG.
            if std::env::var("BRAVE_SEARCH_API_KEY")
                .unwrap_or_default()
                .is_empty()
            {
                SearchProvider::DuckDuckGo
            } else {
                SearchProvider::Brave
            }
        }
    };
    let api_key = if api_key_arg.is_empty() {
        match provider {
            SearchProvider::Brave => std::env::var("BRAVE_SEARCH_API_KEY").unwrap_or_default(),
            SearchProvider::SerpApi => std::env::var("SERPAPI_KEY").unwrap_or_default(),
            SearchProvider::DuckDuckGo => String::new(),
        }
    } else {
        api_key_arg.to_string()
    };
    let endpoints = endpoints.cloned().unwrap_or_default();
    match provider {
        SearchProvider::Brave => brave_search(query, &api_key, &endpoints.brave).await,
        SearchProvider::SerpApi => serpapi_search(query, &api_key, &endpoints.serpapi).await,
        SearchProvider::DuckDuckGo => duck_duck_go_search(query, &endpoints.duckduckgo).await,
    }
}

/// Percent-encode like Foundation's `.urlQueryAllowed` character set:
/// alphanumerics plus `!$&'()*+,-./:;=?@_~` survive; everything else becomes
/// uppercase UTF-8 percent escapes. This is what Swift's
/// `addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed)` produces.
fn swift_query_encode(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    for byte in query.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || b"!$&'()*+,-./:;=?@_~".contains(byte) {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

async fn brave_search(query: &str, key: &str, root: &str) -> String {
    if key.is_empty() {
        return "Brave Search API key not configured. Set BRAVE_SEARCH_API_KEY env var, or pass apiKey. Get one free at https://api.search.brave.com.".into();
    }
    let url = format!(
        "{root}/res/v1/web/search?q={}&count=10",
        swift_query_encode(query)
    );
    let client = match reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build() {
        Ok(client) => client,
        Err(error) => return format!("Brave Search error: {error}"),
    };
    let result: Result<String, String> = async {
        let response = client
            .get(&url)
            .header("X-Subscription-Token", key)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        if !status.is_success() {
            let code = status.as_u16();
            if code == 401 || code == 403 || code == 422 {
                let body = response.text().await.unwrap_or_default();
                let hint = if body.contains("missing") {
                    "missing"
                } else if body.contains("invalid") {
                    "invalid"
                } else {
                    "rejected"
                };
                return Ok(format!(
                    "Brave Search auth failed (HTTP {code}, token {hint}). Verify the API key."
                ));
            }
            if code == 429 {
                return Ok(
                    "Brave Search rate limit hit (HTTP 429). Free tier is 1 query/second; wait a moment."
                        .into(),
                );
            }
            return Ok(format!("Error: HTTP {code} from Brave Search API."));
        }
        let body = response.text().await.map_err(|error| error.to_string())?;
        Ok(parse_brave_results(&body, query))
    }
    .await;
    match result {
        Ok(body) => body,
        Err(error) => format!("Brave Search error: {error}"),
    }
}

/// Swift: `web.results` (title/url/description), first 10; a missing JSON
/// shape → "No results", an empty set → "No results for: <query>".
fn parse_brave_results(body: &str, query: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok().and_then(|json| {
        json.get("web")
            .and_then(|web| web.get("results"))
            .and_then(Value::as_array)
            .map(|results| {
                results
                    .iter()
                    .take(10)
                    .map(|entry| SearchResult {
                        title: entry
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                        url: entry
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                        snippet: entry
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                    })
                    .collect::<Vec<_>>()
            })
    });
    match parsed {
        None => "No results".into(),
        Some(results) if results.is_empty() => format!("No results for: {query}"),
        Some(results) => encode_results(&results),
    }
}

async fn serpapi_search(query: &str, key: &str, root: &str) -> String {
    if key.is_empty() {
        return "SerpAPI key not configured. Set SERPAPI_KEY env var, or pass apiKey.".into();
    }
    let url = format!(
        "{root}/search?q={}&api_key={key}&num=5",
        swift_query_encode(query)
    );
    let client = match reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build() {
        Ok(client) => client,
        Err(error) => return format!("Search error: {error}"),
    };
    let result: Result<String, String> = async {
        let response = client
            .get(&url)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let body = response.text().await.map_err(|error| error.to_string())?;
        let parsed = serde_json::from_str::<Value>(&body).ok().and_then(|json| {
            json.get("organic_results")
                .and_then(Value::as_array)
                .map(|results| {
                    results
                        .iter()
                        .take(5)
                        .map(|entry| SearchResult {
                            title: entry
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .into(),
                            url: entry
                                .get("link")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .into(),
                            snippet: entry
                                .get("snippet")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .into(),
                        })
                        .collect::<Vec<_>>()
                })
        });
        Ok(match parsed {
            None => "No results".into(),
            Some(results) => encode_results(&results),
        })
    }
    .await;
    match result {
        Ok(body) => body,
        Err(error) => format!("Search error: {error}"),
    }
}

async fn duck_duck_go_search(query: &str, root: &str) -> String {
    let url = format!("{root}/html/?q={}", swift_query_encode(query));
    let client = match reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build() {
        Ok(client) => client,
        Err(error) => return format!("Search error: {error}"),
    };
    let result: Result<String, String> = async {
        let response = client
            .get(&url)
            .header("User-Agent", BROWSER_USER_AGENT)
            .header("Accept", "text/html,application/xhtml+xml")
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let bytes = response.bytes().await.map_err(|error| error.to_string())?;
        let html = match String::from_utf8(bytes.to_vec()) {
            Ok(html) => html,
            Err(_) => return Ok("Error: bad encoding".into()),
        };
        let results = parse_ddg_results(&html, 5);
        Ok(if results.is_empty() {
            format!(
                "No results for: {query}. (DuckDuckGo returned an empty page — possibly rate-limited or layout changed. Try a different provider.)"
            )
        } else {
            encode_results(&results)
        })
    }
    .await;
    match result {
        Ok(body) => body,
        Err(error) => format!("Search error: {error}"),
    }
}

// ─────────────────────────── DDG HTML parser ──────────────────────────────

/// Port of `WebSearchTool.parseDDGResults`: anchor-scrape DuckDuckGo's HTML
/// fallback page. Title anchors must carry `class="result__a"` before
/// `href="…"`; snippets pair with titles by document index (Swift zips the
/// two match lists positionally).
pub(crate) fn parse_ddg_results(html: &str, limit: usize) -> Vec<SearchResult> {
    let title_re = Regex::new(r#"<a[^>]*class="result__a"[^>]*href="([^"]+)"[^>]*>([\s\S]*?)</a>"#)
        .expect("valid DDG title pattern");
    let snippet_re = Regex::new(r#"<a[^>]*class="result__snippet"[^>]*>([\s\S]*?)</a>"#)
        .expect("valid DDG snippet pattern");

    let titles: Vec<(String, String)> = title_re
        .captures_iter(html)
        .map(|captures| (captures[1].to_string(), captures[2].to_string()))
        .collect();
    let snippets: Vec<String> = snippet_re
        .captures_iter(html)
        .map(|captures| captures[1].to_string())
        .collect();

    let mut results = Vec::new();
    for (index, (raw_url, raw_title)) in titles.iter().take(limit).enumerate() {
        let snippet_raw = snippets.get(index).cloned().unwrap_or_default();
        let result = SearchResult {
            title: decode_entities(&strip_tags(raw_title)),
            url: clean_url(raw_url),
            snippet: decode_entities(&strip_tags(&snippet_raw)),
        };
        if !result.title.is_empty() && !result.url.is_empty() {
            results.push(result);
        }
    }
    results
}

/// Port of `WebSearchTool.cleanURL`: unwrap DuckDuckGo's `uddg=` redirect
/// parameter (percent-decoded, strict — malformed escapes keep the original)
/// and upgrade protocol-relative `//` URLs to `https:`.
pub(crate) fn clean_url(raw: &str) -> String {
    let mut url = raw.to_string();
    if let Some(position) = url.find("uddg=") {
        let after = &url[position + "uddg=".len()..];
        let end = after.find('&').unwrap_or(after.len());
        let encoded = &after[..end];
        if let Some(decoded) = percent_decode_strict(encoded) {
            if !decoded.is_empty() {
                url = decoded;
            }
        }
    }
    if url.starts_with("//") {
        url = format!("https:{url}");
    }
    url
}

/// `removingPercentEncoding` semantics: decode valid `%XX` escapes to bytes;
/// a malformed escape makes the whole decode fail (None).
pub(crate) fn percent_decode_strict(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 3 > bytes.len() {
                return None;
            }
            let hex = &encoded[index + 1..index + 3];
            let value = u8::from_str_radix(hex, 16).ok()?;
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub(crate) fn strip_tags(text: &str) -> String {
    Regex::new("<[^>]+>")
        .expect("valid strip pattern")
        .replace_all(text, "")
        .into_owned()
}

/// The WebSearchTool entity set (subset used by the DDG parser).
pub(crate) fn decode_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

/// Encode results exactly like Swift's `JSONEncoder` default output:
/// compact, fields in declaration order, and forward slashes escaped
/// (`/` → `\/`) — Foundation's default behavior.
pub(crate) fn encode_results(results: &[SearchResult]) -> String {
    let items = results
        .iter()
        .map(|result| {
            format!(
                "{{\"title\":{},\"url\":{},\"snippet\":{}}}",
                swift_json_string(&result.title),
                swift_json_string(&result.url),
                swift_json_string(&result.snippet)
            )
        })
        .collect::<Vec<_>>();
    format!("[{}]", items.join(","))
}

/// JSON string escaping that matches Foundation `JSONEncoder`: quotes and
/// backslashes escaped, `/` → `\/`, control characters as `\u00xx`.
pub(crate) fn swift_json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' => out.push_str("\\/"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ─────────────────────────────── tests ─────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::execute_tool;
    use crate::tools::test_support::harness;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn web_search_tool_validates_and_reports_missing_keys() {
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let cancel = CancellationToken::new();

        // Missing query → invalid-argument error before any network.
        let missing = execute_tool("web_search", r#"{}"#, &env.runtime, &cancel).await;
        assert!(missing.is_error);
        assert_eq!(missing.content, "web_search: Missing string 'query'");

        // apple_docs: empty query is an error.
        let docs = execute_tool("apple_docs", r#"{"query":"   "}"#, &env.runtime, &cancel).await;
        assert!(docs.is_error);
        assert_eq!(docs.content, "Error: query is empty.");

        // No-key notices come back as plain content, NOT errors — Swift
        // returns them via `ToolResult(content:)` with isError=false. The
        // provider entry functions are used directly so this never depends
        // on the ambient environment or the network.
        assert_eq!(
            brave_search("rust", "", "https://api.search.brave.com").await,
            "Brave Search API key not configured. Set BRAVE_SEARCH_API_KEY env var, or pass apiKey. Get one free at https://api.search.brave.com."
        );
        assert_eq!(
            serpapi_search("rust", "", "https://serpapi.com").await,
            "SerpAPI key not configured. Set SERPAPI_KEY env var, or pass apiKey."
        );
    }

    // Loopback DDG-shaped page mirroring html.duckduckgo.com: redirect-wrapped
    // hrefs, entity-encoded titles, HTML inside snippets, one entry without a
    // snippet (the third title pairs with no snippet, like Swift's zip).
    const DDG_PAGE: &str = "<html><body>\
<div class=\"result\"><a class=\"result__a\" href=\"//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc%2Erust%2Dlang%2Eorg%2Fstd%2F&amp;rut=abc\">Rust &amp; std docs</a>\
<a class=\"result__snippet\">Free &lt;book&gt; at doc.rust-lang.org/std/</a></div>\
<div class=\"result\"><a class=\"result__a\" href=\"https://example.com/second\">Second hit</a>\
<a class=\"result__snippet\">Snippet <b>three</b></a></div>\
<div class=\"result\"><a class=\"result__a\" href=\"//duckduckgo.com/l/?uddg=https%3A%2F%2Fthird%2Eexample%2Fpath%3Fa%3D1%26b%3D2\"><b>Third &quot;quoted&quot; title</b></a></div>\
</body></html>";

    #[tokio::test]
    async fn web_search_ddg_loopback_parses_and_encodes_results() {
        let (base, _server) =
            crate::webfetch::tests_support::mock_http_server(Arc::new(move |path| {
                if path.starts_with("/html/?q=") {
                    crate::webfetch::tests_support::MockResponse::html(200, DDG_PAGE.to_string())
                } else {
                    crate::webfetch::tests_support::MockResponse::html(
                        200,
                        "<html></html>".to_string(),
                    )
                }
            }))
            .await;

        let endpoints = SearchEndpoints {
            brave: base.clone(),
            serpapi: base.clone(),
            duckduckgo: base.clone(),
        };
        let body = run_search(Some("duckduckgo"), "", "rust std docs", Some(&endpoints)).await;
        // Exact Swift JSONEncoder output: declaration field order and
        // escaped forward slashes.
        assert_eq!(
            body,
            r#"[{"title":"Rust & std docs","url":"https:\/\/doc.rust-lang.org\/std\/","snippet":"Free <book> at doc.rust-lang.org\/std\/"},{"title":"Second hit","url":"https:\/\/example.com\/second","snippet":"Snippet three"},{"title":"Third \"quoted\" title","url":"https:\/\/third.example\/path?a=1&b=2","snippet":""}]"#,
            "body: {body}"
        );

        // Empty page → the exact no-results notice.
        let empty_endpoints = SearchEndpoints {
            brave: base.clone(),
            serpapi: base.clone(),
            duckduckgo: format!("{base}/empty-root"),
        };
        let body = run_search(Some("duckduckgo"), "", "nothing", Some(&empty_endpoints)).await;
        assert_eq!(
            body,
            "No results for: nothing. (DuckDuckGo returned an empty page — possibly rate-limited or layout changed. Try a different provider.)"
        );
    }

    #[tokio::test]
    async fn brave_loopback_maps_json_auth_and_rate_limit_errors() {
        let (base, _server) =
            crate::webfetch::tests_support::mock_http_server(Arc::new(move |path| {
                if path.starts_with("/res/v1/web/search") {
                    if path.contains("q=bad") {
                        crate::webfetch::tests_support::MockResponse::json(
                            401,
                            "{\"message\":\"missing token\"}".to_string(),
                        )
                    } else if path.contains("q=throttle") {
                        crate::webfetch::tests_support::MockResponse::json(429, "{}".to_string())
                    } else {
                        crate::webfetch::tests_support::MockResponse::json(
                            200,
                            "{\"web\":{\"results\":[{\"title\":\"Brave hit\",\"url\":\"https://brave.example/a\",\"description\":\"snippet one\"}]}}".to_string(),
                        )
                    }
                } else {
                    crate::webfetch::tests_support::MockResponse::html(404, String::new())
                }
            }))
            .await;

        let endpoints = SearchEndpoints {
            brave: base.clone(),
            serpapi: base.clone(),
            duckduckgo: base.clone(),
        };
        let body = run_search(Some("brave"), "key-one", "good query", Some(&endpoints)).await;
        assert_eq!(
            body,
            r#"[{"title":"Brave hit","url":"https:\/\/brave.example\/a","snippet":"snippet one"}]"#
        );
        let body = run_search(Some("brave"), "key-one", "bad", Some(&endpoints)).await;
        assert_eq!(
            body,
            "Brave Search auth failed (HTTP 401, token missing). Verify the API key."
        );
        let body = run_search(Some("brave"), "key-one", "throttle", Some(&endpoints)).await;
        assert_eq!(
            body,
            "Brave Search rate limit hit (HTTP 429). Free tier is 1 query/second; wait a moment."
        );
    }

    #[tokio::test]
    async fn apple_docs_builds_site_filter_and_sanitizes_framework() {
        let (base, _server) =
            crate::webfetch::tests_support::mock_http_server(Arc::new(move |path| {
                // swift_query_encode keeps ':' and '/' (Foundation's
                // urlQueryAllowed) and escapes spaces; the combined query
                // must carry the site: filter plus the sanitized framework.
                assert!(
                    path.starts_with(
                        "/html/?q=site:developer.apple.com/documentation/swiftui%20"
                    ),
                    "unexpected DDG query path: {path}"
                );
                crate::webfetch::tests_support::MockResponse::html(
                    200,
                    "<a class=\"result__a\" href=\"https://developer.apple.com/documentation/swiftui/view\">SwiftUI View</a>".to_string(),
                )
            }))
            .await;
        let endpoints = SearchEndpoints {
            brave: base.clone(),
            serpapi: base.clone(),
            duckduckgo: base.clone(),
        };
        // The tool entry trims + lowercases the framework before delegating
        // (Swift AppleDocsTool); apple_docs_search then keeps only letters,
        // numbers, '-' and '.'.
        let outcome = apple_docs_search(
            "View rendering",
            Some("swift ui!"),
            Some("duckduckgo"),
            None,
            Some(&endpoints),
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(
            outcome.content,
            r#"[{"title":"SwiftUI View","url":"https:\/\/developer.apple.com\/documentation\/swiftui\/view","snippet":""}]"#
        );
    }

    #[test]
    fn ddg_helpers_match_swift_cleaning_rules() {
        assert_eq!(
            clean_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fx.io%2Fa&rut=1"),
            "https://x.io/a"
        );
        assert_eq!(
            clean_url("https://plain.example/x"),
            "https://plain.example/x"
        );
        // Malformed percent escape keeps the original (Swift nil decode).
        assert_eq!(
            clean_url("//duckduckgo.com/l/?uddg=%zz"),
            "https://duckduckgo.com/l/?uddg=%zz"
        );
        assert_eq!(strip_tags("<b>bold</b>"), "bold");
        assert_eq!(decode_entities("A &amp; B&#39;s&nbsp;"), "A & B's");
        assert_eq!(swift_json_string("a\"b\\c/d"), "\"a\\\"b\\\\c\\/d\"");
    }
}
