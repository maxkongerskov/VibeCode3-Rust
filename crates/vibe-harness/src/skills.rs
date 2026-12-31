//! Skill discovery and loading.
//!
//! VibeCode3 installs canonical skills under `~/.vibecoder/skills` and
//! mirrors them into peer roots (`.claude`, `.config/opencode`, ...). The
//! harness scans the same roots the Swift sidecar did, gives project-local
//! skills precedence, and exposes full instructions only through `load_skill`
//! (progressive disclosure keeps small-context models usable).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use vibe_protocol::SkillScope;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSkill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub file_path: PathBuf,
    pub scope: SkillScope,
    pub model_invocable: bool,
    pub managed: bool,
}

const ROOT_SEGMENTS: &[&[&str]] = &[
    &[".vibecoder", "skills"],
    &[".grok", "skills"],
    &[".claude", "skills"],
    &[".cursor", "skills"],
    &[".opencode", "skills"],
    &[".agents", "skills"],
    &[".config", "opencode", "skills"],
];

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn scan_root(dir: &Path, scope: SkillScope, managed_root: Option<&Path>, out: &mut Vec<DiscoveredSkill>, seen: &mut HashSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    for skill_dir in dirs {
        let candidate = skill_dir.join("SKILL.md");
        let Ok(text) = fs::read_to_string(&candidate) else { continue };
        let parsed = parse_skill_md(&text, &skill_dir);
        let key = parsed.name.to_lowercase();
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        let managed = managed_root
            .map(|root| candidate.starts_with(root))
            .unwrap_or(false);
        out.push(DiscoveredSkill {
            name: parsed.name,
            description: parsed.description,
            body: parsed.body,
            file_path: candidate,
            scope,
            model_invocable: !parsed.disable_model_invocation,
            managed,
        });
    }
}

struct ParsedSkill {
    name: String,
    description: String,
    body: String,
    disable_model_invocation: bool,
}

fn parse_skill_md(text: &str, dir: &Path) -> ParsedSkill {
    let fallback_name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("skill")
        .to_string();
    let normalized = text.replace("\r\n", "\n");
    let mut name = fallback_name;
    let mut description = String::new();
    let mut disable = false;
    let mut body = normalized.clone();

    if normalized.starts_with("---\n") {
        if let Some(end) = normalized[4..].find("\n---") {
            let front = &normalized[4..4 + end];
            let rest_start = 4 + end + 4;
            body = normalized[rest_start..]
                .trim_start_matches('\n')
                .to_string();
            let mut lines = front.lines().peekable();
            while let Some(line) = lines.next() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let Some((raw_key, raw_value)) = trimmed.split_once(':') else {
                    continue;
                };
                let key = raw_key.trim().to_ascii_lowercase();
                let mut value = raw_value.trim().to_string();
                if matches!(value.as_str(), ">" | "|" | ">-" | "|-" | ">+" | "|+") {
                    let folded = value.starts_with('>');
                    let mut parts = Vec::new();
                    while let Some(next) = lines.peek() {
                        if next.starts_with(' ') || next.starts_with('\t') {
                            parts.push(next.trim().to_string());
                            lines.next();
                        } else {
                            break;
                        }
                    }
                    value = if folded {
                        parts.join(" ")
                    } else {
                        parts.join("\n")
                    };
                } else if (value.starts_with('"') && value.ends_with('"'))
                    || (value.starts_with('\'') && value.ends_with('\''))
                {
                    if value.len() >= 2 {
                        value = value[1..value.len() - 1].to_string();
                    }
                }
                match key.as_str() {
                    "name" if !value.is_empty() => name = value,
                    "description" => description = value,
                    "disable-model-invocation" => {
                        disable = matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "1");
                    }
                    _ => {}
                }
            }
        }
    }

    if description.is_empty() {
        for line in body.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("<!--") {
                continue;
            }
            description = trimmed.chars().take(240).collect();
            break;
        }
    }

    ParsedSkill {
        name,
        description,
        body,
        disable_model_invocation: disable,
    }
}

/// Discover model-visible skills in precedence order: worktree, project,
/// user-home roots, then the built-in packed CUA skill.
pub fn discover(project_root: &Path, worktree_root: Option<&Path>) -> Vec<DiscoveredSkill> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(worktree) = worktree_root {
        if !roots.iter().any(|root| root == worktree) {
            roots.push(worktree.to_path_buf());
        }
    }
    if !roots.iter().any(|root| root == project_root) {
        roots.push(project_root.to_path_buf());
    }
    for root in &roots {
        for segments in ROOT_SEGMENTS {
            let mut dir = root.clone();
            for segment in *segments {
                dir.push(segment);
            }
            scan_root(&dir, SkillScope::Project, Some(root), &mut out, &mut seen);
        }
    }

    if let Some(home) = home_dir() {
        for segments in ROOT_SEGMENTS {
            let mut dir = home.clone();
            for segment in *segments {
                dir.push(segment);
            }
            scan_root(&dir, SkillScope::User, None, &mut out, &mut seen);
        }
    }

    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

