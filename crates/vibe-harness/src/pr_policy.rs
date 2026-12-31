//! GitHub PR status policy.
//!
//! Port of AgentCore's `GitHubPRStatusPolicy.swift`. Harness-speed cut: models
//! waste turns on web_search + curl/python against api.github.com, then
//! misread compare as unmerged. Prefer `gh`, and when merged=true / MERGED,
//! say so in one line so the loop stops.

/// Refusal text for curl/python probes of the GitHub REST API for PR or
/// compare status; steers the model to `gh` instead.
pub(crate) const PREFER_GH_MESSAGE: &str =
    "Refused: do not curl or python the GitHub REST API for pull-request or compare status. \
Use `gh pr view <N> --json state,mergedAt,title,url` or \
`gh api repos/<owner>/<repo>/pulls/<N>`. \
If the result has merged=true or state MERGED, stop — do not probe compare or search again.";

/// One-line terminal banner prepended to results that already prove the PR is
/// merged, so the agent stops probing and answers.
pub(crate) const MERGED_BANNER: &str =
    "PR_STATUS: MERGED (merged=true). This pull request is already merged. \
Do not call compare, curl, python, or web_search again — answer from this result.";

/// Curl/python hitting api.github.com for PR/compare → fail closed with gh
/// guidance. Leaves non-GitHub curl and `gh` itself alone.
pub(crate) fn prefer_gh_denial_for_shell_command(command: &str) -> Option<&'static str> {
    let c = command.to_ascii_lowercase();
    if is_gh_client(&c) {
        return None;
    }
    if !hits_github_api(&c) {
        return None;
    }
    if !is_curl_or_python(&c) {
        return None;
    }
    if !is_pr_or_compare_path(&c) {
        return None;
    }
    Some(PREFER_GH_MESSAGE)
}

/// fetch_url of the REST PR/compare endpoints — same guidance (Swift
/// `GitHubPRStatusPolicy.preferGhDenial(forFetchURL:)`).
pub(crate) fn prefer_gh_denial_for_fetch_url(url: &str) -> Option<&'static str> {
    let u = url.to_ascii_lowercase();
    if !hits_github_api(&u) {
        return None;
    }
    if !is_pr_or_compare_path(&u) {
        return None;
    }
    Some(PREFER_GH_MESSAGE)
}

/// True when a shell command's output should be scanned for merged-ness and
/// decorated: `gh` clients, api.github.com hits, or any github.com mention.
pub(crate) fn should_annotate_shell_command(command: &str) -> bool {
    let c = command.to_ascii_lowercase();
    is_gh_client(&c) || hits_github_api(&c) || c.contains("github.com")
}

/// Prepend the merged banner when the content proves the PR is merged. No-op
/// otherwise; never double-decorates an already-bannered result.
pub(crate) fn decorate_if_merged(content: &str) -> String {
    if !looks_merged(content) {
        return content.to_string();
    }
    if content.starts_with("PR_STATUS: MERGED") {
        return content.to_string();
    }
    format!("{MERGED_BANNER}\n\n{content}")
}

