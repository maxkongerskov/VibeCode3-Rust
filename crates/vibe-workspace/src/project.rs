//! Project-scoped helpers: docs, files, context expansion, skills, agents,
//! commands, plugins, diagnostics, search, export and attachments.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};
use tokio::process::Command;
use walkdir::WalkDir;

use crate::store::{export_file_name, now_ms, SessionRecord, WorkspaceStore};

pub const MAX_CONTEXT_CHARS: usize = 48_000;
pub const MAX_CLIPBOARD_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_INDEX_FILES: usize = 500;
const MAX_SOURCE_BYTES: u64 = 512 * 1024;
const SKIP_DIRS: &[&str] = &[".git", "node_modules", "dist", "out", "build", ".build", ".next", ".cache"];

fn basename(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_string()
}

fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|byte| *byte == 0)
}

fn truncate_text(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut cut = limit;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n… [truncated — {} characters omitted]",
        &text[..cut],
        text.len() - cut
    )
}

fn real_inside(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let real_root = fs::canonicalize(root).ok()?;
    let real_candidate = fs::canonicalize(candidate).ok()?;
    if real_candidate == real_root || real_candidate.starts_with(&real_root) {
        Some(real_candidate)
    } else {
        None
    }
}

fn is_inside_real(root: &Path, candidate: &Path) -> bool {
    let Ok(real_root) = fs::canonicalize(root) else { return false };
    let Ok(real_candidate) = fs::canonicalize(candidate) else { return false };
    real_candidate == real_root || real_candidate.starts_with(&real_root)
}

// ─────────────────────────────── project docs ────────────────────────────

pub fn doc_path(kind: &str) -> Option<&'static str> {
    match kind {
        "instructions" => Some(".agentos/instructions.md"),
        "agents" => Some("AGENTS.md"),
        "claude" => Some("CLAUDE.md"),
        "memory" => Some("MEMORY.md"),
        "decisions" => Some("DECISIONS.md"),
        _ => None,
    }
}

pub fn read_project_doc(root: &Path, kind: &str) -> Value {
    let Some(relative) = doc_path(kind) else {
        return json!({"ok": false, "error": "Unknown project document."});
    };
    let path = root.join(relative);
    let path_str = path.to_string_lossy().to_string();
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => {
            if metadata.len() > 64 * 1024 {
                return json!({"ok": false, "path": path_str, "error": "File is larger than the 64 KB editor limit."});
            }
            match fs::read_to_string(&path) {
                Ok(content) => json!({"ok": true, "kind": kind, "path": path_str, "exists": true, "content": content}),
                Err(_) => json!({"ok": false, "path": path_str, "error": "Could not read the file."}),
            }
        }
        Ok(_) => json!({"ok": false, "path": path_str, "error": "Not a regular file."}),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            json!({"ok": true, "kind": kind, "path": path_str, "exists": false, "content": ""})
        }
        Err(_) => json!({"ok": false, "path": path_str, "error": "Could not read the file."}),
    }
}

pub fn write_project_doc(root: &Path, kind: &str, content: &str) -> Value {
    let Some(relative) = doc_path(kind) else {
        return json!({"ok": false, "error": "Unknown project document."});
    };
    let path = root.join(relative);
    let path_str = path.to_string_lossy().to_string();
    if content.len() > 64 * 1024 {
        return json!({"ok": false, "path": path_str, "error": "File is larger than the 64 KB editor limit."});
    }
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return json!({"ok": false, "path": path_str, "error": "Could not save the file."});
        }
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if fs::write(&tmp, content).is_err() || fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
        return json!({"ok": false, "path": path_str, "error": "Could not save the file."});
    }
    json!({"ok": true, "kind": kind, "path": path_str, "exists": true, "content": content})
}

// ─────────────────────────────── file listing ────────────────────────────

