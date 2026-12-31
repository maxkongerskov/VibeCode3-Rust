//! Git worktrees, ported from `src/modules/projects/worktree.ts`.
//!
//! Every git command is an argv invocation (no shell interpolation) with
//! `GIT_TERMINAL_PROMPT=0`. Paths handed to git for worktrees are checked to
//! live under the store's worktrees root, and engine metadata under
//! `.vibecoder` is excluded from review/merge pathspecs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use uuid::Uuid;

const BRANCH_PREFIX: &str = "vibecode3/";
/// Worktrees created by VibeCode2 keep this branch prefix; they remain valid
/// review/merge/discard targets until they are settled.
const LEGACY_BRANCH_PREFIX: &str = "vibecode2/";
const SIDECAR_STATE_PATHSPEC: &str = ":(exclude,top).vibecoder";
const SIDECAR_STATE_DIR: &str = ".vibecoder";
const MAX_DIFF_CHARS: usize = 300_000;
const SHARED_DEPENDENCY_DIRS: [&str; 3] = ["node_modules", ".venv", "venv"];
const USER_CHANGES: [&str; 3] = ["--", ".", SIDECAR_STATE_PATHSPEC];

#[derive(Debug, Clone)]
struct GitResult {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn run_git(cwd: &Path, args: &[&str], env: &[(&str, String)]) -> GitResult {
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd).args(args);
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_MERGE_AUTOEDIT", "no");
    for (key, value) in env {
        command.env(key, value);
    }
    match command.output() {
        Ok(output) => GitResult {
            ok: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        },
        Err(error) => GitResult {
            ok: false,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

fn detail(result: &GitResult) -> String {
    let source = if !result.stderr.trim().is_empty() {
        &result.stderr
    } else {
        &result.stdout
    };
    source
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("git failed")
        .trim()
        .chars()
        .take(240)
        .collect()
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn is_inside(parent: &Path, child: &Path) -> bool {
    let parent = lexical(&absolute(parent));
    let child = lexical(&absolute(child));
    if child == parent {
        return false;
    }
    child.starts_with(&parent)
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

pub fn worktree_slug(session_id: &str) -> String {
    let slug: String = session_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_start_matches('-');
    if slug.is_empty() {
        "session".to_string()
    } else {
        slug.chars().take(100).collect()
    }
}

pub fn worktree_branch(session_id: &str) -> String {
    format!("{BRANCH_PREFIX}{}", worktree_slug(session_id))
}

pub fn worktree_dir(worktrees_root: &Path, project_id: &str, session_id: &str) -> PathBuf {
    worktrees_root.join(project_id).join(session_id)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInspection {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub git_root: Option<String>,
    pub branch: Option<String>,
}

pub fn inspect_project(root: &Path) -> ProjectInspection {
    let metadata = match fs::metadata(root) {
        Ok(metadata) => metadata,
        Err(_) => {
            return ProjectInspection {
                ok: false,
                error: Some("That folder does not exist.".into()),
                git_root: None,
                branch: None,
            }
        }
    };
    if !metadata.is_dir() {
        return ProjectInspection {
            ok: false,
            error: Some("That path is not a folder.".into()),
            git_root: None,
            branch: None,
        };
    }
    let top = run_git(root, &["rev-parse", "--show-toplevel"], &[]);
    if !top.ok {
        return ProjectInspection {
            ok: true,
            error: None,
            git_root: None,
            branch: None,
        };
    }
    let git_root = top.stdout.trim().to_string();
    if git_root.is_empty() {
        return ProjectInspection {
            ok: true,
            error: None,
            git_root: None,
            branch: None,
        };
    }
    let head = run_git(root, &["rev-parse", "--abbrev-ref", "HEAD"], &[]);
    let raw = if head.ok { head.stdout.trim() } else { "" };
    let branch = if !raw.is_empty() && raw != "HEAD" {
        Some(raw.to_string())
    } else {
        None
    };
    ProjectInspection {
        ok: true,
        error: None,
        git_root: Some(git_root),
        branch,
    }
}

/// Link gitignored dependency directories that the main checkout already owns.
/// Never fails worktree creation because a link could not be made.
pub fn prepare_worktree_dependencies(main_checkout: &Path, dir: &Path) -> Vec<String> {
    let main = absolute(main_checkout);
    let target_root = absolute(dir);
    if main == target_root || !target_root.exists() {
        return Vec::new();
    }
    let mut linked = Vec::new();
    for name in SHARED_DEPENDENCY_DIRS {
        let source = main.join(name);
        let target = target_root.join(name);
        if target.exists() || fs::symlink_metadata(&target).is_ok() || !source.exists() {
            continue;
        }
        let Ok(metadata) = fs::metadata(&source) else { continue };
        if !metadata.is_dir() {
            continue;
        }
        let ignored = run_git(&target_root, &["check-ignore", "-q", &format!("{name}/")], &[]);
        if !ignored.ok {
            continue;
        }
        #[cfg(unix)]
        {
            if std::os::unix::fs::symlink(&source, &target).is_err() {
                continue;
            }
        }
        #[cfg(not(unix))]
        {
            continue;
        }
        // A directory pattern like `node_modules/` does not match a symlink; tell
        // this worktree's local exclude file so the link never enters review/diff.
        let exclude = run_git(&target_root, &["rev-parse", "--git-path", "info/exclude"], &[]);
        if exclude.ok {
            let raw = exclude.stdout.trim();
            let exclude_file = if Path::new(raw).is_absolute() {
                PathBuf::from(raw)
            } else {
                target_root.join(raw)
            };
            let existing = fs::read_to_string(&exclude_file).unwrap_or_default();
            let already = existing.lines().any(|line| line.trim() == name);
            if !already {
                if let Some(parent) = exclude_file.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let prefix = if !existing.is_empty() && !existing.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                let _ = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&exclude_file)
                    .and_then(|mut file| {
                        use std::io::Write;
                        file.write_all(format!("{prefix}{name}\n").as_bytes())
                    });
            }
        }
        linked.push(name.to_string());
    }
    linked
}

pub fn create_worktree(
    git_root: &Path,
    dir: &Path,
    branch: &str,
    worktrees_root: &Path,
) -> Result<String, String> {
    if !is_inside(worktrees_root, dir) {
        return Err("Worktree path is outside the store.".into());
    }
    if !branch.starts_with(BRANCH_PREFIX) && !branch.starts_with(LEGACY_BRANCH_PREFIX) {
        return Err("Worktree branch must start with vibecode3/.".into());
    }
    let valid = run_git(git_root, &["check-ref-format", "--branch", branch], &[]);
    if !valid.ok {
        return Err("That branch name is not valid for git.".into());
    }
    if dir.exists() {
        return Err("A worktree for this session already exists.".into());
    }
    let has_head = run_git(git_root, &["rev-parse", "--verify", "--quiet", "HEAD"], &[]);
    if !has_head.ok {
        return Err("The project has no commits yet — make an initial commit first.".into());
    }
    let existing_branch = run_git(
        git_root,
        &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")],
        &[],
    );
    if existing_branch.ok {
        return Err(format!("Branch {branch} already exists."));
    }
    let base_ref = run_git(git_root, &["rev-parse", "--abbrev-ref", "HEAD"], &[]);
    let raw_base = if base_ref.ok { base_ref.stdout.trim() } else { "" };
    let base = if !raw_base.is_empty() && raw_base != "HEAD" {
        Some(raw_base.to_string())
    } else {
        None
    };
    let start_point = base.clone().unwrap_or_else(|| "HEAD".to_string());
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let dir_str = dir.to_string_lossy().to_string();
    let added = run_git(
        git_root,
        &["worktree", "add", "-b", branch, &dir_str, &start_point],
        &[],
    );
    if !added.ok {
        return Err(format!("Could not create the worktree — {}", detail(&added)));
    }
    prepare_worktree_dependencies(git_root, dir);
    let resolved = run_git(dir, &["rev-parse", "--abbrev-ref", "HEAD"], &[]);
    let base_name = base.unwrap_or_else(|| {
        let resolved = resolved.stdout.trim();
        if resolved.is_empty() {
            start_point.clone()
        } else {
            resolved.to_string()
        }
    });
    Ok(base_name)
}

#[derive(Debug, Clone)]
pub struct WorktreeHandle {
    pub git_root: PathBuf,
    pub dir: PathBuf,
    pub branch: String,
    pub worktrees_root: PathBuf,
    pub base: String,
}

fn validate_handle(handle: &WorktreeHandle) -> Option<String> {
    if !is_inside(&handle.worktrees_root, &handle.dir) {
        return Some("Worktree path is outside the store.".into());
    }
    if !handle.branch.starts_with(BRANCH_PREFIX) && !handle.branch.starts_with(LEGACY_BRANCH_PREFIX) {
        return Some("Worktree branch must start with vibecode3/.".into());
    }
    if !handle.dir.exists() {
        return Some("The worktree folder is missing.".into());
    }
    None
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeFileChange {
    pub path: String,
    pub status: String,
    pub additions: i64,
    pub deletions: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeReview {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub files: Vec<WorktreeFileChange>,
    pub additions: i64,
    pub deletions: i64,
    pub diff: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

impl WorktreeReview {
    fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            branch: None,
            base: None,
            head: None,
            files: Vec::new(),
            additions: 0,
            deletions: 0,
            diff: String::new(),
            truncated: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeActionResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl WorktreeActionResult {
    fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            detail: None,
        }
    }
    fn ok(detail: impl Into<String>) -> Self {
        Self {
            ok: true,
            error: None,
            detail: Some(detail.into()),
        }
    }
}

fn numstat_lines(text: &str) -> BTreeMap<String, (i64, i64)> {
    let mut out = BTreeMap::new();
    // -z uses NUL record separators; renames have two path fields for one
    // record. Keep the simple `add\tdel\tpath` parser and tolerate extras.
    for record in text.split('\0') {
        if record.is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, '\t');
        let Some(added) = parts.next() else { continue };
        let Some(deleted) = parts.next() else { continue };
        let Some(path) = parts.next() else { continue };
        if path.is_empty() {
            continue;
        }
        let additions = if added == "-" { 0 } else { added.parse::<i64>().unwrap_or(0) };
        let deletions = if deleted == "-" { 0 } else { deleted.parse::<i64>().unwrap_or(0) };
        out.insert(path.to_string(), (additions, deletions));
    }
    out
}

fn name_status_lines(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let tokens: Vec<&str> = text.split('\0').collect();
    let mut index = 0usize;
    while index + 1 < tokens.len() {
        let status = tokens[index];
        let path = tokens[index + 1];
        if path.is_empty() {
            index += 2;
            continue;
        }
        if status.starts_with('R') || status.starts_with('C') {
            if index + 2 < tokens.len() && !tokens[index + 2].is_empty() {
                out.insert(tokens[index + 2].to_string(), status.trim().to_string());
                index += 3;
                continue;
            }
        }
        out.insert(path.to_string(), status.trim().to_string());
        index += 2;
    }
    out
}

pub fn review_worktree(handle: &WorktreeHandle) -> WorktreeReview {
    if let Some(problem) = validate_handle(handle) {
        return WorktreeReview::error(problem);
    }
    let index_path_result = run_git(&handle.dir, &["rev-parse", "--git-path", "index"], &[]);
    let real_index = if index_path_result.ok && !index_path_result.stdout.trim().is_empty() {
        let raw = index_path_result.stdout.trim();
        if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            handle.dir.join(raw)
        }
    } else {
        handle.dir.join(".git/index")
    };
    let temp_dir = std::env::temp_dir().join(format!("vibecode2-review-index-{}", Uuid::new_v4()));
    if let Err(error) = fs::create_dir_all(&temp_dir) {
        return WorktreeReview::error(format!("Could not create the review index: {error}"));
    }
    let temp_index = temp_dir.join("index");
    let env = vec![("GIT_INDEX_FILE", temp_index.to_string_lossy().to_string())];
    let result = (|| -> WorktreeReview {
        if real_index.exists() {
            if let Err(error) = fs::copy(&real_index, &temp_index) {
                return WorktreeReview::error(format!("Could not copy the review index: {error}"));
            }
        }
        let mut add_args: Vec<&str> = vec!["add", "--intent-to-add", "--all"];
        add_args.extend(USER_CHANGES);
        let intent = run_git(&handle.dir, &add_args, &env);
        if !intent.ok {
            return WorktreeReview::error(format!(
                "Could not inspect the worktree — {}",
                detail(&intent)
            ));
        }
        let mut diff_args: Vec<&str> = vec!["diff", "HEAD", "--no-color", "--no-ext-diff", "--unified=3"];
        diff_args.extend(USER_CHANGES);
        let diff = run_git(&handle.dir, &diff_args, &env);
        if !diff.ok {
            return WorktreeReview::error(format!("Could not read the diff — {}", detail(&diff)));
        }
        let mut numstat_args: Vec<&str> = vec!["diff", "HEAD", "--numstat", "-z"];
        numstat_args.extend(USER_CHANGES);
        let numstat = run_git(&handle.dir, &numstat_args, &env);
        let mut status_args: Vec<&str> = vec!["diff", "HEAD", "--name-status", "-z"];
        status_args.extend(USER_CHANGES);
        let status = run_git(&handle.dir, &status_args, &env);
        let head = run_git(&handle.dir, &["rev-parse", "--short", "HEAD"], &[]);
        let stats = numstat_lines(if numstat.ok { &numstat.stdout } else { "" });
        let statuses = name_status_lines(if status.ok { &status.stdout } else { "" });
        let paths: BTreeSet<String> = stats.keys().chain(statuses.keys()).cloned().collect();
        let mut files = Vec::new();
        let mut additions = 0i64;
        let mut deletions = 0i64;
        for path in paths {
            let (add, del) = stats.get(&path).copied().unwrap_or((0, 0));
            files.push(WorktreeFileChange {
                path: path.clone(),
                status: statuses.get(&path).cloned().unwrap_or_else(|| "M".into()),
                additions: add,
                deletions: del,
            });
            additions += add;
            deletions += del;
        }
        let text = diff.stdout;
        let truncated = text.chars().count() > MAX_DIFF_CHARS;
        let diff_text: String = if truncated {
            text.chars().take(MAX_DIFF_CHARS).collect()
        } else {
            text
        };
        WorktreeReview {
            ok: true,
            error: None,
            branch: Some(handle.branch.clone()),
            base: Some(handle.base.clone()),
            head: if head.ok && !head.stdout.trim().is_empty() {
                Some(head.stdout.trim().to_string())
            } else {
                None
            },
            files,
            additions,
            deletions,
            diff: diff_text,
            truncated: if truncated { Some(true) } else { None },
        }
    })();
    let _ = fs::remove_dir_all(&temp_dir);
    result
}

fn identity_args(dir: &Path) -> Vec<String> {
    let email = run_git(dir, &["config", "user.email"], &[]);
    if email.ok && !email.stdout.trim().is_empty() {
        return Vec::new();
    }
    vec![
        "-c".into(),
        "user.name=VibeCode3".into(),
        "-c".into(),
        "user.email=vibecode2@localhost".into(),
    ]
}

pub fn merge_worktree(handle: &WorktreeHandle, message: &str) -> WorktreeActionResult {
    if let Some(problem) = validate_handle(handle) {
        return WorktreeActionResult::error(problem);
    }
    let mut status_args: Vec<&str> = vec!["status", "--porcelain"];
    status_args.extend(USER_CHANGES);
    let status = run_git(&handle.dir, &status_args, &[]);
    if !status.ok {
        return WorktreeActionResult::error(format!(
            "Could not read the worktree status — {}",
            detail(&status)
        ));
    }
    let dirty = !status.stdout.trim().is_empty();
    let mut committed = false;
    if dirty {
        let mut add_args: Vec<&str> = vec!["add", "--all"];
        add_args.extend(USER_CHANGES);
        let add = run_git(&handle.dir, &add_args, &[]);
        if !add.ok {
            return WorktreeActionResult::error(format!(
                "Could not stage the worktree changes — {}",
                detail(&add)
            ));
        }
        let tracked = run_git(
            &handle.dir,
            &["ls-tree", "-r", "--name-only", "HEAD", "--", SIDECAR_STATE_DIR],
            &[],
        );
        if tracked.ok && tracked.stdout.trim().is_empty() {
            let _ = run_git(
                &handle.dir,
                &["reset", "-q", "HEAD", "--", SIDECAR_STATE_DIR],
                &[],
            );
        }
        let mut commit_args = identity_args(&handle.dir);
        commit_args.extend([
            "commit".into(),
            "--no-verify".into(),
            "-m".into(),
            message.to_string(),
        ]);
        let refs: Vec<&str> = commit_args.iter().map(String::as_str).collect();
        let commit = run_git(&handle.dir, &refs, &[]);
        if !commit.ok {
            return WorktreeActionResult::error(format!(
                "Could not commit the worktree changes — {}",
                detail(&commit)
            ));
        }
        committed = true;
    }
    let mut merge_args = identity_args(&handle.git_root);
    merge_args.extend([
        "merge".into(),
        "--no-ff".into(),
        "--no-edit".into(),
        "--no-verify".into(),
        "-m".into(),
        message.to_string(),
        handle.branch.clone(),
    ]);
    let refs: Vec<&str> = merge_args.iter().map(String::as_str).collect();
    let merge = run_git(&handle.git_root, &refs, &[]);
    if !merge.ok {
        let _ = run_git(&handle.git_root, &["merge", "--abort"], &[]);
        return WorktreeActionResult::error(format!("Merge stopped — {}", detail(&merge)));
    }
    let dir_str = handle.dir.to_string_lossy().to_string();
    let removed = run_git(
        &handle.git_root,
        &["worktree", "remove", "--force", &dir_str],
        &[],
    );
    if !removed.ok {
        return WorktreeActionResult::error(format!(
            "Merged, but could not remove the worktree — {}",
            detail(&removed)
        ));
    }
    let deleted = run_git(
        &handle.git_root,
        &["branch", "-d", &handle.branch],
        &[],
    );
    if !deleted.ok {
        return WorktreeActionResult::error(format!(
            "Merged, but could not delete the session branch — {}",
            detail(&deleted)
        ));
    }
    WorktreeActionResult::ok(if committed {
        "Committed the session branch and merged it."
    } else {
        "Merged the session branch."
    })
}

pub fn discard_worktree(handle: &WorktreeHandle) -> WorktreeActionResult {
    if let Some(problem) = validate_handle(handle) {
        return WorktreeActionResult::error(problem);
    }
    let dir_str = handle.dir.to_string_lossy().to_string();
    let removed = run_git(
        &handle.git_root,
        &["worktree", "remove", "--force", &dir_str],
        &[],
    );
    if !removed.ok {
        return WorktreeActionResult::error(format!(
            "Could not remove the worktree — {}",
            detail(&removed)
        ));
    }
    let _ = run_git(&handle.git_root, &["branch", "-D", &handle.branch], &[]);
    let _ = run_git(&handle.git_root, &["worktree", "prune"], &[]);
    WorktreeActionResult::ok("Worktree discarded.")
}

pub fn revert_worktree_file(handle: &WorktreeHandle, relative_path: &str) -> WorktreeActionResult {
    if let Some(problem) = validate_handle(handle) {
        return WorktreeActionResult::error(problem);
    }
    if relative_path.is_empty()
        || Path::new(relative_path).is_absolute()
        || relative_path
            .split(['/', '\\'])
            .any(|part| part == ".." || part == ".vibecoder")
    {
        return WorktreeActionResult::error("Invalid worktree file path.");
    }
    let resolved = lexical(&handle.dir.join(relative_path));
    if !is_inside(&handle.dir, &resolved) {
        return WorktreeActionResult::error("File is outside the worktree.");
    }
    let tracked = run_git(
        &handle.dir,
        &["cat-file", "-e", &format!("HEAD:{relative_path}")],
        &[],
    );
    if !tracked.ok {
        let _ = run_git(
            &handle.dir,
            &["reset", "-q", "HEAD", "--", relative_path],
            &[],
        );
        if let Err(error) = fs::remove_file(&resolved) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return WorktreeActionResult::error("Could not remove the new file.");
            }
        }
        return WorktreeActionResult::ok(format!("Reverted {relative_path}."));
    }
    let checkout = run_git(
        &handle.dir,
        &["checkout", "HEAD", "--", relative_path],
        &[],
    );
    if !checkout.ok {
        return WorktreeActionResult::error(format!(
            "Could not revert {relative_path} — {}",
            detail(&checkout)
        ));
    }
    WorktreeActionResult::ok(format!("Reverted {relative_path}."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) {
        let result = run_git(cwd, args, &[]);
        assert!(result.ok, "git {:?} failed: {}", args, result.stderr);
    }

    #[test]
    fn worktree_is_prepared_with_linked_ignored_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/fixture-pkg")).unwrap();
        fs::write(repo.join("node_modules/fixture-pkg/index.js"), "module.exports = 1\n").unwrap();
        git(&repo, &["add", ".gitignore", "README.md"]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let worktrees_root = temp.path().join("worktrees");
        let dir = worktree_dir(&worktrees_root, "p-1", "s-1");
        let branch = worktree_branch("s-1");
        let base = create_worktree(&repo, &dir, &branch, &worktrees_root).unwrap();
        assert!(!base.is_empty());
        assert!(fs::symlink_metadata(dir.join("node_modules")).unwrap().file_type().is_symlink());
        assert_eq!(
            fs::read_to_string(dir.join("node_modules/fixture-pkg/index.js")).unwrap(),
            "module.exports = 1\n"
        );
        let status = run_git(&dir, &["status", "--porcelain"], &[]);
        assert_eq!(status.stdout.trim(), "");
        assert!(prepare_worktree_dependencies(&repo, &dir).is_empty());
    }

    #[test]
    fn review_revert_and_discard_never_commit_engine_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        let worktrees_root = temp.path().join("worktrees");
        let dir = worktree_dir(&worktrees_root, "p-1", "s-2");
        let branch = worktree_branch("s-2");
        let base = create_worktree(&repo, &dir, &branch, &worktrees_root).unwrap();
        let handle = WorktreeHandle {
            git_root: repo.clone(),
            dir: dir.clone(),
            branch: branch.clone(),
            worktrees_root,
            base,
        };
        fs::write(dir.join("README.md"), "changed\n").unwrap();
        fs::write(dir.join("new.txt"), "new\n").unwrap();
        fs::create_dir_all(dir.join(".vibecoder")).unwrap();
        fs::write(dir.join(".vibecoder/state.json"), "{}\n").unwrap();
        let review = review_worktree(&handle);
        assert!(review.ok, "{:?}", review.error);
        let paths: Vec<&str> = review.files.iter().map(|file| file.path.as_str()).collect();
        assert!(paths.contains(&"README.md"));
        assert!(paths.contains(&"new.txt"));
        assert!(!paths.iter().any(|path| path.starts_with(".vibecoder")));
        let revert = revert_worktree_file(&handle, "new.txt");
        assert!(revert.ok);
        assert!(!dir.join("new.txt").exists());
        let merged = merge_worktree(&handle, "test merge");
        assert!(merged.ok, "{:?}", merged.error);
        assert!(!dir.exists());
    }
}