/// Heuristics for "this tool output proves the PR is merged".
pub(crate) fn looks_merged(content: &str) -> bool {
    if regex::Regex::new(r#"(?i)["']?merged["']?\s*[:=]\s*true"#)
        .map(|re| re.is_match(content))
        .unwrap_or(false)
    {
        return true;
    }
    // Deliberately case-sensitive, mirroring the Swift `NSRegularExpression`
    // call without the case-insensitive option.
    if regex::Regex::new(r"\bMERGED\b")
        .map(|re| re.is_match(content))
        .unwrap_or(false)
    {
        return true;
    }
    if regex::Regex::new(r#"(?i)"mergedAt"\s*:\s*"20"#)
        .map(|re| re.is_match(content))
        .unwrap_or(false)
    {
        return true;
    }
    false
}

fn is_gh_client(c: &str) -> bool {
    let t = c.trim();
    if t == "gh" || t.starts_with("gh ") {
        return true;
    }
    if t.starts_with("/usr/bin/gh ") || t.starts_with("/opt/homebrew/bin/gh ") {
        return true;
    }
    if c.contains(" gh pr ") || c.contains(" gh api ") {
        return true;
    }
    false
}

fn hits_github_api(c: &str) -> bool {
    c.contains("api.github.com")
}

fn is_curl_or_python(c: &str) -> bool {
    c.contains("curl")
        || c.contains("python")
        || c.contains("urllib")
        || c.contains("http.client")
        || c.contains("requests.")
        || c.contains("import requests")
}

fn is_pr_or_compare_path(c: &str) -> bool {
    c.contains("/pulls")
        || c.contains("/pull/")
        || c.contains("/compare")
        || c.contains("pullrequest")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefer_gh_denial_triggers_on_curl_and_python_pr_probes() {
        // The classic model time-waster: curl the REST API for PR status.
        let curl = prefer_gh_denial_for_shell_command(
            "curl -s https://api.github.com/repos/acme/app/pulls/42",
        );
        assert_eq!(curl, Some(PREFER_GH_MESSAGE));

        // Python probing compare status is refused the same way.
        let python = prefer_gh_denial_for_shell_command(
            "python3 -c 'import requests; print(requests.get(\"https://api.github.com/repos/acme/app/compare/main...feat\"))'",
        );
        assert_eq!(python, Some(PREFER_GH_MESSAGE));
        assert!(PREFER_GH_MESSAGE.contains("gh pr view"));

        // urllib variant.
        let urllib = prefer_gh_denial_for_shell_command(
            "python -c 'import urllib.request; urllib.request.urlopen(\"https://api.github.com/repos/acme/app/pulls/9\")'",
        );
        assert!(urllib.is_some());
    }

    #[test]
    fn prefer_gh_denial_leaves_gh_and_unrelated_commands_alone() {
        // `gh` itself is the blessed path — never denied.
        assert_eq!(
            prefer_gh_denial_for_shell_command("gh pr view 42 --json state,mergedAt,title,url"),
            None
        );
        assert_eq!(
            prefer_gh_denial_for_shell_command("gh api repos/acme/app/pulls/42"),
            None
        );
        assert_eq!(
            prefer_gh_denial_for_shell_command("/opt/homebrew/bin/gh pr status"),
            None
        );
        assert_eq!(
            prefer_gh_denial_for_shell_command("git status && gh pr checks"),
            None
        );

        // Non-GitHub curl, api.github.com without a PR/compare path, and
        // plain git against github.com remotes are all left alone.
        assert_eq!(
            prefer_gh_denial_for_shell_command("curl https://example.com/api/pulls"),
            None
        );
        assert_eq!(
            prefer_gh_denial_for_shell_command("curl https://api.github.com/repos/acme/app"),
            None
        );
        assert_eq!(
            prefer_gh_denial_for_shell_command("git ls-remote https://github.com/acme/app.git"),
            None
        );
    }

    #[test]
    fn decorate_if_merged_is_a_noop_until_the_result_proves_merge() {
        let plain = "$ gh pr view 42\n[exit 0]\n{\"state\": \"OPEN\", \"merged\": false}";
        assert!(!looks_merged(plain));
        assert_eq!(decorate_if_merged(plain), plain);

        // merged=true JSON → banner prepended, content preserved.
        let merged_json = "$ gh pr view 42\n[exit 0]\n{\"merged\": true, \"state\": \"MERGED\"}";
        let decorated = decorate_if_merged(merged_json);
        assert!(decorated.starts_with("PR_STATUS: MERGED"));
        assert!(decorated.contains(merged_json));
        assert!(looks_merged(&decorated));

        // Already decorated → no double banner.
        assert_eq!(decorate_if_merged(&decorated), decorated);

        // mergedAt with a 20xx timestamp is treated as merged.
        assert!(looks_merged("{\"mergedAt\": \"2026-01-15T10:00:00Z\"}"));
    }
}