fn walk_files(root: &Path, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            if entry.file_type().is_dir() && SKIP_DIRS.contains(&name.as_ref()) {
                return false;
            }
            !entry.file_type().is_symlink()
        })
        .flatten()
    {
        if out.len() >= max {
            break;
        }
        if entry.file_type().is_file() {
            if let Ok(relative) = entry.path().strip_prefix(root) {
                out.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

pub fn list_project_files(root: &Path) -> Vec<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output();
    let mut tracked: Vec<String> = Vec::new();
    if let Ok(output) = output {
        if output.status.success() {
            tracked = String::from_utf8_lossy(&output.stdout)
                .split('\0')
                .map(|entry| entry.trim().to_string())
                .filter(|entry| !entry.is_empty())
                .collect();
        }
    }
    if !tracked.is_empty() {
        tracked.truncate(MAX_INDEX_FILES);
        return tracked;
    }
    walk_files(root, MAX_INDEX_FILES)
}

fn read_text_file(root: &Path, relative: &str) -> Result<(PathBuf, String), String> {
    let candidate = root.join(relative);
    let real = real_inside(root, &candidate).ok_or_else(|| format!("'{relative}' is outside the project."))?;
    let metadata = fs::metadata(&real).map_err(|_| format!("'{relative}' could not be read."))?;
    if !metadata.is_file() {
        return Err(format!("'{relative}' is not a file."));
    }
    if metadata.len() > MAX_SOURCE_BYTES {
        return Err(format!("'{relative}' is too large to attach."));
    }
    let bytes = fs::read(&real).map_err(|_| format!("'{relative}' could not be read."))?;
    if looks_binary(&bytes) {
        return Err(format!("'{relative}' is binary and cannot be attached as text."));
    }
    let text = String::from_utf8_lossy(&bytes).to_string();
    Ok((real, text))
}

pub fn expand_dropped_folder(raw_path: &str) -> Value {
    let input = raw_path.trim();
    if input.is_empty() {
        return json!({"ok": false, "label": "@folder", "error": "Empty folder path."});
    }
    let target = Path::new(input);
    let name = basename(target);
    let real = match fs::canonicalize(target) {
        Ok(real) => real,
        Err(_) => return json!({"ok": false, "label": format!("@folder:{name}"), "error": "Folder could not be read."}),
    };
    let Ok(metadata) = fs::metadata(&real) else {
        return json!({"ok": false, "label": format!("@folder:{name}"), "error": "Folder could not be read."});
    };
    if !metadata.is_dir() {
        return json!({"ok": false, "label": format!("@folder:{name}"), "error": "Not a folder."});
    }
    let files = walk_files(&real, 200);
    let mut lines = files.clone();
    let total = walk_files(&real, MAX_INDEX_FILES).len();
    if total > files.len() {
        lines.push(format!("… {} more files", total - files.len()));
    }
    let content = if lines.is_empty() { "(empty folder)".to_string() } else { lines.join("\n") };
    json!({"ok": true, "label": format!("@folder:{name}"), "content": content})
}

pub fn expand_context_ref(root: &Path, raw: &str) -> Value {
    let root = root.to_path_buf();
    let reference = raw.trim().trim_start_matches('@');
    if reference.is_empty() {
        return json!({"ok": false, "label": "@", "error": "Empty context reference."});
    }
    let lower = reference.to_lowercase();
    if lower == "diff" || lower == "staged" {
        let mut args = vec!["-C".to_string(), root.to_string_lossy().to_string(), "diff".into(), "--no-color".into(), "--no-ext-diff".into()];
        if lower == "staged" {
            args.push("--cached".into());
        }
        return match std::process::Command::new("git").args(&args).output() {
            Ok(output) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                if stdout.trim().is_empty() {
                    json!({"ok": true, "label": format!("@{lower}"), "content": "(no changes)"})
                } else {
                    json!({"ok": true, "label": format!("@{lower}"), "content": truncate_text(stdout.trim_end(), MAX_CONTEXT_CHARS)})
                }
            }
            _ => json!({"ok": false, "label": format!("@{lower}"), "error": "Not a git repository or git diff failed."}),
        };
    }
    if lower.starts_with("folder:") {
        let dir = reference[7..].trim().trim_matches('/');
        let target = if dir.is_empty() { root.clone() } else { root.join(dir) };
        let Some(real) = real_inside(&root, &target) else {
            return json!({"ok": false, "label": format!("@{reference}"), "error": "Folder is outside the project."});
        };
        let files = walk_files(&real, 200);
        let total = walk_files(&real, MAX_INDEX_FILES).len();
        let mut lines: Vec<String> = files
            .iter()
            .map(|file| if dir.is_empty() { file.clone() } else { format!("{dir}/{file}") })
            .collect();
        if total > files.len() {
            lines.push(format!("… {} more files", total - files.len()));
        }
        return json!({
            "ok": true,
            "label": format!("@{reference}"),
            "content": if lines.is_empty() { "(empty folder)".into() } else { lines.join("\n") }
        });
    }
    let mut target = reference.to_string();
    let mut range: Option<(usize, usize)> = None;
    if let Some(rest) = lower.strip_prefix("file:") {
        let _ = rest;
        target = reference[5..].trim().to_string();
        let re = Regex::new(r"^(.*):(\d+)(?:-(\d+))?$").unwrap();
        if let Some(captures) = re.captures(&target) {
            let next_target = captures[1].to_string();
            let start = captures[2].parse::<usize>().unwrap_or(1).max(1);
            let end = captures
                .get(3)
                .and_then(|value| value.as_str().parse::<usize>().ok())
                .map(|value| value.max(start))
                .unwrap_or(start);
            target = next_target;
            range = Some((start, end));
        }
    }
    match read_text_file(&root, &target) {
        Ok((_, text)) => {
            let mut text = text;
            if let Some((start, end)) = range {
                let lines: Vec<&str> = text.split('\n').collect();
                let from = start.saturating_sub(1).min(lines.len());
                let to = end.min(lines.len());
                text = lines[from..to].join("\n");
            }
            let label = match range {
                Some((start, end)) if end != start => format!("@{target}:{start}-{end}"),
                Some((start, _)) => format!("@{target}:{start}"),
                None => format!("@{target}"),
            };
            json!({"ok": true, "label": label, "content": truncate_text(&text, MAX_CONTEXT_CHARS)})
        }
        Err(error) => {
            if !lower.starts_with("file:") {
                let candidate = root.join(&target);
                if let Some(real) = real_inside(&root, &candidate) {
                    if real.is_dir() {
                        return expand_context_ref(&root, &format!("folder:{target}"));
                    }
                }
            }
            json!({"ok": false, "label": format!("@{reference}"), "error": error})
        }
    }
}

// ─────────────────────────────── commands ────────────────────────────────

fn split_frontmatter(raw: &str) -> (BTreeMap<String, String>, String) {
    let text = raw.replace("\r\n", "\n");
    if !text.starts_with("---\n") {
        return (BTreeMap::new(), text);
    }
    let Some(end) = text[4..].find("\n---").map(|index| index + 4) else {
        return (BTreeMap::new(), text);
    };
    let header = &text[4..end];
    let mut body = text[end + 4..].to_string();
    if let Some(stripped) = body.strip_prefix('\n') {
        body = stripped.to_string();
    }
    let mut front = BTreeMap::new();
    for line in header.lines() {
        let trimmed = line.trim();
        let Some((key, value)) = trimmed.split_once(':') else { continue };
        let key = key.trim().to_lowercase();
        if key.is_empty() || !key.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
            continue;
        }
        let mut value = value.trim().to_string();
        if (value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\'')) {
            if value.len() >= 2 {
                value = value[1..value.len() - 1].to_string();
            }
        }
        front.insert(key, value);
    }
    (front, body)
}

