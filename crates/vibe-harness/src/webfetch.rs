//! `fetch_url` + `fetch_rss` — port of AgentCore `FetchURLTool` and
//! `FetchRSSTool`.
//!
//! fetch_url grabs a page and returns its main text with HTML stripped
//! (verification layer after web_search): 2 MB raw cap, 10K cleaned-text
//! cap, consent-wall hint, and an SSRF guard that refuses local/private
//! addresses.
//!
//! fetch_rss parses RSS 2.0 / Atom 1.0 feeds (25 items, 400-char summary
//! cap) and auto-discovers feeds from a homepage via common feed paths and
//! HTML `<link rel="alternate">` autodiscovery.

use std::time::Duration;

use regex::Regex;
use reqwest::Url;
use serde_json::Value;

use crate::tools::{arg_str, ToolOutcome, ToolRuntime};
use crate::websearch::BROWSER_USER_AGENT;

const RESPONSE_BYTE_CAP: usize = 2_000_000;
const CLEANED_CHAR_CAP: usize = 10_000;
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ITEMS_RETURNED: usize = 25;
const SUMMARY_CHAR_CAP: usize = 400;

/// Common RSS / Atom path suffixes probed when the user gives a homepage
/// URL instead of a feed URL (Swift `candidateSuffixes`, same order).
const CANDIDATE_SUFFIXES: [&str; 12] = [
    "/rss",
    "/rss/",
    "/feed",
    "/feed/",
    "/rss.xml",
    "/feed.xml",
    "/atom.xml",
    "/index.xml",
    "/feed/rss.xml",
    "/rss/index.xml",
    "/?feed=rss2",
    "/feeds/posts/default",
];

#[derive(Debug, Clone)]
pub(crate) struct FetchResult {
    pub output: String,
    pub is_error: bool,
}

impl FetchResult {
    fn ok(output: String) -> Self {
        Self {
            output,
            is_error: false,
        }
    }
    fn err(output: String) -> Self {
        Self {
            output,
            is_error: true,
        }
    }
}

// ───────────────────────────── tool entries ───────────────────────────────

pub(crate) async fn tool_fetch_url(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let raw = match arg_str(args, "url") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("fetch_url: {error}")),
    };
    let _ = runtime;
    // Harness-speed cut from AgentCore: fetch_url of the GitHub REST PR or
    // compare endpoints fails closed with gh guidance instead of a probe.
    if let Some(denied) = crate::pr_policy::prefer_gh_denial_for_fetch_url(raw) {
        return ToolOutcome::error(denied);
    }
    let result = fetch_url_document(raw, false).await;
    ToolOutcome {
        content: result.output,
        is_error: result.is_error,
        ..ToolOutcome::default()
    }
}

pub(crate) async fn tool_fetch_rss(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let raw = match arg_str(args, "url") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("fetch_rss: {error}")),
    };
    let _ = runtime;
    let result = fetch_rss_feed(raw, false).await;
    ToolOutcome {
        content: result.output,
        is_error: result.is_error,
        ..ToolOutcome::default()
    }
}

// ───────────────────────────── SSRF host guard ─────────────────────────────

/// Port of `FetchURLTool.isBlocked(host:)` — refuse localhost, loopback,
/// private, link-local and IPv6-mapped addresses.
pub(crate) fn is_blocked_host(host: &str) -> bool {
    let mut h = host.to_lowercase();
    if h.starts_with('[') && h.ends_with(']') {
        h = h[1..h.len() - 1].to_string();
    }
    while h.ends_with('.') {
        h.pop();
    }
    if h.is_empty() {
        return true;
    }
    if h == "localhost" || h == "0" {
        return true;
    }
    if let Some(rest) = h.strip_prefix("::ffff:") {
        return is_blocked_host(rest);
    }
    if let Some(rest) = h.strip_prefix("0:0:0:0:0:ffff:") {
        return is_blocked_host(rest);
    }
    if h == "::1" {
        return true;
    }
    if !h.contains('.') && !h.contains(':') {
        if let Ok(number) = h.parse::<u32>() {
            let dotted = format!(
                "{}.{}.{}.{}",
                (number >> 24) & 0xff,
                (number >> 16) & 0xff,
                (number >> 8) & 0xff,
                number & 0xff
            );
            return is_blocked_host(&dotted);
        }
    }
    const PRIVATE_PREFIXES: [&str; 5] = ["127.", "10.", "192.168.", "169.254.", "0."];
    if PRIVATE_PREFIXES.iter().any(|prefix| h.starts_with(prefix)) {
        return true;
    }
    if h.starts_with("172.") {
        let parts: Vec<&str> = h.split('.').collect();
        if parts.len() >= 2 {
            if let Ok(second) = parts[1].parse::<i64>() {
                if (16..=31).contains(&second) {
                    return true;
                }
            }
        }
    }
    false
}

// ────────────────────────────── HTTP plumbing ──────────────────────────────

/// Parse + scheme-check like Swift's `URL(string:)` + `scheme` guard.
fn parse_http_url(raw: &str) -> Result<Url, FetchResult> {
    let invalid = || {
        FetchResult::err("Error: invalid URL. Must be an absolute http:// or https:// URL.".into())
    };
    match Url::parse(raw.trim()) {
        Ok(url) => {
            let scheme = url.scheme().to_lowercase();
            if scheme == "http" || scheme == "https" {
                Ok(url)
            } else {
                Err(invalid())
            }
        }
        Err(_) => Err(invalid()),
    }
}