pub fn find<'a>(skills: &'a [DiscoveredSkill], name: &str) -> Option<&'a DiscoveredSkill> {
    let needle = name.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    skills.iter().find(|skill| skill.name.to_lowercase() == needle)
}

/// Format the model-facing skill index. Small-context models get names only,
/// exactly like the sidecar's compact mode.
pub fn index_block(skills: &[DiscoveredSkill], compact: bool) -> Option<String> {
    let invocable: Vec<&DiscoveredSkill> = skills
        .iter()
        .filter(|skill| skill.model_invocable)
        .take(40)
        .collect();
    if invocable.is_empty() {
        return None;
    }
    let mut lines = if compact {
        vec![
            "# Available VibeCode3 skills".to_string(),
            "Call `load_skill` with an exact name before using it.".to_string(),
            String::new(),
        ]
    } else {
        vec![
            "# Available VibeCode3 skills".to_string(),
            "These skills are installed in VibeCode3. Call `load_skill` with the exact name to load full instructions before using them. Do not invent names that are not listed.".to_string(),
            String::new(),
        ]
    };
    for skill in invocable {
        if compact {
            lines.push(format!("- `{}`", skill.name));
        } else {
            let description = skill.description.split_whitespace().collect::<Vec<_>>().join(" ");
            let clipped: String = if description.chars().count() > 160 {
                let mut text: String = description.chars().take(159).collect();
                text.push('…');
                text
            } else {
                description
            };
            if clipped.is_empty() {
                lines.push(format!("- `{}`", skill.name));
            } else {
                lines.push(format!("- `{}`: {}", skill.name, clipped));
            }
        }
    }
    Some(lines.join("\n"))
}

pub fn format_loaded_skill(skill: &DiscoveredSkill, args: Option<&str>) -> String {
    let mut header = format!("# Skill: {}\n", skill.name);
    if !skill.description.is_empty() {
        header.push_str(&format!("\n{}\n", skill.description));
    }
    if let Some(args) = args.filter(|args| !args.trim().is_empty()) {
        header.push_str(&format!("\nArguments: {}\n", args.trim()));
    }
    header.push_str(&format!("\nSource: {}\n\n---\n\n", skill.file_path.display()));
    header.push_str(&skill.body);
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_and_gives_project_skills_precedence() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        let skill_dir = project.join(".vibecoder/skills/demo");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: >\n  A test skill\n  with folded text\ndisable-model-invocation: false\n---\n# Demo\n\nBody text.\n",
        )
        .unwrap();
        let skills = discover(project, None);
        let demo = skills.iter().find(|skill| skill.name == "demo").unwrap();
        assert_eq!(demo.description, "A test skill with folded text");
        assert!(demo.model_invocable);
        assert!(demo.body.contains("Body text."));
        assert!(demo.managed);
        let index = index_block(&skills, false).unwrap();
        assert!(index.contains("- `demo`: A test skill"));
    }
}

/// Persist a skill's model-invocation switch in its SKILL.md frontmatter.
/// Enabling removes the disable key; disabling writes `true`.
pub fn set_model_invocable(file_path: &Path, enabled: bool) -> Result<(), String> {
    let text = fs::read_to_string(file_path).map_err(|error| error.to_string())?;
    let normalized = text.replace("\r\n", "\n");
    let (front, body) = if normalized.starts_with("---\n") {
        match normalized[4..].find("\n---") {
            Some(end) => {
                let front = normalized[4..4 + end].to_string();
                let body = normalized[4 + end + 4..].trim_start_matches('\n').to_string();
                (front, body)
            }
            None => (String::new(), normalized.clone()),
        }
    } else {
        (String::new(), normalized.clone())
    };
    let mut lines: Vec<String> = front
        .lines()
        .filter(|line| {
            !line
                .trim()
                .to_ascii_lowercase()
                .starts_with("disable-model-invocation:")
        })
        .map(str::to_string)
        .collect();
    if !enabled {
        lines.push("disable-model-invocation: true".into());
    }
    let rebuilt = if lines.is_empty() && enabled && front.is_empty() {
        body.clone()
    } else {
        format!("---\n{}\n---\n{body}", lines.join("\n"))
    };
    fs::write(file_path, rebuilt).map_err(|error| error.to_string())
}