fn valid_name(raw: &str) -> bool {
    let mut chars = raw.chars();
    let Some(first) = chars.next() else { return false };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) || raw.len() > 64 {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn plugin_bundle_dirs(project_root: &Path) -> Vec<PathBuf> {
    let root = project_root.join(".vibecoder/plugins");
    if !is_inside_real(project_root, &root) {
        return Vec::new();
    }
    let mut dirs = Vec::new();
    let Ok(entries) = fs::read_dir(&root) else { return dirs };
    let mut names: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect();
    names.sort();
    for dir in names {
        let name = basename(&dir);
        if !valid_name(&name) || !is_inside_real(project_root, &dir) {
            continue;
        }
        dirs.push(dir);
        if dirs.len() >= 50 {
            break;
        }
    }
    dirs
}

fn read_command_dir(dir: &Path, source: &str, containment_root: &Path, plugin: Option<&str>) -> Vec<Value> {
    if !is_inside_real(containment_root, dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut paths: Vec<PathBuf> = entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect();
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        if out.len() >= 100 {
            break;
        }
        let name = basename(&path);
        if !name.to_lowercase().ends_with(".md") {
            continue;
        }
        let Ok(metadata) = fs::metadata(&path) else { continue };
        if !metadata.is_file() || metadata.len() > 64 * 1024 {
            continue;
        }
        if !is_inside_real(dir, &path) {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else { continue };
        let fallback = name.trim_end_matches(".md").to_lowercase();
        if !valid_name(&fallback) {
            continue;
        }
        let (front, body) = split_frontmatter(&raw);
        let template = body.trim().to_string();
        if template.is_empty() {
            continue;
        }
        let description = front
            .get("description")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("Custom command /{fallback}"));
        let mut record = json!({
            "name": fallback,
            "description": description,
            "source": source,
            "template": template
        });
        if source == "plugin" {
            if let Some(plugin) = plugin {
                record["plugin"] = json!(plugin);
            }
        }
        out.push(record);
    }
    out
}

pub fn list_project_commands(project_root: &Path, store_dir: Option<&Path>) -> Vec<Value> {
    let mut by_name: BTreeMap<String, Value> = BTreeMap::new();
    for plugin_dir in plugin_bundle_dirs(project_root) {
        let plugin_id = basename(&plugin_dir);
        for command in read_command_dir(&plugin_dir.join("commands"), "plugin", &plugin_dir, Some(&plugin_id)) {
            let name = command["name"].as_str().unwrap_or("").to_string();
            by_name.entry(name).or_insert(command);
        }
    }
    for dir in [
        project_root.join(".opencode/commands"),
        project_root.join(".claude/commands"),
        project_root.join(".vibecoder/commands"),
    ] {
        for command in read_command_dir(&dir, "project", project_root, None) {
            let name = command["name"].as_str().unwrap_or("").to_string();
            by_name.insert(name, command);
        }
    }
    if let Some(store_dir) = store_dir {
        for command in read_command_dir(&store_dir.join("commands"), "user", store_dir, None) {
            let name = command["name"].as_str().unwrap_or("").to_string();
            by_name.insert(name, command);
        }
    }
    by_name.into_values().collect()
}

// ─────────────────────────────── agents ──────────────────────────────────

fn read_agent_dir(dir: &Path, source: &str, containment_root: &Path, plugin: Option<&str>) -> Vec<Value> {
    if !is_inside_real(containment_root, dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut paths: Vec<PathBuf> = entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect();
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        if out.len() >= 60 {
            break;
        }
        let entry_name = basename(&path);
        if !entry_name.to_lowercase().ends_with(".md") {
            continue;
        }
        let Ok(metadata) = fs::metadata(&path) else { continue };
        if !metadata.is_file() || metadata.len() > 64 * 1024 {
            continue;
        }
        if !is_inside_real(dir, &path) {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else { continue };
        let (front, _) = split_frontmatter(&content);
        let fallback = entry_name.trim_end_matches(".md").to_lowercase();
        let name = front
            .get("name")
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty())
            .unwrap_or(fallback);
        if !valid_name(&name) {
            continue;
        }
        let description = front
            .get("description")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "Custom subagent".into());
        let mut record = json!({
            "name": name,
            "description": description,
            "source": source,
            "path": path.to_string_lossy(),
            "content": content
        });
        if source == "plugin" {
            if let Some(plugin) = plugin {
                record["plugin"] = json!(plugin);
            }
        }
        out.push(record);
    }
    out
}

pub fn list_project_agents(project_root: &Path, store_dir: Option<&Path>) -> Vec<Value> {
    let mut by_name: BTreeMap<String, Value> = BTreeMap::new();
    for plugin_dir in plugin_bundle_dirs(project_root) {
        let plugin_id = basename(&plugin_dir);
        for agent in read_agent_dir(&plugin_dir.join("agents"), "plugin", &plugin_dir, Some(&plugin_id)) {
            let name = agent["name"].as_str().unwrap_or("").to_string();
            by_name.entry(name).or_insert(agent);
        }
    }
    if let Some(store_dir) = store_dir {
        for agent in read_agent_dir(&store_dir.join("agents"), "user", store_dir, None) {
            let name = agent["name"].as_str().unwrap_or("").to_string();
            by_name.insert(name, agent);
        }
    }
    for (dir, source) in [
        (project_root.join(".claude/agents"), "claude"),
        (project_root.join(".vibecoder/agents"), "project"),
    ] {
        for agent in read_agent_dir(&dir, source, project_root, None) {
            let name = agent["name"].as_str().unwrap_or("").to_string();
            by_name.insert(name, agent);
        }
    }
    by_name.into_values().collect()
}

pub fn default_agent_template(name: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: Focused subagent for {name}\ntools: read_file, list_directory, glob_files, grep_code, find_symbol\n---\nYou are a focused subagent. Work only on the task you are given and return a concise report.\n"
    )
}

