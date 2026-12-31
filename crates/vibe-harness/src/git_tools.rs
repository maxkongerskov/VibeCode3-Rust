//! Git commit and pull-request tools.
//!
//! Port of AgentCore's `GitTools.swift` (`GitCommitTool`, `CreatePullRequestTool`
//! and the shared `GitWorkflow` helpers): stage-all policy, secret-ish path
//! refusal, honest errors when git/gh/remote are missing, and receipt-style
//! result text. `git` is driven through argv calls with the working directory
//! pinned to the session workspace (worktree when isolation is on), exactly
//! like the existing `git_status` / `git_diff` tools.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::Value;
use tokio::process::Command;

use crate::tools::{
    arg_bool, arg_opt_str, arg_string_array, run_bounded, ToolOutcome, ToolRuntime,
};

// ─────────────────────────── git workflow core ─────────────────────────────

/// Mirrors `GitWorkflow.Result`: message + optional detail, rendered as
/// `message\ndetail` the way the Swift tools display it.
struct WorkflowResult {
    success: bool,
    message: String,
    detail: Option<String>,
}

impl WorkflowResult {
    fn fail(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            detail: None,
        }
    }

    fn display(&self) -> String {
        match self.detail.as_deref().filter(|detail| !detail.is_empty()) {
            Some(detail) => format!("{}\n{}", self.message, detail),
            None => self.message.clone(),
        }
    }

    fn into_outcome(self) -> ToolOutcome {
        let is_error = !self.success;
        ToolOutcome {
            content: self.display(),
            is_error,
            ..ToolOutcome::default()
        }
    }
}

fn combined_output(stdout: &str, stderr: &str) -> String {
    format!("{stdout}{stderr}").trim().to_string()
}

/// Run `git` in `cwd`, bounded by a hard timeout, returning exit code, stdout
/// and stderr. Spawn failures surface as exit 127 with the error in stderr.
async fn run_git(cwd: &Path, args: &[&str], timeout_secs: u64) -> (i32, String, String) {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let bounded = run_bounded(command, timeout_secs, None).await;
    (bounded.exit_code, bounded.stdout, bounded.stderr)
}

fn git_fail(label: &str, exit_code: i32, stdout: &str, stderr: &str, cwd: &Path) -> WorkflowResult {
    let err = combined_output(stdout, stderr);
    WorkflowResult {
        success: false,
        message: if err.is_empty() {
            format!("{label} failed (exit {exit_code}) in {}", cwd.display())
        } else {
            format!("{label} failed (exit {exit_code})")
        },
        detail: if err.is_empty() { None } else { Some(err) },
    }
}

/// Path fragments that should not be bulk-staged via `git add -A`.
pub(crate) const SECRET_PATH_PATTERNS: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    ".env.development",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    ".pem",
    ".p12",
    ".pfx",
    ".key",
    "credentials.json",
    "service-account",
    "secrets.json",
    "auth.json",
    ".npmrc",
    ".pypirc",
    "google-services.json",
    "GoogleService-Info.plist",
    "keystore",
    ".jks",
    "private_key",
    "secret_key",
];

/// True when a path string looks like secret material. Port of
/// `GitWorkflow.pathLooksSecret`.
pub(crate) fn path_looks_secret(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let full_lower = path.to_ascii_lowercase();
    for pattern in SECRET_PATH_PATTERNS {
        let p = (*pattern).to_ascii_lowercase();
        if base == p
            || base.ends_with(&p)
            || full_lower.contains(&format!("/{p}"))
            || full_lower.ends_with(&p)
            || full_lower.contains(&format!("{p}."))
        {
            return true;
        }
    }
    false
}

/// Parse `git status --porcelain` paths and return those matching secret
/// patterns. Rename/copy lines check **both** origin and destination.
pub(crate) fn secret_paths_in_porcelain(porcelain: &str) -> Vec<String> {
    let mut hits: Vec<String> = Vec::new();
    for raw in porcelain.lines() {
        if raw.chars().count() < 4 {
            continue;
        }
        // Format: XY path  or  XY origin -> path
        let path = raw[3..].trim();
        let candidates: Vec<String> = if let Some((origin, dest)) = path.split_once(" -> ") {
            vec![origin.trim().to_string(), dest.trim().to_string()]
        } else {
            vec![path.to_string()]
        };
        for candidate in candidates {
            let mut c = candidate.as_str();
            if c.starts_with('"') && c.ends_with('"') && c.len() >= 2 {
                c = &c[1..c.len() - 1];
            }
            if path_looks_secret(c) && !hits.iter().any(|hit| hit == c) {
                hits.push(c.to_string());
            }
        }
    }
    hits
}