fn guard_blocked(url: &Url, allow_local: bool) -> Result<(), FetchResult> {
    if allow_local {
        return Ok(());
    }
    if let Some(host) = url.host_str().map(|host| host.to_lowercase()) {
        if is_blocked_host(&host) {
            return Err(FetchResult::err(format!(
                "Error: refusing to fetch '{host}' — local or private addresses are blocked for safety."
            )));
        }
    }
    Ok(())
}

async fn http_get_bytes(url: &Url, accept: &str) -> Result<(u16, Vec<u8>), String> {
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(url.clone())
        .header("User-Agent", BROWSER_USER_AGENT)
        .header("Accept", accept)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let bytes = response.bytes().await.map_err(|error| error.to_string())?;
    Ok((status, bytes.to_vec()))
}

/// Decode like Swift: strict UTF-8 first, then ISO Latin-1 (which always
/// succeeds byte-per-codepoint).
fn decode_body(bytes: &[u8]) -> String {
    match String::from_utf8(bytes.to_vec()) {
        Ok(text) => text,
        Err(_) => bytes.iter().map(|byte| char::from(*byte)).collect(),
    }
}

// ─────────────────────────────── fetch_url ────────────────────────────────

/// Swift `FetchURLTool.fetch(url:)`. `allow_local` exists only for loopback
/// tests; the tool always passes false.
pub(crate) async fn fetch_url_document(raw_url: &str, allow_local: bool) -> FetchResult {
    let url = match parse_http_url(raw_url) {
        Ok(url) => url,
        Err(result) => return result,
    };
    if let Err(result) = guard_blocked(&url, allow_local) {
        return result;
    }
    let host = url.host_str().unwrap_or("server").to_string();
    let request_url = url.clone();
    let outcome: Result<FetchResult, String> = async {
        let (status, body) = http_get_bytes(
            &request_url,
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .await?;
        if !(200..=299).contains(&status) {
            return Ok(FetchResult::err(format!("Error: HTTP {status} from {host}.")));
        }
        let bounded = &body[..body.len().min(RESPONSE_BYTE_CAP)];
        let html = decode_body(bounded);
        if html.is_empty() {
            return Ok(FetchResult::err(format!(
                "Error: empty or non-text response from {host}."
            )));
        }
        let cleaned = clean_html(&html);
        let body = if cleaned.chars().count() > CLEANED_CHAR_CAP {
            let kept: String = cleaned.chars().take(CLEANED_CHAR_CAP).collect();
            let remaining = cleaned.chars().count() - CLEANED_CHAR_CAP;
            format!("{kept}\n\n[…truncated, {remaining} more characters in original.]")
        } else {
            cleaned
        };
        let mut header = format!("URL: {}", url.as_str());
        if looks_like_consent_wall(&body) {
            header.push_str("\n\n[Note: This page returned a cookie/consent wall instead of article content. If you need headlines or syndicated items from this site, try `fetch_rss` with the same URL — it auto-discovers feed paths and bypasses consent overlays.]");
        }
        Ok(FetchResult::ok(format!("{header}\n\n{body}")))
    }
    .await;
    match outcome {
        Ok(result) => result,
        Err(error) => FetchResult::err(format!("Error fetching URL: {error}")),
    }
}

/// Swift `cleanHTML`: strip script/style blocks, newline block tags, drop
/// remaining tags, decode entities, normalise whitespace.
pub(crate) fn clean_html(html: &str) -> String {
    let mut text = html.to_string();
    for tag in ["script", "style", "noscript", "iframe", "svg", "template"] {
        text = regex_replace(&text, &format!(r"(?i)<{tag}[^>]*>[\s\S]*?</{tag}>"), " ");
    }
    for tag in [
        "br", "p", "div", "h1", "h2", "h3", "h4", "h5", "h6", "li", "tr", "section", "article",
        "header", "footer",
    ] {
        text = regex_replace(&text, &format!(r"(?i)</?{}\b[^>]*>", tag), "\n");
    }
    text = regex_replace(&text, r"<[^>]+>", "");
    text = decode_entities_full(&text);
    text = regex_replace(&text, r"[ \t\x{00A0}]+", " ");
    text = regex_replace(&text, r"\n\s*\n\s*\n+", "\n\n");
    text.trim().to_string()
}

fn regex_replace(text: &str, pattern: &str, replacement: &str) -> String {
    match Regex::new(pattern) {
        Ok(regex) => regex.replace_all(text, replacement).into_owned(),
        Err(_) => text.to_string(),
    }
}

/// The FetchURLTool entity set (wider than web_search's).
fn decode_entities_full(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&hellip;", "…")
        .replace("&ldquo;", "\u{201c}")
        .replace("&rdquo;", "\u{201d}")
        .replace("&lsquo;", "\u{2018}")
        .replace("&rsquo;", "\u{2019}")
}

/// Consent-wall heuristic (Swift `looksLikeConsentWall`): a context word AND
/// an action phrase within the first 2000 characters.
pub(crate) fn looks_like_consent_wall(text: &str) -> bool {
    let head: String = text.chars().take(2000).collect::<String>().to_lowercase();
    const CONTEXT_HITS: [&str; 14] = [
        "consent",
        "samtykke",
        "einwilligung",
        "consentement",
        "consentimiento",
        "guce",
        "iab",
        "tcfv",
        "onetrust",
        "quantcast",
        "cookie",
        "cookies",
        "privacy choices",
        "privatlivsvalg",
    ];
    const ACTION_HITS: [&str; 16] = [
        "accept all",
        "acceptér alle",
        "accepter alle",
        "akzeptieren",
        "tout accepter",
        "aceptar todo",
        "reject all",
        "afvis alle",
        "ablehnen",
        "tout refuser",
        "rechazar todo",
        "manage privacy",
        "administrer privatliv",
        "datenschutz verwalten",
        "manage preferences",
        "manage settings",
    ];
    let has_context = CONTEXT_HITS.iter().any(|hit| head.contains(hit));
    let has_action = ACTION_HITS.iter().any(|hit| head.contains(hit));
    has_context && has_action
}

// ─────────────────────────────── fetch_rss ────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct FeedItem {
    pub title: String,
    pub link: String,
    pub published: String,
    pub summary: String,
}