pub fn write_project_agent(project_root: &Path, raw_name: &str, content: &str) -> Value {
    let name = raw_name.trim().to_lowercase();
    if !valid_name(&name) || name.len() > 64 {
        return json!({"ok": false, "error": "Agent name must match ^[a-z0-9][a-z0-9_-]{0,63}$."});
    }
    if content.len() > 64 * 1024 {
        return json!({"ok": false, "error": "Agent file is larger than 64 KB."});
    }
    let path = project_root.join(".vibecoder/agents").join(format!("{name}.md"));
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return json!({"ok": false, "error": "Could not save the agent definition."});
        }
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if fs::write(&tmp, content).is_err() || fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
        return json!({"ok": false, "error": "Could not save the agent definition."});
    }
    let (front, _) = split_frontmatter(content);
    let description = front
        .get("description")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Custom subagent".into());
    json!({"ok": true, "agent": {
        "name": name,
        "description": description,
        "source": "project",
        "path": path.to_string_lossy(),
        "content": content
    }})
}

// ─────────────────────────────── plugins & skills ────────────────────────

pub fn list_project_plugins(project_root: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    for dir in plugin_bundle_dirs(project_root) {
        let id = basename(&dir);
        let manifest_path = dir.join("plugin.json");
        let manifest: Value = if is_inside_real(&dir, &manifest_path)
            && fs::metadata(&manifest_path).map(|m| m.is_file() && m.len() <= 128 * 1024).unwrap_or(false)
        {
            fs::read_to_string(&manifest_path)
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let name = manifest
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&id)
            .to_string();
        let description = manifest
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let count_md = |sub: &str| -> usize {
            let dir = dir.join(sub);
            if !is_inside_real(project_root, &dir) {
                return 0;
            }
            fs::read_dir(&dir)
                .map(|entries| {
                    entries
                        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                        .filter(|path| {
                            basename(path).to_lowercase().ends_with(".md")
                                && is_inside_real(&dir, path)
                                && fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
                        })
                        .count()
                })
                .unwrap_or(0)
        };
        let skills_dir = dir.join("skills");
        let skills = if is_inside_real(project_root, &skills_dir) {
            fs::read_dir(&skills_dir)
                .map(|entries| {
                    entries
                        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                        .filter(|path| {
                            if !path.is_dir() || !is_inside_real(&skills_dir, path) {
                                return false;
                            }
                            let file = path.join("SKILL.md");
                            is_inside_real(path, &file) && file.is_file()
                        })
                        .count()
                })
                .unwrap_or(0)
        } else {
            0
        };
        let count_array = |key: &str| manifest.get(key).and_then(Value::as_array).map(Vec::len).unwrap_or(0);
        out.push(json!({
            "id": id,
            "name": name,
            "description": description,
            "path": dir.to_string_lossy(),
            "commands": count_md("commands"),
            "agents": count_md("agents"),
            "skills": skills,
            "hooks": count_array("hooks"),
            "mcp": count_array("mcp"),
            "tools": count_array("tools")
        }));
    }
    out
}

pub fn create_project_skill(project_root: &Path, raw_name: &str, description: Option<&str>) -> Value {
    let name = raw_name.trim().to_lowercase();
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .split('-')
            .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit()));
    if !valid {
        return json!({"ok": false, "error": "Skill name must be lowercase letters/digits separated by single hyphens."});
    }
    let desc = description.map(str::trim).filter(|value| !value.is_empty()).map(str::to_string).unwrap_or_else(|| format!("Reusable workflow for {name}"));
    let content = format!("---\nname: {name}\ndescription: {desc}\n---\n\n# {name}\n\nDescribe when to use this skill and the exact steps to follow.\n");
    let dir = project_root.join(".vibecoder/skills").join(&name);
    let path = dir.join("SKILL.md");
    if let Err(error) = fs::create_dir_all(&dir) {
        return json!({"ok": false, "error": format!("Could not create the skill: {error}")});
    }
    match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            use std::io::Write;
            if file.write_all(content.as_bytes()).is_err() {
                return json!({"ok": false, "error": "Could not create the skill."});
            }
            json!({"ok": true, "path": path.to_string_lossy(), "name": name})
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            json!({"ok": false, "error": "A skill with that name already exists."})
        }
        Err(_) => json!({"ok": false, "error": "Could not create the skill."}),
    }
}

// ─────────────────────────────── diagnostics ─────────────────────────────

pub async fn run_project_diagnostics(project_root: &Path) -> Value {
    let started = Instant::now();
    let root = project_root.to_path_buf();
    let tsc = root.join("node_modules/.bin/tsc");
    if !root.join("tsconfig.json").exists() || !tsc.exists() {
        let mut report = json!({
            "ok": true,
            "command": Value::Null,
            "diagnostics": [],
            "durationMs": started.elapsed().as_millis() as u64
        });
        if root.join("tsconfig.json").exists() && !tsc.exists() {
            report["error"] = json!("TypeScript is not installed in this project (node_modules/.bin/tsc).");
        }
        return report;
    }
    let mut command = Command::new(&tsc);
    command
        .args(["--noEmit", "--pretty", "false", "--incremental", "false"])
        .current_dir(&root)
        .env("FORCE_COLOR", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = match tokio::time::timeout(Duration::from_secs(20), command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            return json!({
                "ok": false,
                "command": "tsc --noEmit",
                "diagnostics": [],
                "error": format!("TypeScript check failed: {error}").chars().take(300).collect::<String>(),
                "durationMs": started.elapsed().as_millis() as u64
            })
        }
        Err(_) => {
            return json!({
                "ok": false,
                "command": "tsc --noEmit",
                "diagnostics": [],
                "error": "TypeScript check timed out.",
                "durationMs": started.elapsed().as_millis() as u64
            })
        }
    };
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let re = Regex::new(r"^(.+?)\((\d+),(\d+)\):\s+(error|warning)\s+(TS\d+):\s+(.*)$").unwrap();
    let mut diagnostics = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let real_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    for raw_line in combined.lines() {
        let Some(captures) = re.captures(raw_line.trim_end()) else { continue };
        let file_raw = &captures[1];
        let abs = root.join(file_raw);
        let real = fs::canonicalize(&abs).unwrap_or(abs);
        let rel = real.strip_prefix(&real_root).ok().map(|path| path.to_string_lossy().replace('\\', "/"));
        let file = rel.unwrap_or_else(|| file_raw.to_string());
        let line = captures[2].parse::<u32>().unwrap_or(0);
        let column = captures[3].parse::<u32>().unwrap_or(0);
        let severity = if &captures[4] == "warning" { "warning" } else { "error" };
        let source = captures[5].to_string();
        let message = captures[6].trim().to_string();
        let key = format!("{file}:{line}:{column}:{message}");
        if !seen.insert(key) {
            continue;
        }
        diagnostics.push(json!({
            "file": file,
            "line": line,
            "column": column,
            "severity": severity,
            "message": message,
            "source": source
        }));
        if diagnostics.len() >= 200 {
            break;
        }
    }
    if output.status.success() || !diagnostics.is_empty() {
        return json!({
            "ok": true,
            "command": "tsc --noEmit",
            "diagnostics": diagnostics,
            "durationMs": started.elapsed().as_millis() as u64
        });
    }
    json!({
        "ok": false,
        "command": "tsc --noEmit",
        "diagnostics": [],
        "error": combined.lines().find(|line| !line.trim().is_empty()).unwrap_or("TypeScript check failed").chars().take(300).collect::<String>(),
        "durationMs": started.elapsed().as_millis() as u64
    })
}

