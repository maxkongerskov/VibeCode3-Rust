//! Git worktrees, ported from `src/modules/projects/worktree.ts`.
//!
//! Every git command is an argv invocation (no shell interpolation) with
//! `GIT_TERMINAL_PROMPT=0`. Paths handed to git for worktrees are checked to
//! live under the store's worktrees root, and engine metadata under
//! `.vibecoder` is excluded from review/merge pathspecs. Gitignored
//! dependency directories are linked from the main checkout (top-level plus
//! a bounded scan for nested ones), and `revert_worktree_file` refuses to
//! traverse those links so a revert can never delete shared files in the
//! main checkout.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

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
/// Audit F15: nested dependency linking is bounded so huge checkouts cannot
/// make worktree creation crawl.
const MAX_LINKED_DEPENDENCIES: usize = 40;
const MAX_DEPENDENCY_SCAN_DEPTH: usize = 5;
const USER_CHANGES: [&str; 3] = ["--", ".", SIDECAR_STATE_PATHSPEC];

#[derive(Debug, Clone)]
struct GitResult {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// Audit F16: every git invocation is bounded. A hung `worktree add` or a
/// `commit` tripping a credential prompt used to hang the IPC handler with
/// no cancel path; 30 s matches the shell's other long-operation bounds
/// (project diagnostics 20 s, MCP probes 30 s).
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

fn run_git(cwd: &Path, args: &[&str], env: &[(&str, String)]) -> GitResult {
    // `run_bounded` borrows `args`; the `-C <cwd>` prefix needs an owned
    // cwd string for the duration of the call.
    let mut owned: Vec<String> = Vec::with_capacity(args.len() + 2);
    owned.push("-C".to_string());
    owned.push(cwd.to_string_lossy().into_owned());
    owned.extend(args.iter().map(|arg| arg.to_string()));
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    run_bounded("git", &refs, cwd, env, GIT_TIMEOUT)
}

/// Run a command with a hard timeout, killing the child when the bound
/// fires. stdout/stderr are drained on reader threads so a chatty child
/// cannot block on a full pipe while the poll loop waits.
fn run_bounded(
    program: &str,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, String)],
    timeout: Duration,
) -> GitResult {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_MERGE_AUTOEDIT", "no");
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return GitResult {
                ok: false,
                stdout: String::new(),
                stderr: error.to_string(),
            }
        }
    };
    use std::io::Read;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return GitResult {
                    ok: false,
                    stdout: String::new(),
                    stderr: error.to_string(),
                };
            }
        }
    };
    let Some(status) = status else {
        let _ = stdout_reader.join();
        let _ = stderr_reader.join();
        return GitResult {
            ok: false,
            stdout: String::new(),
            stderr: format!("git timed out after {timeout:?}"),
        };
    };
    let stdout = stdout_reader
        .join()
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
        .unwrap_or_default();
    let stderr = stderr_reader
        .join()
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
        .unwrap_or_default();
    GitResult {
        ok: status.success(),
        stdout,
        stderr,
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

/// The branch name VibeCode2 generated for the same session id. V2-imported
/// records carry it; they remain valid session worktrees.
pub fn legacy_worktree_branch(session_id: &str) -> String {
    format!("{LEGACY_BRANCH_PREFIX}{}", worktree_slug(session_id))
}

/// Whether a session record's worktree branch names that session's own
/// worktree: the generated `vibecode3/` branch, or the legacy `vibecode2/`
/// branch VibeCode2 generated for the same session id (audit F3: legacy
/// records must stay valid review/merge/discard/move/delete targets, not
/// become orphans-in-waiting).
pub fn is_session_worktree_branch(branch: &str, session_id: &str) -> bool {
    branch == worktree_branch(session_id) || branch == legacy_worktree_branch(session_id)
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

/// Link gitignored dependency directories that the main checkout already
/// owns. Never fails worktree creation because a link could not be made.
/// The three top-level names link first; a bounded scan then mirrors nested
/// gitignored dependency directories (`packages/*/node_modules`, a
/// sub-directory `.venv`, …) at the same relative path (audit F15:
/// top-level-only linking left monorepo worktrees without dependencies).
pub fn prepare_worktree_dependencies(main_checkout: &Path, dir: &Path) -> Vec<String> {
    let main = absolute(main_checkout);
    let target_root = absolute(dir);
    if main == target_root || !target_root.exists() {
        return Vec::new();
    }
    let mut linked = Vec::new();
    for name in SHARED_DEPENDENCY_DIRS {
        if linked.len() >= MAX_LINKED_DEPENDENCIES {
            break;
        }
        link_dependency(&main, &target_root, Path::new(name), &mut linked);
    }
    scan_nested_dependencies(&main, &target_root, &mut linked);
    linked
}

/// Link one dependency directory at relative path `rel` (e.g. `node_modules`
/// or `packages/demo/node_modules`) from the main checkout into the worktree,
/// mirroring the same relative path. Any reason not to link is silently
/// skipped — dependency linking never fails worktree creation.
fn link_dependency(main: &Path, target_root: &Path, rel: &Path, linked: &mut Vec<String>) {
    let source = main.join(rel);
    let target = target_root.join(rel);
    if target.exists() || fs::symlink_metadata(&target).is_ok() || !source.exists() {
        return;
    }
    let Ok(metadata) = fs::metadata(&source) else { return };
    if !metadata.is_dir() {
        return;
    }
    let ignored = run_git(
        target_root,
        &["check-ignore", "-q", &format!("{}/", rel.to_string_lossy())],
        &[],
    );
    if !ignored.ok {
        return;
    }
    #[cfg(unix)]
    {
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if std::os::unix::fs::symlink(&source, &target).is_err() {
            return;
        }
    }
    #[cfg(not(unix))]
    {
        return;
    }
    // A directory pattern like `node_modules/` does not match a symlink; tell
    // this worktree's local exclude file so the link never enters review/diff.
    let exclude = run_git(target_root, &["rev-parse", "--git-path", "info/exclude"], &[]);
    if exclude.ok {
        let raw = exclude.stdout.trim();
        let exclude_file = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            target_root.join(raw)
        };
        let existing = fs::read_to_string(&exclude_file).unwrap_or_default();
        let rel_line = rel.to_string_lossy().to_string();
        let already = existing.lines().any(|line| line.trim() == rel_line);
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
                    file.write_all(format!("{prefix}{rel_line}\n").as_bytes())
                });
        }
    }
    linked.push(rel.to_string_lossy().to_string());
}