/// Swift `FetchRSSTool.fetch(url:)`. `allow_local` exists only for loopback
/// tests; the tool always passes false.
pub(crate) async fn fetch_rss_feed(raw_url: &str, allow_local: bool) -> FetchResult {
    let url = match parse_http_url(raw_url) {
        Ok(url) => url,
        Err(result) => return result,
    };
    if let Err(result) = guard_blocked(&url, allow_local) {
        return result;
    }

    let mut attempted: Vec<String> = Vec::new();

    // Strategy 1 — try verbatim.
    attempted.push(url.as_str().to_string());
    if let Some(result) = try_feed(&url).await {
        return result;
    }

    if looks_like_feed_path(url.path()) {
        return FetchResult::err(format!(
            "Error: {} does not return a valid RSS or Atom feed (got HTTP error, empty body, or unrecognised XML root). The path looks like a feed but didn't parse as one.",
            url.as_str()
        ));
    }

    // Strategy 2 — probe candidate paths.
    for probe in build_probe_urls(&url) {
        attempted.push(probe.as_str().to_string());
        if let Some(result) = try_feed(&probe).await {
            return result;
        }
    }

    // Strategy 3 — HTML autodiscovery via <link rel="alternate">.
    if let Some(discovered) = discover_feed_via_html_link(&url, allow_local).await {
        attempted.push(discovered.as_str().to_string());
        if let Some(result) = try_feed(&discovered).await {
            return result;
        }
    }

    FetchResult::err(format!(
        "Error: no RSS or Atom feed found for {}. Tried {} candidate URL(s) including common feed paths and HTML <link rel=\"alternate\"> autodiscovery. The site may not publish a feed.",
        url.as_str(),
        attempted.len()
    ))
}

/// Swift `looksLikeFeedPath` on the percent-decoded URL path.
fn looks_like_feed_path(path: &str) -> bool {
    let decoded = crate::websearch::percent_decode_strict(path)
        .unwrap_or_else(|| path.to_string())
        .to_lowercase();
    decoded.ends_with(".xml")
        || decoded.ends_with(".rss")
        || decoded.ends_with(".atom")
        || decoded.contains("/rss")
        || decoded.contains("/feed")
        || decoded.contains("/atom")
}

/// Swift `buildProbeURLs`: host-root candidates first, then the same
/// suffixes under the original path; de-duplicated.
fn build_probe_urls(url: &Url) -> Vec<Url> {
    fn push(result: &mut Vec<Url>, seen: &mut Vec<String>, candidate: String) {
        if seen.contains(&candidate) {
            return;
        }
        if let Ok(parsed) = Url::parse(&candidate) {
            seen.push(candidate);
            result.push(parsed);
        }
    }

    let mut result: Vec<Url> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or("");
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let authority = format!("{scheme}://{host}{port}");

    for suffix in CANDIDATE_SUFFIXES {
        let candidate = format!(
            "{authority}{}{}",
            suffix_to_path(suffix),
            suffix_to_query(suffix)
        );
        push(&mut result, &mut seen, candidate);
    }

    let trimmed_path = url.path().trim_matches('/').to_string();
    if !trimmed_path.is_empty() {
        for suffix in CANDIDATE_SUFFIXES {
            let candidate = format!("{authority}/{}{}", trimmed_path, suffix_to_path(suffix))
                + suffix_to_query(suffix);
            push(&mut result, &mut seen, candidate);
        }
    }

    result
}

fn suffix_to_path(suffix: &str) -> &str {
    match suffix.find('?') {
        Some(position) => &suffix[..position],
        None => suffix,
    }
}

fn suffix_to_query(suffix: &str) -> &str {
    match suffix.find('?') {
        Some(position) => &suffix[position..],
        None => "",
    }
}

/// One feed fetch attempt: 2xx + recognizable XML root + parseable feed.
/// `None` means "not a feed here, keep looking" (Swift `tryFeed`).
async fn try_feed(url: &Url) -> Option<FetchResult> {
    let request_url = url.clone();
    let (status, body) = http_get_bytes(
        &request_url,
        "application/rss+xml, application/atom+xml, application/xml;q=0.9, text/xml;q=0.8",
    )
    .await
    .ok()?;
    if !(200..=299).contains(&status) {
        return None;
    }
    let bounded = &body[..body.len().min(RESPONSE_BYTE_CAP)];
    let head = String::from_utf8(bounded[..bounded.len().min(2048)].to_vec()).unwrap_or_default();
    if !(head.contains("<rss") || head.contains("<feed") || head.contains("<rdf:RDF")) {
        return None;
    }
    let items = parse_feed(bounded)?;
    let limited: Vec<FeedItem> = items.iter().take(MAX_ITEMS_RETURNED).cloned().collect();
    let body = render_items(&limited, url.as_str(), items.len());
    Some(FetchResult::ok(body))
}