/// Commit staged (or stage-all) changes with `message`. Does not push.
/// Refuses empty messages, clean trees and secret-ish paths; honest errors if
/// not a git repo or nothing to commit. Port of `GitWorkflow.commit`.
async fn git_commit_flow(
    message: &str,
    cwd: &Path,
    stage_all: bool,
    paths: &[String],
) -> WorkflowResult {
    let msg = message.trim();
    if msg.is_empty() {
        return WorkflowResult::fail("Commit message is empty. Provide a non-empty message.");
    }

    let status = run_git(cwd, &["status", "--porcelain"], 15).await;
    if status.0 != 0 {
        return git_fail("git status", status.0, &status.1, &status.2, cwd);
    }
    let porcelain = status.1.trim();
    if stage_all && porcelain.is_empty() {
        return WorkflowResult::fail("Nothing to commit (working tree clean).");
    }
    // Always refuse secret-ish paths (stage-all, explicit paths, or already
    // staged).
    let mut blocked = secret_paths_in_porcelain(porcelain);
    for path in paths {
        if path_looks_secret(path) && !blocked.iter().any(|hit| hit == path) {
            blocked.push(path.clone());
        }
    }
    if !blocked.is_empty() {
        return WorkflowResult {
            success: false,
            message: format!(
                "Refusing commit: secret-ish paths present ({}). Remove secrets from the index/working tree before committing.",
                blocked.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
            ),
            detail: Some(blocked.join("\n")),
        };
    }

    if stage_all {
        // Stage-all is confined to the session workspace via an explicit
        // pathspec (`-- .`): a workspace that is a subdirectory of a larger
        // repository never bulk-stages the outer checkout. Identical to the
        // Swift tool's plain `git add -A` when the workspace is the
        // repository root, which is the normal case.
        let add = run_git(cwd, &["add", "-A", "--", "."], 30).await;
        if add.0 != 0 {
            return git_fail("git add -A", add.0, &add.1, &add.2, cwd);
        }
    } else if !paths.is_empty() {
        let mut args: Vec<&str> = vec!["add", "--"];
        args.extend(paths.iter().map(String::as_str));
        let add = run_git(cwd, &args, 30).await;
        if add.0 != 0 {
            return git_fail("git add", add.0, &add.1, &add.2, cwd);
        }
    }

    // Message is a single argv element; no shell interpolation.
    let commit = run_git(cwd, &["commit", "-m", msg], 60).await;
    if commit.0 != 0 {
        let combined = combined_output(&commit.1, &commit.2);
        if combined.to_ascii_lowercase().contains("nothing to commit") {
            return WorkflowResult::fail("Nothing to commit (no staged changes).");
        }
        return git_fail("git commit", commit.0, &commit.1, &commit.2, cwd);
    }

    let sha = run_git(cwd, &["rev-parse", "--short", "HEAD"], 10).await;
    let short = sha.1.trim();
    let out = commit.1.trim();
    WorkflowResult {
        success: true,
        message: if short.is_empty() {
            "Committed.".to_string()
        } else {
            format!("Committed {short}.")
        },
        detail: Some(if out.is_empty() {
            msg.to_string()
        } else {
            out.to_string()
        }),
    }
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// Absolute path to `gh` if available, mirroring `GitWorkflow.resolveGH`.
fn resolve_gh() -> Option<PathBuf> {
    if let Ok(which) = std::process::Command::new("/usr/bin/env")
        .args(["which", "gh"])
        .output()
    {
        if which.status.success() {
            let p = String::from_utf8_lossy(&which.stdout).trim().to_string();
            if !p.is_empty() && is_executable(Path::new(&p)) {
                return Some(PathBuf::from(p));
            }
        }
    }
    // Common install locations on macOS.
    for candidate in ["/opt/homebrew/bin/gh", "/usr/local/bin/gh"] {
        let path = Path::new(candidate);
        if is_executable(path) {
            return Some(path.to_path_buf());
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let path = PathBuf::from(home).join(".local/bin/gh");
        if is_executable(&path) {
            return Some(path);
        }
    }
    None
}

/// Push the current branch to its upstream remote when configured; uses
/// `git push -u <remote> HEAD` when no upstream is set. Port of
/// `GitWorkflow.pushCurrentBranch`.
async fn push_current_branch(cwd: &Path) -> WorkflowResult {
    let upstream = run_git(
        cwd,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        10,
    )
    .await;
    let has_upstream = upstream.0 == 0 && !upstream.1.trim().is_empty();

    let args: Vec<String> = if has_upstream {
        vec!["push".to_string()]
    } else {
        // Prefer origin when present; otherwise the first remote name.
        let remotes = run_git(cwd, &["remote"], 10).await;
        let names: Vec<String> = remotes
            .1
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        let Some(remote_name) = names
            .iter()
            .find(|name| *name == "origin")
            .or_else(|| names.first())
        else {
            return WorkflowResult::fail("No git remote configured.");
        };
        vec![
            "push".to_string(),
            "-u".to_string(),
            remote_name.clone(),
            "HEAD".to_string(),
        ]
    };
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = run_git(cwd, &arg_refs, 120).await;
    if result.0 != 0 {
        let err = combined_output(&result.1, &result.2);
        return WorkflowResult {
            success: false,
            message: format!("git {} failed (exit {}).", args.join(" "), result.0),
            detail: if err.is_empty() { None } else { Some(err) },
        };
    }
    let out = combined_output(&result.1, &result.2);
    WorkflowResult {
        success: true,
        message: "Pushed current branch.".to_string(),
        detail: Some(if out.is_empty() {
            format!("git {}", args.join(" "))
        } else {
            out
        }),
    }
}

/// Open a pull request via the GitHub CLI (`gh`). Honest errors if gh or the
/// remote are missing. When `push_if_remote` is true and a remote exists,
/// pushes the current branch before `gh pr create`. Default is **false** —
/// never push to the user's remote unless asked. Port of
/// `GitWorkflow.createPullRequest`.
async fn create_pull_request_flow(
    title: &str,
    body: Option<&str>,
    base: Option<&str>,
    head: Option<&str>,
    draft: bool,
    push_if_remote: bool,
    cwd: &Path,
) -> WorkflowResult {
    let t = title.trim();
    if t.is_empty() {
        return WorkflowResult::fail("PR title is empty.");
    }

    // Verify git repo.
    let rev = run_git(cwd, &["rev-parse", "--is-inside-work-tree"], 10).await;
    if rev.0 != 0 {
        return WorkflowResult::fail(format!("Not a git repository: {}", cwd.display()));
    }

    let Some(gh_path) = resolve_gh() else {
        return WorkflowResult::fail(
            "GitHub CLI (`gh`) not found on PATH. Install: https://cli.github.com/ — then `gh auth login`.",
        );
    };

    // Remote check (honest if missing).
    let remote = run_git(cwd, &["remote"], 10).await;
    if remote.0 != 0 || remote.1.trim().is_empty() {
        return WorkflowResult::fail(
            "No git remote configured. Add a remote (e.g. `git remote add origin <url>`) before opening a PR.",
        );
    }

    let mut push_note: Option<String> = None;
    if push_if_remote {
        let push_result = push_current_branch(cwd).await;
        if !push_result.success {
            return WorkflowResult {
                success: false,
                message: format!("git push failed before opening PR: {}", push_result.message),
                detail: push_result.detail,
            };
        }
        push_note = push_result.detail;
    }

    let mut args: Vec<String> = vec![
        "pr".into(),
        "create".into(),
        "--title".into(),
        t.to_string(),
    ];
    let b = body.unwrap_or("").trim();
    args.push("--body".into());
    args.push(if b.is_empty() {
        t.to_string()
    } else {
        b.to_string()
    });
    if let Some(base) = base.filter(|base| !base.is_empty()) {
        args.push("--base".into());
        args.push(base.to_string());
    }
    if let Some(head) = head.filter(|head| !head.is_empty()) {
        args.push("--head".into());
        args.push(head.to_string());
    }
    if draft {
        args.push("--draft".into());
    }

    let mut command = Command::new(&gh_path);
    command
        .args(&args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let bounded = run_bounded(command, 120, None).await;
    if bounded.exit_code != 0 {
        let err = combined_output(&bounded.stdout, &bounded.stderr);
        let mut message = format!("gh pr create failed (exit {}).", bounded.exit_code);
        let lower = err.to_ascii_lowercase();
        if lower.contains("not logged") || lower.contains("auth") || lower.contains("401") {
            message.push_str(" Try `gh auth login`.");
        } else if lower.contains("no remote") || lower.contains("could not resolve") {
            message.push_str(" Check remote and branch upstream.");
        }
        return WorkflowResult {
            success: false,
            message,
            detail: if err.is_empty() { None } else { Some(err) },
        };
    }
    let out = combined_output(&bounded.stdout, &bounded.stderr);
    let mut detail_parts: Vec<String> = Vec::new();
    if let Some(note) = push_note.as_deref().filter(|note| !note.is_empty()) {
        detail_parts.push(note.to_string());
    }
    if !out.is_empty() {
        detail_parts.push(out);
    }
    WorkflowResult {
        success: true,
        message: "Pull request created.".to_string(),
        detail: if detail_parts.is_empty() {
            None
        } else {
            Some(detail_parts.join("\n"))
        },
    }
}

// ──────────────────────────── tool wrappers ────────────────────────────────

/// When worktree isolation is active, refuse to run git writes against the
/// main tree. Port of `GitCommitTool.refuseMainCheckoutIfWorktreeActive`: the
/// engine pins `workspace` to the worktree whenever `main_checkout` is
/// present, so the only way this fires is a runtime whose workspace resolves
/// to the main checkout while a distinct worktree context exists.
fn refuse_main_checkout_if_worktree_active(runtime: &ToolRuntime) -> Option<ToolOutcome> {
    let main = runtime.main_checkout.as_ref()?;
    let canonical = |path: &Path| {
        std::fs::canonicalize(path).unwrap_or_else(|_| crate::permissions::lexical_normalize(path))
    };
    let main_n = canonical(main);
    let workspace_n = canonical(&runtime.workspace);
    let worktree_active = main_n != workspace_n;
    let cwd_is_main = workspace_n == main_n;
    if worktree_active && cwd_is_main {
        return Some(ToolOutcome::error(format!(
            "Refused: worktree mode is on. git writes run in the worktree ({}), not the main checkout ({}). Disable worktree mode to edit main.",
            runtime.workspace.display(),
            main.display()
        )));
    }
    None
}

/// `git_commit`: create a git commit in the project/worktree with the given
/// message. By default stages all changes, then commits. Does not push.
pub(crate) async fn tool_git_commit(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let message = arg_opt_str(args, "message")
        .unwrap_or("")
        .trim()
        .to_string();
    let stage_all = arg_bool(args, "stage_all", true);
    let paths = arg_string_array(args, "paths");
    if let Some(denied) = refuse_main_checkout_if_worktree_active(runtime) {
        return denied;
    }
    git_commit_flow(&message, &runtime.workspace, stage_all, &paths)
        .await
        .into_outcome()
}

/// `create_pull_request`: open a GitHub pull request using the `gh` CLI for
/// the current project/worktree. Honest errors when gh or a remote are
/// missing; never pushes unless asked.
pub(crate) async fn tool_create_pull_request(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let title = arg_opt_str(args, "title").unwrap_or("").trim().to_string();
    let body = arg_opt_str(args, "body").map(str::to_string);
    let base = arg_opt_str(args, "base").map(str::to_string);
    let head = arg_opt_str(args, "head").map(str::to_string);
    let draft = arg_bool(args, "draft", false);
    let push = arg_bool(args, "push", false);
    if let Some(denied) = refuse_main_checkout_if_worktree_active(runtime) {
        return denied;
    }
    create_pull_request_flow(
        &title,
        body.as_deref(),
        base.as_deref(),
        head.as_deref(),
        draft,
        push,
        &runtime.workspace,
    )
    .await
    .into_outcome()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_support::{git_test_repo, harness};
    use serde_json::json;

    fn short_sha(root: &Path) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--short", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[tokio::test]
    async fn git_commit_stages_commits_and_refuses_clean_tree() {
        let repo = git_test_repo();
        let root = repo.path();
        std::fs::write(root.join("hello.txt"), "hi there\n").unwrap();

        let env = harness(root);
        let outcome = tool_git_commit(&env.runtime, &json!({"message": "Add hello"})).await;
        assert!(!outcome.is_error, "content: {}", outcome.content);
        // Receipt-style result text mirrors Swift: "Committed <short-sha>."
        let sha = short_sha(root);
        assert!(
            outcome.content.starts_with(&format!("Committed {sha}.")),
            "content: {}",
            outcome.content
        );
        assert!(outcome.content.contains("Add hello"));

        // The commit is real: subject matches, file is tracked.
        let log = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["log", "-1", "--pretty=%s"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "Add hello");
        let ls = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["ls-files"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&ls.stdout).contains("hello.txt"));

        // Clean tree now → honest refusal, nothing new committed.
        let clean = tool_git_commit(&env.runtime, &json!({"message": "nothing new"})).await;
        assert!(clean.is_error);
        assert_eq!(
            clean.content.trim(),
            "Nothing to commit (working tree clean)."
        );
        assert_eq!(
            String::from_utf8_lossy(
                &std::process::Command::new("git")
                    .arg("-C")
                    .arg(root)
                    .args(["rev-list", "--count", "HEAD"])
                    .output()
                    .unwrap()
                    .stdout
            )
            .trim(),
            "1"
        );
    }

    #[tokio::test]
    async fn git_commit_paths_mode_stages_only_requested_files() {
        let repo = git_test_repo();
        let root = repo.path();
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        std::fs::write(root.join("b.txt"), "b\n").unwrap();

        let env = harness(root);
        let outcome = tool_git_commit(
            &env.runtime,
            &json!({"message": "Only a", "stage_all": false, "paths": ["a.txt"]}),
        )
        .await;
        assert!(!outcome.is_error, "content: {}", outcome.content);
        let ls = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["ls-files"])
            .output()
            .unwrap();
        let tracked = String::from_utf8_lossy(&ls.stdout).to_string();
        assert!(tracked.contains("a.txt"));
        assert!(
            !tracked.contains("b.txt"),
            "b.txt must stay untracked: {tracked}"
        );
    }

    #[tokio::test]
    async fn git_commit_refuses_empty_message_and_secret_paths() {
        let repo = git_test_repo();
        let root = repo.path();
        let env = harness(root);

        // Empty message → honest refusal, nothing committed.
        let empty = tool_git_commit(&env.runtime, &json!({"message": "   "})).await;
        assert!(empty.is_error);
        assert_eq!(
            empty.content.trim(),
            "Commit message is empty. Provide a non-empty message."
        );

        // Secret-ish path present → refused before staging.
        std::fs::write(root.join(".env"), "TOKEN=supersecret\n").unwrap();
        let secret = tool_git_commit(&env.runtime, &json!({"message": "leak it"})).await;
        assert!(secret.is_error);
        assert!(
            secret
                .content
                .contains("Refusing commit: secret-ish paths present"),
            "content: {}",
            secret.content
        );
        assert!(secret.content.contains(".env"));
        // Nothing was committed or staged.
        let log = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["log", "--oneline"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "");
        let staged = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["diff", "--cached", "--name-only"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&staged.stdout).trim(), "");
    }

    #[test]
    fn secret_path_detection_mirrors_swift_patterns() {
        assert!(path_looks_secret(".env"));
        assert!(path_looks_secret("config/.env.local"));
        assert!(path_looks_secret("/home/me/.ssh/id_ed25519"));
        assert!(path_looks_secret("certs/server.pem"));
        assert!(path_looks_secret("secrets.json"));
        assert!(!path_looks_secret("src/main.rs"));
        assert!(!path_looks_secret("README.md"));

        let porcelain = " M src/app.ts\nA  .env\nR  old_key.pem -> rotated_key.pem\n?? notes.txt\n";
        let hits = secret_paths_in_porcelain(porcelain);
        assert!(hits.contains(&".env".to_string()));
        assert!(hits.contains(&"old_key.pem".to_string()));
        assert!(hits.contains(&"rotated_key.pem".to_string()));
        assert!(!hits.iter().any(|hit| hit == "src/app.ts"));
    }

    #[tokio::test]
    async fn create_pull_request_fails_honestly_before_touching_gh() {
        // Empty title.
        let plain = tempfile::tempdir().unwrap();
        let env = harness(plain.path());
        let empty = tool_create_pull_request(&env.runtime, &json!({"title": "  "})).await;
        assert!(empty.is_error);
        assert_eq!(empty.content.trim(), "PR title is empty.");

        // Not a git repository.
        let titled = tool_create_pull_request(&env.runtime, &json!({"title": "Fix thing"})).await;
        assert!(titled.is_error);
        assert!(titled.content.starts_with("Not a git repository:"));

        // Git repo without a remote → honest error naming the missing remote.
        // (Never proceeds to `gh pr create` from a test.)
        let repo = git_test_repo();
        let env = harness(repo.path());
        let no_remote =
            tool_create_pull_request(&env.runtime, &json!({"title": "Fix thing"})).await;
        assert!(no_remote.is_error);
        assert_eq!(
            no_remote.content.trim(),
            "No git remote configured. Add a remote (e.g. `git remote add origin <url>`) before opening a PR."
        );
    }
}