/// Bounded walk of the main checkout for nested gitignored dependency
/// directories the top-level pass cannot see. Skips `.git` and the
/// dependency directories themselves (their contents belong to the main
/// checkout), never follows symlinks, and stops at the scan depth and link
/// budget so huge checkouts cannot make worktree creation crawl.
fn scan_nested_dependencies(main: &Path, target_root: &Path, linked: &mut Vec<String>) {
    let mut queue = VecDeque::from([(main.to_path_buf(), 0usize)]);
    while let Some((dir, depth)) = queue.pop_front() {
        if depth >= MAX_DEPENDENCY_SCAN_DEPTH || linked.len() >= MAX_LINKED_DEPENDENCIES {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else { continue };
            if !file_type.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == ".git" || SHARED_DEPENDENCY_DIRS.contains(&name.as_ref()) {
                continue;
            }
            let child = entry.path();
            let rel_child = match child.strip_prefix(main) {
                Ok(rel) => rel.to_path_buf(),
                Err(_) => continue,
            };
            for dep in SHARED_DEPENDENCY_DIRS {
                if linked.len() >= MAX_LINKED_DEPENDENCIES {
                    break;
                }
                link_dependency(main, target_root, &rel_child.join(dep), linked);
            }
            queue.push_back((child, depth + 1));
        }
    }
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
    identity_args_with_env(dir, &[])
}