/// Swift `render(items:fromURL:totalCount:)`.
fn render_items(items: &[FeedItem], from_url: &str, total_count: usize) -> String {
    let mut out = format!(
        "Feed: {from_url}\nItems: {total_count} (showing {})\n\n",
        items.len()
    );
    for (index, item) in items.iter().enumerate() {
        out.push_str(&format!("[{}] {}\n", index + 1, item.title));
        if !item.link.is_empty() {
            out.push_str(&format!("    {}\n", item.link));
        }
        if !item.published.is_empty() {
            out.push_str(&format!("    {}\n", item.published));
        }
        if !item.summary.is_empty() {
            let trimmed = if item.summary.chars().count() > SUMMARY_CHAR_CAP {
                let kept: String = item.summary.chars().take(SUMMARY_CHAR_CAP).collect();
                format!("{kept}…")
            } else {
                item.summary.clone()
            };
            out.push_str(&format!("    {trimmed}\n"));
        }
        out.push('\n');
    }
    out.trim().to_string()
}

/// HTML autodiscovery: fetch the page, scan up to `</head>` (case-insensitive
/// like Swift) or the first 50K characters for a feed <link>, and resolve it
/// against the base URL.
async fn discover_feed_via_html_link(url: &Url, allow_local: bool) -> Option<Url> {
    if guard_blocked(url, allow_local).is_err() {
        return None;
    }
    let request_url = url.clone();
    let (status, body) = http_get_bytes(
        &request_url,
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
    )
    .await
    .ok()?;
    if !(200..=299).contains(&status) {
        return None;
    }
    let bounded = &body[..body.len().min(RESPONSE_BYTE_CAP)];
    let html = decode_body(bounded);

    let region: String = match Regex::new(r"(?i)</head>").ok()?.find(&html) {
        Some(found) => html[..found.end()].to_string(),
        None => html.chars().take(50_000).collect(),
    };
    first_feed_link(&region, url, allow_local)
}

/// Swift `firstFeedLink`: first <link> tag with rel containing "alternate",
/// an RSS/Atom type and a non-empty href, resolved against the base URL.
/// Blocked discovered hosts are skipped (the test-only `allow_local` bypass
/// relaxes that, like the outer SSRF guard).
fn first_feed_link(region: &str, base: &Url, allow_local: bool) -> Option<Url> {
    let link_re = Regex::new(r"(?i)<link\b[^>]*>").expect("valid link pattern");
    for found in link_re.find_iter(region) {
        let tag = found.as_str();
        let rel = attribute_value("rel", tag)
            .map(|value| value.to_lowercase())
            .unwrap_or_default();
        let kind = attribute_value("type", tag)
            .map(|value| value.to_lowercase())
            .unwrap_or_default();
        if !rel.contains("alternate") {
            continue;
        }
        if kind != "application/rss+xml" && kind != "application/atom+xml" {
            continue;
        }
        let href = match attribute_value("href", tag) {
            Some(href) if !href.is_empty() => href,
            _ => continue,
        };
        if let Ok(resolved) = base.join(&href) {
            if !allow_local {
                if let Some(host) = resolved.host_str().map(|host| host.to_lowercase()) {
                    if is_blocked_host(&host) {
                        continue;
                    }
                }
            }
            return Some(resolved);
        }
    }
    None
}