// ─────────────────────────────── search ──────────────────────────────────

fn text_from_value(value: &Value, depth: usize) -> String {
    if depth > 5 {
        return String::new();
    }
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(|item| text_from_value(item, depth + 1)).filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n"),
        Value::Object(map) => map
            .iter()
            .filter(|(key, _)| !["id", "timestamp", "kind", "turnId", "status"].contains(&key.as_str()))
            .map(|(_, value)| text_from_value(value, depth + 1))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn snippet_around(text: &str, needle: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = flat.to_lowercase();
    let Some(byte_index) = lower.find(needle) else {
        return flat.chars().take(140).collect();
    };
    let char_vec: Vec<char> = flat.chars().collect();
    // Convert byte index to char index safely.
    let char_index = flat[..byte_index].chars().count();
    let needle_chars = needle.chars().count();
    let start = char_index.saturating_sub(48);
    let end = (char_index + needle_chars + 92).min(char_vec.len());
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < char_vec.len() { "…" } else { "" };
    format!("{prefix}{}{suffix}", char_vec[start..end].iter().collect::<String>())
}

pub fn search_conversations(store: &WorkspaceStore, raw_query: &str) -> Vec<Value> {
    let query = raw_query.trim().to_lowercase();
    if query.chars().count() < 2 || query.chars().count() > 200 {
        return Vec::new();
    }
    let mut sessions = store.read_sessions();
    sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let mut results = Vec::new();
    for session in sessions {
        if results.len() >= 10 {
            break;
        }
        let Some(conversation) = store.read_conversation(&session.id) else { continue };
        for block in &conversation.blocks {
            let text = text_from_value(block, 0);
            if text.is_empty() || !text.to_lowercase().contains(&query) {
                continue;
            }
            let mut result = json!({
                "sessionId": session.id,
                "title": session.title,
                "updatedAt": session.updated_at,
                "snippet": snippet_around(&text, &query)
            });
            if let Some(block_id) = block.get("id").and_then(Value::as_str) {
                result["blockId"] = json!(block_id);
            }
            if let Some(turn_id) = block.get("turnId").and_then(Value::as_str) {
                result["turnId"] = json!(turn_id);
            }
            results.push(result);
            break;
        }
    }
    results
}

// ─────────────────────────────── export ──────────────────────────────────

fn redact_secrets(text: &str) -> String {
    let patterns = [
        (r"(\bBearer\s+)[A-Za-z0-9._~+/-]{16,}=*", "$1[REDACTED:bearer]"),
        (r"\bsk-(?:(?:proj|ant|live)-)?[A-Za-z0-9_-]{16,}\b", "[REDACTED:api-key]"),
        (r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b", "[REDACTED:github-token]"),
        (r"\bxox[abeprs]-[A-Za-z0-9-]{10,}\b", "[REDACTED:slack-token]"),
        (r"https://hooks\.slack\.com/services/[A-Za-z0-9/_-]+", "[REDACTED:slack-webhook]"),
        (r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", "[REDACTED:aws-access-key]"),
        (r"\bAIza[0-9A-Za-z_-]{35}\b", "[REDACTED:google-api-key]"),
    ];
    let mut output = text.to_string();
    for (pattern, replacement) in patterns {
        if let Ok(regex) = Regex::new(pattern) {
            output = regex.replace_all(&output, replacement).to_string();
        }
    }
    output
}

fn md_str(block: &Value, key: &str) -> String {
    block.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn md_num(block: &Value, key: &str) -> Option<f64> {
    block.get(key).and_then(Value::as_f64)
}

fn duration_label(ms: f64) -> String {
    if ms < 1000.0 {
        format!("{} ms", ms.round() as i64)
    } else if ms < 60_000.0 {
        format!("{:.1} s", ms / 1000.0)
    } else {
        let minutes = (ms / 60_000.0).floor() as i64;
        format!("{}m {}s", minutes, (ms / 1000.0 - minutes as f64 * 60.0).round() as i64)
    }
}

pub fn render_conversation_markdown(record: &SessionRecord, blocks: &[Value], project_name: Option<&str>) -> String {
    let exported_at = now_ms();
    let mut lines = vec![format!("# {}", record.title), String::new()];
    let project = project_name
        .map(str::to_string)
        .unwrap_or_else(|| record.project_root.split('/').filter(|part| !part.is_empty()).last().unwrap_or("project").to_string());
    let model = record.model_id.clone().unwrap_or_else(|| "model".to_string());
    let timestamp = chrono::DateTime::from_timestamp_millis(exported_at as i64)
        .map(|time| time.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();
    lines.push(format!("_{project} · {model} · {timestamp} UTC_"));
    lines.push(String::new());
    if let Some(worktree) = &record.worktree {
        lines.push(format!("_Worktree branch: `{}` from `{}`_", worktree.branch, worktree.base));
        lines.push(String::new());
    }
    for block in blocks {
        let kind = block.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "user" => {
                lines.push("## You".into());
                lines.push(String::new());
                lines.push(md_str(block, "content"));
                lines.push(String::new());
            }
            "assistant" => {
                let content = md_str(block, "content").trim().to_string();
                if !content.is_empty() {
                    lines.push(content);
                    lines.push(String::new());
                }
            }
            "thinking" => {
                let content = md_str(block, "content").trim().to_string();
                if content.is_empty() {
                    continue;
                }
                let summary = match md_num(block, "durationSeconds") {
                    Some(seconds) => format!("Thinking · {}s", seconds as i64),
                    None => "Thinking".into(),
                };
                lines.push(format!("<details><summary>{summary}</summary>"));
                lines.push(String::new());
                lines.push(content);
                lines.push(String::new());
                lines.push("</details>".into());
                lines.push(String::new());
            }
            "tool" => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                let state = block.get("state").and_then(Value::as_str).unwrap_or("ok");
                let ms = md_num(block, "durationMs");
                let mut head = format!("> Tool `{name}` · {state}");
                if let Some(ms) = ms {
                    head.push_str(&format!(" · {}", duration_label(ms)));
                }
                lines.push(head);
                let result = md_str(block, "resultContent").trim().to_string();
                if !result.is_empty() {
                    lines.push(">".into());
                    for line in result.lines() {
                        lines.push(format!("> {line}"));
                    }
                }
                lines.push(String::new());
            }
            "approval" => {
                let decision = block.get("decision").and_then(Value::as_str).unwrap_or("pending");
                let tool = md_str(block, "toolName");
                let command = md_str(block, "command");
                let suffix = if command.is_empty() { String::new() } else { format!(" — `{command}`") };
                lines.push(format!("> Approval · `{tool}` → **{decision}**{suffix}"));
                lines.push(String::new());
            }
            "question" => {
                let answer = md_str(block, "answer");
                lines.push(format!("> Question · {} → **{}**", md_str(block, "question"), if answer.is_empty() { "unanswered".into() } else { answer }));
                lines.push(String::new());
            }
            "footer" => {
                let prompt = md_num(block, "promptTokens").unwrap_or(0.0) as i64;
                let completion = md_num(block, "completionTokens").unwrap_or(0.0) as i64;
                let mut parts: Vec<String> = Vec::new();
                if let Some(ms) = md_num(block, "durationMs") {
                    parts.push(duration_label(ms));
                }
                parts.push(format!("{prompt}↑ {completion}↓"));
                if let Some(rate) = md_num(block, "tokPerSecond") {
                    parts.push(format!("{rate:.1} tok/s"));
                }
                if let Some(model) = block.get("model").and_then(Value::as_str).filter(|value| !value.is_empty()) {
                    parts.push(model.to_string());
                }
                lines.push("---".into());
                lines.push(format!("_{}_", parts.join(" · ")));
                lines.push(String::new());
            }
            "error" => {
                lines.push(format!("> **Error** · {}", md_str(block, "description")));
                lines.push(String::new());
            }
            "compaction" => {
                lines.push(format!("> Compaction · {} messages summarised", md_num(block, "droppedMessages").unwrap_or(0.0) as i64));
                lines.push(String::new());
            }
            "diff" => {
                lines.push(format!("**Diff · {}**", md_str(block, "path")));
                lines.push(String::new());
                lines.push("```diff".into());
                lines.push(md_str(block, "text").trim_end_matches('\n').to_string());
                lines.push("```".into());
                lines.push(String::new());
            }
            "build-guard" => {
                let reason = md_str(block, "reason");
                let suffix = if reason.is_empty() { String::new() } else { format!(" — {reason}") };
                lines.push(format!("> Build guard · {}{suffix}", md_str(block, "status")));
                lines.push(String::new());
            }
            _ => {}
        }
    }
    let joined = lines.join("\n");
    let collapsed = Regex::new(r"\n{3,}").unwrap().replace_all(&joined, "\n\n").to_string();
    format!("{}\n", redact_secrets(collapsed.trim_end()))
}

// ─────────────────────────────── attachments ─────────────────────────────

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    let header = hex::encode(bytes.iter().take(12).copied().collect::<Vec<_>>());
    if header.starts_with("89504e470d0a1a0a") {
        return Some("image/png");
    }
    if header.starts_with("ffd8ff") {
        return Some("image/jpeg");
    }
    if header.starts_with("47494638") {
        return Some("image/gif");
    }
    if header.starts_with("52494646") && header.len() >= 24 && &header[16..24] == "57454250" {
        return Some("image/webp");
    }
    if header.len() >= 28 {
        let brand = &header[16..24];
        if ["68656963", "68656978", "6d696631"].contains(&&brand[..8]) || brand.starts_with("686569") {
            return Some("image/heic");
        }
    }
    if header.starts_with("49492a00") || header.starts_with("4d4d002a") {
        return Some("image/tiff");
    }
    if header.starts_with("424d") && bytes.len() > 26 {
        let declared = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]) as usize;
        if declared == bytes.len() {
            return Some("image/bmp");
        }
    }
    None
}