fn identity_args_with_env(dir: &Path, env: &[(&str, String)]) -> Vec<String> {
    // Audit F16: check both fields independently — an email without a name
    // (or vice versa) still fails `git commit`/`merge` with an identity
    // error. Only the missing field gets a fallback; configured values
    // are never overridden.
    let configured = |key: &str| {
        let result = run_git(dir, &["config", key], env);
        result.ok && !result.stdout.trim().is_empty()
    };
    let mut args = Vec::new();
    if !configured("user.name") {
        args.extend(["-c".into(), "user.name=VibeCode3".into()]);
    }
    if !configured("user.email") {
        args.extend(["-c".into(), "user.email=vibecode2@localhost".into()]);
    }
    args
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
    // Dependency directories are symlinks into the main checkout; a revert
    // through them would delete shared files there (audit F15). Refuse
    // before any path is resolved or handed to git.
    if relative_path
        .split(['/', '\\'])
        .any(|part| SHARED_DEPENDENCY_DIRS.contains(&part))
    {
        return WorktreeActionResult::error(
            "Shared dependency folders are linked from the main checkout and cannot be reverted.",
        );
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
    fn session_worktree_branches_accept_current_and_legacy_names() {
        assert_eq!(worktree_branch("s-1"), "vibecode3/s-1");
        assert_eq!(legacy_worktree_branch("s-1"), "vibecode2/s-1");
        assert!(is_session_worktree_branch("vibecode3/s-1", "s-1"));
        assert!(is_session_worktree_branch("vibecode2/s-1", "s-1"));
        // Some other session's branch, or a feature branch, is not this
        // session's worktree.
        assert!(!is_session_worktree_branch("vibecode3/s-2", "s-1"));
        assert!(!is_session_worktree_branch("feature/s-1", "s-1"));
    }

    fn init_repo(repo: &Path) {
        fs::create_dir_all(repo).unwrap();
        git(repo, &["init", "-q"]);
        git(repo, &["config", "user.email", "test@example.com"]);
        git(repo, &["config", "user.name", "Test"]);
    }

    /// Audit F15: `revert_worktree_file` on a path under a shared dependency
    /// directory used to resolve through the dependency symlink and delete
    /// the shared file in the main checkout.
    #[test]
    fn revert_refuses_paths_under_linked_dependency_directories() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo(&repo);
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/fixture-pkg")).unwrap();
        fs::write(repo.join("node_modules/fixture-pkg/index.js"), "module.exports = 1\n").unwrap();
        git(&repo, &["add", ".gitignore", "README.md"]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let worktrees_root = temp.path().join("worktrees");
        let dir = worktree_dir(&worktrees_root, "p-1", "s-revert");
        let branch = worktree_branch("s-revert");
        let base = create_worktree(&repo, &dir, &branch, &worktrees_root).unwrap();
        let handle = WorktreeHandle {
            git_root: repo.clone(),
            dir: dir.clone(),
            branch,
            worktrees_root,
            base,
        };

        let result = revert_worktree_file(&handle, "node_modules/fixture-pkg/index.js");
        assert!(!result.ok, "revert must refuse shared dependency paths, got {result:?}");
        // The unlink used to follow the symlink: the main checkout's shared
        // file was deleted while the worktree only ever held a link.
        assert!(
            repo.join("node_modules/fixture-pkg/index.js").exists(),
            "the main checkout's shared dependency file must survive"
        );
    }

    /// Audit F15: only the three top-level names were linked; monorepo
    /// layouts (`packages/*/node_modules`, a sub-directory `.venv`) got
    /// nothing and the worktree silently ran without its dependencies.
    #[test]
    fn nested_gitignored_dependencies_are_linked_into_the_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo(&repo);
        fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
        fs::create_dir_all(repo.join("packages/demo")).unwrap();
        fs::write(repo.join("packages/demo/package.json"), "{}\n").unwrap();
        fs::create_dir_all(repo.join("packages/demo/node_modules/tiny-dep")).unwrap();
        fs::write(repo.join("packages/demo/node_modules/tiny-dep/index.js"), "module.exports = 1\n").unwrap();
        git(&repo, &["add", ".gitignore", "packages/demo/package.json"]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let worktrees_root = temp.path().join("worktrees");
        let dir = worktree_dir(&worktrees_root, "p-1", "s-nested");
        let branch = worktree_branch("s-nested");
        create_worktree(&repo, &dir, &branch, &worktrees_root).unwrap();

        let nested = dir.join("packages/demo/node_modules");
        let metadata =
            fs::symlink_metadata(&nested).expect("nested node_modules must be linked, not copied");
        assert!(metadata.file_type().is_symlink());
        assert_eq!(
            fs::read_to_string(nested.join("tiny-dep/index.js")).unwrap(),
            "module.exports = 1\n"
        );
        // The link stays out of the worktree's status (exclude line).
        let status = run_git(&dir, &["status", "--porcelain"], &[]);
        assert_eq!(status.stdout.trim(), "", "status: {}", status.stdout);
        // Idempotent: a second prepare links nothing new.
        assert!(prepare_worktree_dependencies(&repo, &dir).is_empty());
    }

    /// Audit F16: `identity_args` only checked `user.email`. A repo with an
    /// email but no `user.name` still failed every commit/merge with a git
    /// identity error. The fallback must be per-field.
    #[test]
    fn identity_args_falls_back_per_field_not_only_on_email() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        // Isolate from the developer's global/system git config so only the
        // repo-local values below decide.
        let env: Vec<(&str, String)> = vec![
            ("GIT_CONFIG_GLOBAL", "/dev/null".into()),
            ("GIT_CONFIG_SYSTEM", "/dev/null".into()),
        ];
        // Email only: the name fallback must appear, the email one must not.
        git(&repo, &["config", "user.email", "test@example.com"]);
        let args = identity_args_with_env(&repo, &env);
        assert!(
            args.iter().any(|arg| arg == "user.name=VibeCode3"),
            "missing user.name must get the fallback, got {args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg.starts_with("user.email=")),
            "a configured email must not be overridden, got {args:?}"
        );
        // Name only: symmetric.
        git(&repo, &["config", "--unset", "user.email"]);
        git(&repo, &["config", "user.name", "Test"]);
        let args = identity_args_with_env(&repo, &env);
        assert!(
            args.iter().any(|arg| arg == "user.email=vibecode2@localhost"),
            "missing user.email must get the fallback, got {args:?}"
        );
        assert!(
            !args.iter().any(|arg| arg.starts_with("user.name=")),
            "a configured name must not be overridden, got {args:?}"
        );
        // Both configured: no fallback at all.
        git(&repo, &["config", "user.email", "test@example.com"]);
        assert!(identity_args_with_env(&repo, &env).is_empty(), "both set means no fallback");
        // Neither configured: both fallbacks.
        git(&repo, &["config", "--unset", "user.email"]);
        git(&repo, &["config", "--unset", "user.name"]);
        let args = identity_args_with_env(&repo, &env);
        assert_eq!(args.len(), 4, "both missing means both fallbacks: {args:?}");
    }

    /// Audit F16: `run_git` used `Command::output()` with no bound — a hung
    /// git invocation hung the IPC handler forever. The bounded runner must
    /// kill a hanging command and report a timeout instead of waiting.
    #[test]
    fn bounded_command_kills_a_hanging_command() {
        let temp = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let result = run_bounded(
            "/bin/sleep",
            &["30"],
            temp.path(),
            &[],
            std::time::Duration::from_millis(100),
        );
        assert!(!result.ok, "a timed-out command must report failure");
        assert!(
            result.stderr.contains("timed out"),
            "timeout must be reported honestly: {}",
            result.stderr
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "the bound must fire promptly, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn bounded_command_returns_output_for_a_fast_command() {
        let temp = tempfile::tempdir().unwrap();
        let result = run_bounded(
            "/bin/echo",
            &["hello"],
            temp.path(),
            &[],
            std::time::Duration::from_secs(5),
        );
        assert!(result.ok, "stderr: {}", result.stderr);
        assert_eq!(result.stdout.trim(), "hello");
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