/// Swift `attributeValue(of:in:)`: double-quoted, single-quoted, then bare
/// value forms, case-insensitive.
pub(crate) fn attribute_value(name: &str, tag: &str) -> Option<String> {
    for pattern in [
        format!(r#"(?i){name}\s*=\s*"([^"]*)""#),
        format!(r"(?i){name}\s*=\s*'([^']*)'"),
        format!(r"(?i){name}\s*=\s*([^\s>]+)"),
    ] {
        let Ok(regex) = Regex::new(&pattern) else {
            continue;
        };
        if let Some(captures) = regex.captures(tag) {
            return Some(captures[1].to_string());
        }
    }
    None
}

// ─────────────────────────── feed XML parser ───────────────────────────────

/// Port of `FeedXMLParser` (Foundation XMLParser delegate) as a small
/// event scanner. Handles RSS 2.0 `<item>` and Atom `<entry>`, CDATA, the
/// five predefined XML entities and numeric character references. Like
/// Foundation, undeclared entities (e.g. `&nbsp;`) are a hard parse failure
/// — the caller treats that as "not a feed".
pub(crate) fn parse_feed(data: &[u8]) -> Option<Vec<FeedItem>> {
    let text = String::from_utf8(data.to_vec()).ok()?;
    let mut parser = FeedParserState::default();
    scan_xml(&text, &mut parser)?;
    Some(parser.items)
}

#[derive(Default)]
struct FeedParserState {
    items: Vec<FeedItem>,
    current: Option<FeedItem>,
    buffer: String,
    inside_item: bool,
    pending_atom_link: Option<String>,
}

impl FeedParserState {
    /// Swift didStartElement: buffer resets on every start tag; `<item>` /
    /// `<entry>` open an item; `<link rel="alternate" href>` inside an item
    /// records the Atom alternate href.
    fn start(&mut self, name: &str, attributes: &str) {
        self.buffer.clear();
        if name == "item" || name == "entry" {
            self.inside_item = true;
            self.current = Some(FeedItem::default());
            self.pending_atom_link = None;
        }
        if self.inside_item && name == "link" {
            let rel = attribute_value("rel", attributes)
                .map(|value| value.to_lowercase())
                .unwrap_or_else(|| "alternate".to_string());
            if rel == "alternate" {
                if let Some(href) = attribute_value("href", attributes) {
                    if !href.is_empty() {
                        self.pending_atom_link = Some(href);
                    }
                }
            }
        }
    }

    fn text(&mut self, chunk: &str) {
        self.buffer.push_str(chunk);
    }

    /// Swift didEndElement: the accumulated buffer is consumed for the field
    /// name in question, then cleared for every element.
    fn end(&mut self, name: &str) {
        let text = std::mem::take(&mut self.buffer);
        let text = text.trim().to_string();
        if name == "item" || name == "entry" {
            if let Some(item) = self.current.take() {
                if !item.title.is_empty() || !item.link.is_empty() {
                    self.items.push(item);
                }
            }
            self.inside_item = false;
            self.pending_atom_link = None;
            return;
        }
        if !self.inside_item {
            return;
        }
        let Some(item) = self.current.as_mut() else {
            return;
        };
        match name {
            "title" if item.title.is_empty() => {
                item.title = Self::strip_tags(&text);
            }
            "link" => {
                if item.link.is_empty() {
                    if !text.is_empty() {
                        item.link = text;
                    } else if let Some(href) = self.pending_atom_link.clone() {
                        item.link = href;
                    }
                }
            }
            "id" if item.link.is_empty() && text.to_lowercase().starts_with("http") => {
                item.link = text;
            }
            "pubdate" | "published" | "updated" | "dc:date" if item.published.is_empty() => {
                item.published = text;
            }
            "description" | "summary" | "content" | "content:encoded"
                if item.summary.is_empty() =>
            {
                item.summary = Self::strip_tags(&text);
            }
            _ => {}
        }
    }

    /// Swift FeedXMLParser.stripTags — strip tags then decode the small
    /// entity set.
    fn strip_tags(text: &str) -> String {
        crate::websearch::strip_tags(text)
            .replace("&amp;", "&")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&#39;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&nbsp;", " ")
            .trim()
            .to_string()
    }
}

/// Minimal XML scanner emitting start/text/cdata/end events. Returns None on
/// malformed structure or an undeclared entity (Foundation parity).
fn scan_xml(document: &str, state: &mut FeedParserState) -> Option<()> {
    let bytes = document.as_bytes();
    let mut cursor = 0;
    let mut text_start = 0;
    while cursor < bytes.len() {
        if bytes[cursor] != b'<' {
            cursor += 1;
            continue;
        }
        // Flush the text run before this tag (entity-decoded).
        if cursor > text_start {
            let run = &document[text_start..cursor];
            state.text(&decode_xml_entities(run)?);
        }
        if document[cursor..].starts_with("<![CDATA[") {
            let end = document[cursor..].find("]]>")? + cursor + "]]>".len();
            let content = &document[cursor + "<![CDATA[".len()..end - "]]>".len()];
            state.text(content);
            cursor = end;
            text_start = end;
            continue;
        }
        if document[cursor..].starts_with("<!--") {
            let end = document[cursor..].find("-->")? + cursor + "-->".len();
            cursor = end;
            text_start = end;
            continue;
        }
        if document[cursor..].starts_with("<?") {
            let end = document[cursor..].find("?>")? + cursor + "?>".len();
            cursor = end;
            text_start = end;
            continue;
        }
        if document[cursor..].starts_with("<!") {
            // DOCTYPE and friends: skip to the closing bracket, tolerating
            // an internal subset in [...] like Foundation does.
            let mut index = cursor + 2;
            let mut bracket_depth = 0;
            while index < bytes.len() {
                match bytes[index] {
                    b'[' => bracket_depth += 1,
                    b']' => bracket_depth -= 1,
                    b'>' if bracket_depth <= 0 => break,
                    _ => {}
                }
                index += 1;
            }
            let end = (index + 1).min(bytes.len());
            cursor = end;
            text_start = end;
            continue;
        }
        // Find the tag's closing '>' outside quoted attribute values.
        let mut index = cursor + 1;
        let mut quote: Option<u8> = None;
        while index < bytes.len() {
            match bytes[index] {
                b'"' | b'\'' => {
                    if quote == Some(bytes[index]) {
                        quote = None;
                    } else if quote.is_none() {
                        quote = Some(bytes[index]);
                    }
                }
                b'>' if quote.is_none() => break,
                _ => {}
            }
            index += 1;
        }
        if index >= bytes.len() {
            return None;
        }
        let close = index;
        let inner = &document[cursor + 1..close];
        if let Some(name) = inner.strip_prefix('/') {
            state.end(&name.trim().to_lowercase());
        } else {
            let self_closing = inner.ends_with('/');
            let inner = inner.trim_end_matches('/');
            let (name, attributes) = match inner.find(char::is_whitespace) {
                Some(position) => (&inner[..position], &inner[position..]),
                None => (inner, ""),
            };
            let name = name.to_lowercase();
            let attributes = decode_attribute_entities(attributes)?;
            state.start(&name, &attributes);
            if self_closing {
                state.end(&name);
            }
        }
        cursor = close + 1;
        text_start = cursor;
    }
    if text_start < bytes.len() {
        state.text(&decode_xml_entities(&document[text_start..])?);
    }
    Some(())
}

/// Decode the five predefined XML entities and numeric character references.
/// Undeclared named entities are a parse failure (Foundation XMLParser
/// rejects them without a DTD).
fn decode_xml_entities(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut remainder = text;
    while let Some(position) = remainder.find('&') {
        out.push_str(&remainder[..position]);
        let after = &remainder[position..];
        let semi = after.find(';')?;
        let entity = &after[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => {
                if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                } else if let Some(decimal) = entity.strip_prefix('#') {
                    decimal.parse::<u32>().ok().and_then(char::from_u32)
                } else {
                    None
                }
            }
        };
        out.push(decoded?);
        remainder = &after[semi + 1..];
    }
    out.push_str(remainder);
    Some(out)
}