fn save_image_bytes(store_dir: &Path, bytes: &[u8], mime: &str, raw_name: Option<&str>) -> Value {
    let ext = match mime.to_lowercase().as_str() {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/heic" => ".heic",
        "image/heif" => ".heif",
        "image/bmp" => ".bmp",
        "image/tiff" => ".tiff",
        _ => return json!({"ok": false, "error": "Unsupported image type."}),
    };
    if bytes.is_empty() {
        return json!({"ok": false, "error": "Empty image."});
    }
    if bytes.len() > MAX_CLIPBOARD_BYTES {
        return json!({"ok": false, "error": "Image is larger than 12 MB."});
    }
    let stem_source = raw_name.unwrap_or("pasted-image");
    let stem: String = stem_source
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(stem_source)
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') { ch } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(60)
        .collect();
    let stem = if stem.is_empty() { "pasted-image".to_string() } else { stem };
    let name = format!("{stem}{ext}");
    let dir = store_dir.join("attachments");
    if fs::create_dir_all(&dir).is_err() {
        return json!({"ok": false, "error": "Could not save the image attachment."});
    }
    let path = dir.join(format!("{}-{}-{}", now_ms(), &uuid::Uuid::new_v4().simple().to_string()[..8], name));
    match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            use std::io::Write;
            if file.write_all(bytes).is_err() {
                return json!({"ok": false, "error": "Could not save the image attachment."});
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
            }
            json!({"ok": true, "path": path.to_string_lossy(), "name": name})
        }
        Err(_) => json!({"ok": false, "error": "Could not save the image attachment."}),
    }
}