fn decode_attribute_entities(attributes: &str) -> Option<String> {
    if !attributes.contains('&') {
        return Some(attributes.to_string());
    }
    // Same rules as text runs: only predefined/numeric entities may appear.
    decode_xml_entities(attributes)
}

// ─────────────────────── loopback test support (shared) ────────────────────

/// Minimal real-HTTP mock server for loopback tests. Serves requests from a
/// path-based handler on 127.0.0.1, responding with `Connection: close` so
/// every request is a fresh TCP connection.
#[cfg(test)]
pub(crate) mod tests_support {
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub(crate) struct MockResponse {
        pub status: u16,
        pub headers: Vec<(&'static str, String)>,
        pub body: Vec<u8>,
    }

    impl MockResponse {
        pub(crate) fn html(status: u16, body: String) -> Self {
            Self {
                status,
                headers: vec![("Content-Type", "text/html; charset=utf-8".into())],
                body: body.into_bytes(),
            }
        }

        pub(crate) fn xml(status: u16, body: String) -> Self {
            Self {
                status,
                headers: vec![("Content-Type", "application/rss+xml".into())],
                body: body.into_bytes(),
            }
        }

        pub(crate) fn json(status: u16, body: String) -> Self {
            Self {
                status,
                headers: vec![("Content-Type", "application/json".into())],
                body: body.into_bytes(),
            }
        }

        pub(crate) fn empty(status: u16) -> Self {
            Self {
                status,
                headers: vec![("Content-Type", "text/html".into())],
                body: Vec::new(),
            }
        }
    }

    pub(crate) async fn mock_http_server(
        handler: Arc<dyn Fn(&str) -> MockResponse + Send + Sync>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local address");
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 16_384];
                    let mut read_total = 0;
                    let request;
                    loop {
                        let n = match socket.read(&mut buffer).await {
                            Ok(0) => return,
                            Ok(n) => n,
                            Err(_) => return,
                        };
                        read_total += n;
                        let head = String::from_utf8_lossy(&buffer[..read_total]).to_string();
                        if head.contains("\r\n\r\n") || read_total >= buffer.len() {
                            request = head;
                            break;
                        }
                    }
                    let first_line = request.lines().next().unwrap_or("");
                    let path = first_line.split(' ').nth(1).unwrap_or("/");
                    let response = handler(path);
                    let reason = match response.status {
                        200 => "OK",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        _ => "Status",
                    };
                    let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, reason);
                    for (name, value) in &response.headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
                    head.push_str("Connection: close\r\n\r\n");
                    let mut bytes = head.into_bytes();
                    bytes.extend_from_slice(&response.body);
                    let _ = socket.write_all(&bytes).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), task)
    }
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
    async fn fetch_url_strips_html_decodes_entities_and_flags_consent_walls() {
        let (base, _server) =
            tests_support::mock_http_server(Arc::new(move |path| {
                match path {
                    "/article" => tests_support::MockResponse::html(
                        200,
                        "<html><head><style>.x{color:red}</style><script>alert(1)</script></head>\
<body><h1>Title</h1><p>First &amp; second &mdash; quoted &ldquo;words&rdquo;</p>\
<div><a href='/x'>link</a> &nbsp; tail</div></body></html>"
                            .to_string(),
                    ),
                    "/wall" => tests_support::MockResponse::html(
                        200,
                        "<html><body><p>Consent required. OneTrust banner. Accept all cookies? Manage privacy choices.</p></body></html>".to_string(),
                    ),
                    "/gone" => tests_support::MockResponse::empty(404),
                    "/empty" => tests_support::MockResponse::empty(200),
                    "/big" => {
                        let body = "<p>".to_string() + &"word ".repeat(4000) + "</p>";
                        tests_support::MockResponse::html(200, body)
                    }
                    _ => tests_support::MockResponse::empty(404),
                }
            }))
            .await;
        // Swift errors name `url.host` (never the port or full URL).
        let host = Url::parse(&base).unwrap().host_str().unwrap().to_string();

        // Full document: header + cleaned body with entities decoded, block
        // tags turned into newlines, tags stripped, spaces collapsed.
        let result = fetch_url_document(&format!("{base}/article"), true).await;
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(
            result.output,
            format!(
                "URL: {base}/article\n\nTitle\n\nFirst & second — quoted \u{201c}words\u{201d}\n\nlink tail"
            )
        );

        // Consent wall → the fetch_rss hint is prepended.
        let result = fetch_url_document(&format!("{base}/wall"), true).await;
        assert!(!result.is_error, "{}", result.output);
        assert!(result.output.starts_with(&format!(
            "URL: {base}/wall\n\n[Note: This page returned a cookie/consent wall"
        )));
        assert!(result.output.contains("try `fetch_rss` with the same URL"));

        // HTTP error → "Error: HTTP <code> from <host>." (host, not full URL).
        let result = fetch_url_document(&format!("{base}/gone"), true).await;
        assert!(result.is_error);
        assert_eq!(result.output, format!("Error: HTTP 404 from {host}."));

        // Empty body → honest error naming the host.
        let result = fetch_url_document(&format!("{base}/empty"), true).await;
        assert!(result.is_error);
        assert_eq!(
            result.output,
            format!("Error: empty or non-text response from {host}.")
        );

        // 10K cleaned-text cap with the exact Swift truncation suffix.
        let result = fetch_url_document(&format!("{base}/big"), true).await;
        assert!(!result.is_error);
        assert!(
            result.output.contains("[…truncated, "),
            "output tail: {}",
            result.output
        );
        assert!(result.output.ends_with("more characters in original.]"));

        // Guards: invalid scheme, unparseable URL, blocked host when
        // allow_local is false.
        for invalid in ["ftp://example.com/x", "not a url"] {
            let result = fetch_url_document(invalid, true).await;
            assert!(result.is_error);
            assert_eq!(
                result.output,
                "Error: invalid URL. Must be an absolute http:// or https:// URL."
            );
        }
        let result = fetch_url_document(&format!("{base}/article"), false).await;
        assert!(result.is_error);
        assert_eq!(
            result.output,
            format!(
                "Error: refusing to fetch '{host}' — local or private addresses are blocked for safety."
            )
        );
        assert!(is_blocked_host("localhost"));
        assert!(is_blocked_host("127.0.0.1"));
        assert!(is_blocked_host("10.0.0.5"));
        assert!(is_blocked_host("172.16.1.2"));
        assert!(is_blocked_host("::1"));
        assert!(is_blocked_host("[::1]"));
        assert!(!is_blocked_host("172.32.1.2"));
        assert!(!is_blocked_host("example.com"));
    }

    #[tokio::test]
    async fn fetch_url_tool_denies_github_pr_api_probes() {
        let dir = tempfile::tempdir().unwrap();
        let env = harness(dir.path());
        let cancel = CancellationToken::new();
        let denied = execute_tool(
            "fetch_url",
            r#"{"url":"https://api.github.com/repos/acme/app/pulls/42"}"#,
            &env.runtime,
            &cancel,
        )
        .await;
        assert!(denied.is_error);
        assert!(
            denied
                .content
                .contains("Refused: do not curl or python the GitHub REST API"),
            "content: {}",
            denied.content
        );
        // Non-GitHub URLs (and GitHub pages that are not REST endpoints)
        // are left to the normal fetch path.
        assert!(
            crate::pr_policy::prefer_gh_denial_for_fetch_url("https://example.com/x").is_none()
        );
        assert!(crate::pr_policy::prefer_gh_denial_for_fetch_url(
            "https://github.com/acme/app/pull/42"
        )
        .is_none());
    }

    const RSS_FEED: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<rss version=\"2.0\"><channel><title>Example Feed</title><link>https://example.com/</link>\
<item><title>First &amp; foremost</title><link>https://example.com/one</link>\
<pubDate>Mon, 06 Jan 2025 08:00:00 +0000</pubDate>\
<description><![CDATA[<p>Hello <b>world</b> &amp; friends</p>]]></description></item>\
<item><title>Second item</title><link>https://example.com/two</link>\
<description>A plain summary</description></item>\
<item><title>Third with long summary</title><link>https://example.com/three</link>\
<description>0123456789</description></item>\
</channel></rss>";

    const ATOM_FEED: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<feed xmlns=\"http://www.w3.org/2005/Atom\"><title>Atom Example</title>\
<entry><title>Atom entry title</title>\
<link rel=\"alternate\" href=\"https://example.com/atom-one\"/>\
<published>2025-02-03T10:00:00Z</published>\
<summary>Atom summary text</summary></entry>\
<entry><title>Atom entry two</title>\
<id>https://example.com/atom-two</id><updated>2025-02-04T11:00:00Z</updated>\
<content>Atom content two</content></entry></feed>";

    #[tokio::test]
    async fn fetch_rss_parses_rss_and_atom_and_truncates_summaries() {
        let long_summary = "s".repeat(500);
        let long_feed = RSS_FEED.replace(
            "<description>0123456789</description>",
            &format!("<description>{long_summary}</description>"),
        );
        let (base, _server) = tests_support::mock_http_server(Arc::new(move |path| match path {
            "/feed.xml" => tests_support::MockResponse::xml(200, RSS_FEED.to_string()),
            "/atom.xml" => tests_support::MockResponse::xml(200, ATOM_FEED.to_string()),
            "/long.xml" => tests_support::MockResponse::xml(200, long_feed.clone()),
            _ => tests_support::MockResponse::empty(404),
        }))
        .await;

        // RSS 2.0: verbatim feed URL, items in order, CDATA-stripped summary,
        // empty fields omitted, final trailing newlines trimmed.
        let result = fetch_rss_feed(&format!("{base}/feed.xml"), true).await;
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(
            result.output,
            format!(
                "Feed: {base}/feed.xml\nItems: 3 (showing 3)\n\n\
[1] First & foremost\n    https://example.com/one\n    Mon, 06 Jan 2025 08:00:00 +0000\n    Hello world & friends\n\n\
[2] Second item\n    https://example.com/two\n    A plain summary\n\n\
[3] Third with long summary\n    https://example.com/three\n    0123456789"
            )
        );

        // Long summary → capped at 400 chars + "…". The item is last in the
        // feed, so the render's final trim leaves the ellipsis as the final
        // character (no trailing newline) — same as Swift's
        // trimmingCharacters(in: .whitespacesAndNewlines).
        let result = fetch_rss_feed(&format!("{base}/long.xml"), true).await;
        assert!(!result.is_error, "{}", result.output);
        assert!(result.output.contains(&format!("    {}…", "s".repeat(400))));
        assert!(!result.output.contains(&"s".repeat(401)[..]));

        // Atom: alternate-link entries, id-as-link fallback, published/updated.
        let result = fetch_rss_feed(&format!("{base}/atom.xml"), true).await;
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(
            result.output,
            format!(
                "Feed: {base}/atom.xml\nItems: 2 (showing 2)\n\n\
[1] Atom entry title\n    https://example.com/atom-one\n    2025-02-03T10:00:00Z\n    Atom summary text\n\n\
[2] Atom entry two\n    https://example.com/atom-two\n    2025-02-04T11:00:00Z\n    Atom content two"
            )
        );
    }

    #[tokio::test]
    async fn fetch_rss_auto_discovers_and_reports_missing_feeds() {
        // The feed lives ONLY at /blog/feed, outside the host-root probe
        // space, so the homepage case must fall through the probes to HTML
        // autodiscovery (strategy 3) and the /blog case finds it through
        // the path-based probes (strategy 2).
        let (base, _server) =
            tests_support::mock_http_server(Arc::new(move |path| match path {
                "/" | "/blog" => tests_support::MockResponse::html(
                    200,
                    "<html><head><link rel=\"alternate\" type=\"application/rss+xml\" href=\"/blog/feed\" title=\"Feed\"></head><body>Blog home</body></html>".to_string(),
                ),
                "/blog/feed" => tests_support::MockResponse::xml(200, ATOM_FEED.to_string()),
                _ => tests_support::MockResponse::empty(404),
            }))
            .await;

        // Homepage URL: every candidate probe misses, then <link
        // rel="alternate"> autodiscovery resolves /blog/feed.
        let result = fetch_rss_feed(&format!("{base}/"), true).await;
        assert!(!result.is_error, "{}", result.output);
        assert!(
            result
                .output
                .starts_with(&format!("Feed: {base}/blog/feed\nItems: 2 (showing 2)")),
            "content: {}",
            result.output
        );

        // Path-based candidate probing: /blog probes /blog/feed among the
        // path suffixes and finds the Atom feed before autodiscovery.
        let result = fetch_rss_feed(&format!("{base}/blog"), true).await;
        assert!(!result.is_error, "{}", result.output);
        assert!(
            result
                .output
                .starts_with(&format!("Feed: {base}/blog/feed\nItems: 2 (showing 2)")),
            "content: {}",
            result.output
        );

        // A path that looks like a feed but isn't → the exact short-circuit
        // error, without probing.
        let result = fetch_rss_feed(&format!("{base}/fake.rss"), true).await;
        assert!(result.is_error);
        assert_eq!(
            result.output,
            format!(
                "Error: {base}/fake.rss does not return a valid RSS or Atom feed (got HTTP error, empty body, or unrecognised XML root). The path looks like a feed but didn't parse as one."
            )
        );

        // Nothing anywhere → the honest "no feed" error with the attempt
        // count: verbatim + 12 host-root candidates + 12 path-based
        // candidates for the non-empty "nowhere" path; the 404 homepage
        // gives autodiscovery nothing.
        let (dead, _dead_server) =
            tests_support::mock_http_server(Arc::new(|_| tests_support::MockResponse::empty(404)))
                .await;
        let result = fetch_rss_feed(&format!("{dead}/nowhere"), true).await;
        assert!(result.is_error, "{}", result.output);
        assert_eq!(
            result.output,
            format!(
                "Error: no RSS or Atom feed found for {dead}/nowhere. Tried 25 candidate URL(s) including common feed paths and HTML <link rel=\"alternate\"> autodiscovery. The site may not publish a feed."
            )
        );
        // An empty path (bare homepage) skips the path-based suffixes.
        let result = fetch_rss_feed(&dead, true).await;
        assert!(result.is_error, "{}", result.output);
        assert!(
            result.output.contains("Tried 13 candidate URL(s)"),
            "{}",
            result.output
        );
    }

    #[test]
    fn feed_parser_rejects_undeclared_entities_like_foundation() {
        // &nbsp; is invalid bare XML — Foundation XMLParser fails the whole
        // document, so the feed is treated as "not a feed" here too.
        let bad =
            b"<rss version=\"2.0\"><channel><item><title>a &nbsp; b</title></item></channel></rss>";
        assert!(parse_feed(bad).is_none());
        // Numeric character references and predefined entities decode.
        let good =
            b"<rss version=\"2.0\"><channel><item><title>a &#39; b</title></item></channel></rss>";
        let items = parse_feed(good).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "a ' b");
    }
}