pub fn save_image_attachment(store_dir: &Path, data_url: &str, raw_name: Option<&str>) -> Value {
    let Some(rest) = data_url.strip_prefix("data:") else {
        return json!({"ok": false, "error": "Unsupported image data."});
    };
    let Some((meta, data)) = rest.split_once(',') else {
        return json!({"ok": false, "error": "Unsupported image data."});
    };
    let mime = meta.trim_end_matches(";base64").to_string();
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
        return json!({"ok": false, "error": "Unsupported image data."});
    };
    save_image_bytes(store_dir, &bytes, &mime, raw_name)
}

pub enum AttachmentSource {
    Path(String),
    Bytes { name: String, bytes: Vec<u8> },
}

fn valid_plain_text(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    if text.chars().any(|ch| ch < ' ' && !matches!(ch, '\t' | '\r' | '\n' | '\x0c')) {
        return None;
    }
    Some(text.to_string())
}

/// Extract text from a document attachment. macOS `textutil` handles
/// doc/docx/rtf/odt/html natively; PDFs use `pdftotext` when installed.
/// Mirrors VibeCode2's sidecar extraction contract: any failure returns None
/// and the caller falls back to the honest bounded byte preview.
fn extract_document_text(path: &Path, format: &str) -> Option<String> {
    let (program, args): (&str, Vec<&str>) = match format {
        "doc" | "docx" | "rtf" | "odt" | "html" | "htm" => {
            ("textutil", vec!["-convert", "txt", "-stdout"])
        }
        "pdf" => ("pdftotext", vec!["-"]),
        _ => return None,
    };
    let mut command = std::process::Command::new(program);
    command.args(&args).arg(path).stdin(std::process::Stdio::null());
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

pub fn prepare_attachment(source: AttachmentSource, root: &Path, store_dir: &Path) -> Value {
    let (name, path_source, bytes_source) = match source {
        AttachmentSource::Path(path) => {
            let name = basename(Path::new(&path));
            (name, Some(path), None)
        }
        AttachmentSource::Bytes { name, bytes } => (basename(Path::new(&name)), None, Some(bytes)),
    };
    if name.trim().is_empty() || name.len() > 300 || name.contains('\0') {
        return json!({"error": "Invalid attachment name."});
    }
    let format = Path::new(&name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_lowercase())
        .unwrap_or_default();
    let image_extensions = ["png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "bmp", "tif", "tiff"];
    let documents = ["pdf", "doc", "docx", "rtf", "odt"];
    let read_limit = 4 * MAX_CONTEXT_CHARS;
    let (path_value, label, bytes, size, partial): (String, String, Vec<u8>, usize, bool) =
        if let Some(source_path) = path_source.as_ref() {
            let p = Path::new(source_path);
            if !p.is_absolute() || source_path.len() > 2000 || source_path.contains('\0') {
                return json!({"error": "Invalid attachment path."});
            }
            let path_value = source_path.clone();
            let mut label = name.clone();
            if let Ok(relative) = p.strip_prefix(root) {
                let rel = relative.to_string_lossy().to_string();
                if !rel.is_empty() && !rel.starts_with("..") {
                    label = rel;
                }
            }
            let Ok(metadata) = fs::symlink_metadata(p) else {
                return json!({"error": format!("{name}: could not read this attachment.")});
            };
            if metadata.is_dir() {
                let folder = expand_dropped_folder(source_path);
                if folder["ok"] != json!(true) {
                    return json!({"error": format!("{name}: could not list this folder.")});
                }
                return json!({
                    "kind": "folder",
                    "path": path_value,
                    "name": name,
                    "label": label,
                    "content": folder["content"].as_str().unwrap_or(""),
                    "detail": "Folder listing"
                });
            }
            if !metadata.is_file() {
                return json!({"error": format!("{name}: choose a regular file or folder.")});
            }
            let size = metadata.len() as usize;
            let full_for_doc = documents.contains(&format.as_str()) && size <= MAX_CLIPBOARD_BYTES;
            let to_read = if full_for_doc { size } else { size.min(read_limit) };
            let Ok(mut file) = fs::File::open(p) else {
                return json!({"error": format!("{name}: could not read this attachment.")});
            };
            if let Ok(opened) = file.metadata() {
                if opened.len() as usize != size {
                    return json!({"error": format!("{name}: file changed during selection.")});
                }
            }
            let mut bytes = vec![0u8; to_read];
            if file.read_exact(&mut bytes).is_err() {
                return json!({"error": format!("{name}: file changed during selection.")});
            }
            let partial = bytes.len() < size;
            (path_value, label, bytes, size, partial)
        } else {
            let bytes = bytes_source.unwrap_or_default();
            if bytes.len() > MAX_CLIPBOARD_BYTES {
                return json!({"error": format!("{name}: clipboard file exceeds 12 MB.")});
            }
            let size = bytes.len();
            (
                format!("clipboard:{}", uuid::Uuid::new_v4()),
                name.clone(),
                bytes,
                size,
                false,
            )
        };

    if let Some(mime) = image_mime(&bytes) {
        if size > 25 * 1024 * 1024 {
            return json!({"error": format!("{name}: images must be 25 MB or smaller.")});
        }
        if path_source.is_some() && image_extensions.contains(&format.as_str()) {
            return json!({"kind": "image", "path": path_value, "name": name, "label": label});
        }
        if bytes.len() != size {
            return json!({"error": format!("{name}: rename this image with a matching extension or reduce it to 12 MB.")});
        }
        let saved = save_image_bytes(store_dir, &bytes, mime, Some(&name));
        if saved["ok"] != json!(true) {
            return json!({"error": saved["error"].as_str().unwrap_or(&format!("Could not save {name}."))});
        }
        return json!({"kind": "image", "path": saved["path"], "name": name, "label": label});
    }

    let _ = partial;
    // Document formats: try native extraction before falling back to plain-text
    // or the byte preview (mirrors the sidecar's documentText path, including
    // the 12 MB extraction ceiling).
    if documents.contains(&format.as_str()) && size <= MAX_CLIPBOARD_BYTES {
        if let Some(extracted) = path_source.as_ref().and_then(|source| extract_document_text(Path::new(source), &format)) {
            let truncated = extracted.chars().count() > MAX_CONTEXT_CHARS;
            let mut content: String = extracted.chars().take(MAX_CONTEXT_CHARS).collect();
            if truncated {
                content.push_str("
[Remaining content omitted]");
            }
            return json!({
                "kind": "file",
                "path": path_value,
                "name": name,
                "label": label,
                "content": content,
                "detail": if truncated { "Extracted text · excerpt" } else { "Extracted text" }
            });
        }
    }
    if let Some(text) = valid_plain_text(&bytes) {
        let truncated = bytes.len() < size || text.chars().count() > MAX_CONTEXT_CHARS;
        let mut content: String = text.chars().take(MAX_CONTEXT_CHARS).collect();
        if truncated {
            content.push_str("\n[Remaining content omitted]");
        }
        return json!({
            "kind": "file",
            "path": path_value,
            "name": name,
            "label": label,
            "content": content,
            "detail": if truncated { "Text excerpt" } else { "Text" }
        });
    }

    let preview = &bytes[..bytes.len().min(512)];
    let detail = if documents.contains(&format.as_str()) {
        if size > MAX_CLIPBOARD_BYTES { "Over 12 MB · byte preview" } else { "No text extracted · byte preview" }
    } else {
        "Binary · byte preview"
    };
    json!({
        "kind": "file",
        "path": path_value,
        "name": name,
        "label": label,
        "content": format!("{} bytes. First {} bytes in hex:\n{}", size, preview.len(), hex::encode(preview)),
        "detail": detail
    })
}

pub fn export_markdown(store: &WorkspaceStore, session_id: &str) -> Option<(String, String)> {
    let session = store.read_sessions().into_iter().find(|session| session.id == session_id)?;
    let conversation = store.read_conversation(session_id);
    let blocks = conversation.map(|conversation| conversation.blocks).unwrap_or_default();
    let project_name = store
        .read_projects()
        .into_iter()
        .find(|project| project.id == session.project_id)
        .map(|project| project.name);
    let markdown = render_conversation_markdown(&session, &blocks, project_name.as_deref());
    Some((export_file_name(&session.title), markdown))
}

#[cfg(test)]
mod attachment_document_extraction {
    use super::*;

    #[test]
    fn rtf_attachment_extracts_text_via_textutil() {
        if !Path::new("/usr/bin/textutil").exists() {
            return; // not macOS; nothing to verify here
        }
        let temp = tempfile::tempdir().unwrap();
        let doc = temp.path().join("notes.rtf");
        fs::write(&doc, r"{\rtf1\ansi Hello from the document.}").unwrap();
        let result = prepare_attachment(
            AttachmentSource::Path(doc.to_string_lossy().to_string()),
            temp.path(),
            temp.path(),
        );
        assert_eq!(result["kind"], "file");
        assert_eq!(result["detail"], "Extracted text");
        assert!(result["content"].as_str().unwrap().contains("Hello from the document."));
    }

    #[test]
    fn extraction_helper_fails_closed_on_missing_paths_and_tools() {
        // A path that does not exist: extraction must return None (never fake text).
        assert!(extract_document_text(Path::new("/nonexistent/file.docx"), "docx").is_none());
        // An unsupported format is not extracted at all.
        assert!(extract_document_text(Path::new("/tmp"), "zip").is_none());
    }

    #[test]
    fn binary_without_document_format_falls_back_to_byte_preview() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("blob.bin");
        fs::write(&bin, [0u8, 1, 2, 0, 3, 4]).unwrap();
        let result = prepare_attachment(
            AttachmentSource::Path(bin.to_string_lossy().to_string()),
            temp.path(),
            temp.path(),
        );
        assert_eq!(result["kind"], "file");
        assert_eq!(result["detail"], "Binary · byte preview");
        assert!(result["content"].as_str().unwrap().contains("hex"));
    }

    #[test]
    fn plain_text_docx_bytes_extract_via_textutil_not_byte_preview() {
        // textutil honestly extracts readable text bytes from any file it can
        // read — including a fake docx whose content is plain text. The result
        // is genuine extracted content, not a fallback.
        if !Path::new("/usr/bin/textutil").exists() {
            return; // not macOS
        }
        let temp = tempfile::tempdir().unwrap();
        let doc = temp.path().join("readme.docx");
        fs::write(&doc, b"just plain words").unwrap();
        let result = prepare_attachment(
            AttachmentSource::Path(doc.to_string_lossy().to_string()),
            temp.path(),
            temp.path(),
        );
        assert_eq!(result["detail"], "Extracted text");
        assert!(result["content"].as_str().unwrap().contains("just plain words"));
    }
}
