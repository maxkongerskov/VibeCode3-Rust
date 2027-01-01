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
    /// Tool allowlist from frontmatter (`allowed-tools`). Empty = no extra
    /// session restriction; enforced in-session by the skill tool gate
    /// (last successful `load_skill` wins; not persisted) — Swift
    /// `DiscoveredSkill.allowedTools`.
    pub allowed_tools: Vec<String>,
}

/// Name of VibeCode's own packed computer-use skill (Swift
/// `EngineSkills.cuaDriverSkill.name`). Named `cua-driver` so it also
/// pre-empts a legacy full-registry skill of the same name from the user's
/// home; a project skill with the same name still wins.
pub const CUA_DRIVER_SKILL_NAME: &str = "cua-driver";

/// The packed cua-driver skill body, ported verbatim from Swift
/// `EngineSkills.cuaDriverSkill.body` (derived from the cua-driver skill
/// pack, MIT, tuned for the packed `apps`/`computer` MCP tools).
pub const CUA_DRIVER_SKILL_BODY: &str = r#"# cua-driver (packed MCP)

Use this when the user asks you to operate or automate a real Mac app through cua_driver.

1. Select the app and bring it visibly to the front with `apps`
   (`{"select":PID,"focus":true}` or `{"launch":"Name","focus":true}`), then observe with
   `computer({})`. Do not leave the target app behind other windows; you should be able to see
   the window change as you act. If `focus:true` is refused, tell the user visible control is blocked.
2. Include `"view": N` on every action call. Batch up to 12 known actions in `actions`.
   Prefer `{"click":{"point":[x,y]}}` using coordinates from the returned screenshot when the
   target is visually clear — this drives the visible agent cursor like a human. Use
   `{"click":{"row":N}}` or `{"click":{"name":"Exact label"}}` when a point is ambiguous or the
   window is newly opened/focused. Text: click/type at the field point or `insert` after focusing it.
3. Keyboard: `key` only supports enter, tab, escape, space, backspace, delete, home, end,
   pageup, pagedown, up, down, left, right. For shortcuts like New Note use an exact menu path:
   `{"menu":["File","New Note"]}`. `shortcut` only supports find, select_all, save, undo.
4. Pixel points: use `[x,y]` from the screenshot returned by that same view. Never multiply by
   Retina/screen scale, add window offsets, or reuse coordinates from an older view. For a
   smaller image request `max_width`/`format`, and trust the returned frame.
5. Never click an element whose row says `enabled=false`. Pick an enabled button/name or menu.
6. On failure, change strategy instead of repeating:
   - `element_disabled` -> use `click: {name}` or `menu`; if background delivery is refused,
     retry only when foreground input is allowed.
   - `point outside the latest action frame` -> take a fresh `computer({})` and use its returned
     coordinates, or switch to row/name/menu.
   - unsupported key -> use `menu` with the exact app menu path.
7. Verify at checkpoints with a fresh read (set `image_only` when you only need the tree or
   `query` to filter rows). Keep context small; do not dump full AX trees repeatedly.
8. Never run `cua-driver` via `run_shell` (CLI calls hang in the sandbox). Use only the
   `cua_driver__*` MCP tools. If they are not in your tool list, Computer Use is disabled for
   this chat — tell the user to enable Settings → Computer.
9. Stay in the GUI for GUI-only tasks; do not try AppleScript in a sandboxed shell unless the
   user explicitly permits non-GUI automation. Stop when the requested postcondition is verified.
"#;

/// The built-in packed cua-driver skill (Swift `EngineSkills.cuaDriverSkill`
/// with `source: .bundled`, `fileURL: nil`). `file_path` is empty like the
/// Swift's nil URL — `format_loaded_skill` then renders the `bundled:<name>`
/// source AgentCore's `formatSkillMessage` shows.
pub fn packed_cua_driver_skill() -> DiscoveredSkill {
    DiscoveredSkill {
        name: CUA_DRIVER_SKILL_NAME.to_string(),
        description: "Drive a native GUI app through the cua_driver MCP tools (apps, computer) using fresh views, row/name actions, menus, and returned-frame coordinates.".to_string(),
        body: CUA_DRIVER_SKILL_BODY.to_string(),
        file_path: PathBuf::new(),
        scope: SkillScope::Bundled,
        model_invocable: true,
        managed: false,
        allowed_tools: Vec::new(),
    }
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

fn scan_root(
    dir: &Path,
    scope: SkillScope,
    managed_root: Option<&Path>,
    out: &mut Vec<DiscoveredSkill>,
    seen: &mut HashSet<String>,
    skips: &mut Vec<String>,
) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    for skill_dir in dirs {
        let candidate = skill_dir.join("SKILL.md");
        // W10: a SKILL.md that exists but cannot be read (permissions,
        // invalid UTF-8) used to vanish from discovery with no trace — the
        // skill silently disappeared from every report. A directory with
        // no SKILL.md at all is not a skill and stays unreported.
        let text = match fs::read_to_string(&candidate) {
            Ok(text) => text,
            Err(error) => {
                if candidate.exists() {
                    let name = skill_dir
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    skips.push(format!(
                        "skill '{name}' at {} could not be read and was skipped from discovery: {error}",
                        candidate.display()
                    ));
                }
                continue;
            }
        };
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
            allowed_tools: parsed.allowed_tools,
        });
    }
}

struct ParsedSkill {
    name: String,
    description: String,
    body: String,
    disable_model_invocation: bool,
    allowed_tools: Vec<String>,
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
    let mut allowed_dash: Option<String> = None;
    let mut allowed_under: Option<String> = None;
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
                } else if value.is_empty() {
                    // YAML block list: `key:` followed by indented `- item`
                    // lines (Swift parseFrontmatterFields' empty-value
                    // branch — the Grok/Claude `allowed-tools:` format).
                    // Empty lines inside the block are consumed; a
                    // non-indented line closes it.
                    let mut items: Vec<String> = Vec::new();
                    while let Some(next) = lines.peek() {
                        let item_line = next.trim();
                        if item_line.is_empty() {
                            lines.next();
                            continue;
                        }
                        if !next.chars().next().is_some_and(char::is_whitespace) {
                            break;
                        }
                        if item_line.starts_with('-') {
                            let mut item = item_line
                                .trim_start_matches(|c: char| c == '-' || c.is_whitespace())
                                .to_string();
                            if (item.starts_with('"') && item.ends_with('"') && item.len() >= 2)
                                || (item.starts_with('\'')
                                    && item.ends_with('\'')
                                    && item.len() >= 2)
                            {
                                item = item[1..item.len() - 1].to_string();
                            }
                            if !item.is_empty() {
                                items.push(item);
                            }
                            lines.next();
                            continue;
                        }
                        break;
                    }
                    if !items.is_empty() {
                        value = items.join("\n");
                    }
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
                    "allowed-tools" => allowed_dash = Some(value.clone()),
                    "allowed_tools" => allowed_under = Some(value.clone()),
                    _ => {}
                }
            }
        }
    }

    // Swift `firstFrontmatterValue(fields, keys: ["allowed-tools",
    // "allowed_tools"])`: the first non-empty value among the alias keys
    // wins (a blank `allowed-tools:` falls through to `allowed_tools`),
    // then `parseAllowedTools` normalizes it into name list.
    let allowed_tools = match allowed_dash
        .as_deref()
        .filter(|raw| !raw.trim().is_empty())
        .or(allowed_under
            .as_deref()
            .filter(|raw| !raw.trim().is_empty()))
    {
        Some(raw) => parse_allowed_tools(raw),
        None => Vec::new(),
    };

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
        allowed_tools,
    }
}

/// Trimmed unique names from a skill's `allowed-tools`. `None` means no
/// extra session restriction (empty list). Does not add `load_skill`;
/// [`crate::skillgate::SkillToolGate::record`] unions that name when
/// storing (Swift `SkillDiscovery.sessionToolAllowlist`).
pub fn session_tool_allowlist(allowed_tools: &[String]) -> Option<HashSet<String>> {
    let mut seen = HashSet::new();
    for raw in allowed_tools {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        seen.insert(name.to_string());
    }
    if seen.is_empty() { None } else { Some(seen) }
}

/// `allowed-tools` as a YAML-ish list or comma/space-separated string
/// (Swift `SkillDiscovery.parseAllowedTools`): optional `[...]` brackets,
/// leading block-list dashes, surrounding quotes, `,`/`;`/newline/whitespace
/// separators; every part is trimmed and empty parts are dropped.
pub fn parse_allowed_tools(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    // Inline YAML list: [a, b] or - a\n- b (block already joined with \n).
    let text = if trimmed.starts_with('[') && trimmed.ends_with(']') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    text.split(|c: char| c == ',' || c == ';' || c == '\n' || c.is_whitespace())
        .filter_map(|part| {
            let mut out = part.trim();
            out = out.trim_start_matches(|c: char| c == '-' || c.is_whitespace());
            if (out.starts_with('"') && out.ends_with('"') && out.len() >= 2)
                || (out.starts_with('\'') && out.ends_with('\'') && out.len() >= 2)
            {
                out = &out[1..out.len() - 1];
            }
            let out = out.trim();
            if out.is_empty() {
                None
            } else {
                Some(out.to_string())
            }
        })
        .collect()
}

/// Discover model-visible skills in precedence order: worktree, project,
/// user-home roots, then the built-in packed CUA skill.
pub fn discover(project_root: &Path, worktree_root: Option<&Path>) -> Vec<DiscoveredSkill> {
    discover_with_cua(project_root, worktree_root, false)
}

/// [`discover`], with the packed cua-driver skill injected for sessions
/// whose `cua_driver` MCP server is enabled (Swift `EngineSkills.discover`
/// appends `cuaDriverSkill` after the project scan; `extraIndex` then
/// filters it by `includeCua`). The packed skill lands between the project
/// and user-home scans, mirroring the Swift precedence exactly:
/// - a project skill named `cua-driver` wins (it is discovered first);
/// - the packed body pre-empts a legacy full-registry copy in the user's
///   home (the name is already taken when the home scan runs).
pub fn discover_with_cua(
    project_root: &Path,
    worktree_root: Option<&Path>,
    include_cua: bool,
) -> Vec<DiscoveredSkill> {
    let (skills, skips) = discover_in(project_root, worktree_root, home_dir(), include_cua);
    // W10: an unreadable SKILL.md still cannot be offered, but the skip is
    // never silent — outside a session the trace goes to stderr (the
    // harness log); the engine's session entry point reports the same
    // skips on the session sink and in the capabilities report.
    for message in &skips {
        eprintln!("vibe-harness: {message}");
    }
    skills
}

/// [`discover_in`] over the real home directory, returning the skip
/// reasons alongside the skills — the engine's session entry points use
/// this to surface unreadable SKILL.md files (W10) on their own sink and
/// report instead of relying on stderr.
pub fn discover_in_public(
    project_root: &Path,
    worktree_root: Option<&Path>,
    include_cua: bool,
) -> (Vec<DiscoveredSkill>, Vec<String>) {
    discover_in(project_root, worktree_root, home_dir(), include_cua)
}

/// Test seam for [`discover_with_cua`]: the home roots come from the
/// caller, so precedence tests never touch the real `$HOME`. Also returns
/// the human-readable skip reasons for skills that exist but could not be
/// read (W10 — unreadable SKILL.md must leave a trace).
fn discover_in(
    project_root: &Path,
    worktree_root: Option<&Path>,
    home: Option<PathBuf>,
    include_cua: bool,
) -> (Vec<DiscoveredSkill>, Vec<String>) {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut skips = Vec::new();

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
            scan_root(
                &dir,
                SkillScope::Project,
                Some(root),
                &mut out,
                &mut seen,
                &mut skips,
            );
        }
    }

    // Built-in cua-driver skill (Swift inserts it right here in
    // `EngineSkills.discover`, after the project scan and before the home
    // scan, so project skills still win and legacy home copies don't).
    if include_cua && seen.insert(CUA_DRIVER_SKILL_NAME.to_string()) {
        out.push(packed_cua_driver_skill());
    }

    if let Some(home) = home.as_ref() {
        for segments in ROOT_SEGMENTS {
            let mut dir = home.clone();
            for segment in *segments {
                dir.push(segment);
            }
            scan_root(
                &dir,
                SkillScope::User,
                None,
                &mut out,
                &mut seen,
                &mut skips,
            );
        }
    }

    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    (out, skips)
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
    let invocable_total = skills.iter().filter(|skill| skill.model_invocable).count();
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
    for skill in &invocable {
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
    // W10: the index told the model "Do not invent names that are not
    // listed" while silently truncating at 40 entries — the omitted skills
    // stay loadable by guessed name. State the truncation honestly instead.
    if invocable_total > invocable.len() {
        lines.push(String::new());
        lines.push(format!(
            "({} of {} invocable skills listed; {} more omitted — call `load_skill` with an exact name even if it is not listed)",
            invocable.len(),
            invocable_total,
            invocable_total - invocable.len()
        ));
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
    // A packed (built-in) skill has no file; AgentCore's
    // `formatSkillMessage` renders nil URLs as `bundled:<name>`.
    let source = if skill.file_path.as_os_str().is_empty() {
        format!("bundled:{}", skill.name)
    } else {
        skill.file_path.display().to_string()
    };
    header.push_str(&format!("\nSource: {}\n\n---\n\n", source));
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

    fn write_skill(root: &Path, dir: &str, markdown: &str) {
        let skill_dir = root.join(format!(".vibecoder/skills/{dir}"));
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), markdown).unwrap();
    }

    #[test]
    fn parses_allowed_tools_comma_separated() {
        let temp = tempfile::tempdir().unwrap();
        write_skill(
            temp.path(),
            "gated",
            "---\nname: gated\ndescription: Limits tools\nallowed-tools: read_file, grep_code\n---\n\nBody.\n",
        );
        let skills = discover(temp.path(), None);
        let gated = skills.iter().find(|skill| skill.name == "gated").unwrap();
        assert_eq!(gated.allowed_tools, vec!["read_file".to_string(), "grep_code".to_string()]);
    }

    #[test]
    fn allowed_tools_missing_key_yields_empty_list() {
        let temp = tempfile::tempdir().unwrap();
        write_skill(temp.path(), "open", "---\nname: open\ndescription: Free\n---\n\nBody.\n");
        let skills = discover(temp.path(), None);
        let open = skills.iter().find(|skill| skill.name == "open").unwrap();
        assert!(open.allowed_tools.is_empty());
        assert_eq!(session_tool_allowlist(&open.allowed_tools), None);
    }

    #[test]
    fn allowed_tools_accepts_swift_parser_forms() {
        // Block list (Grok/Claude `allowed-tools:` + indented `- item`).
        let block = parse_allowed_tools("read_file\ngrep_code");
        assert_eq!(block, vec!["read_file".to_string(), "grep_code".to_string()]);
        // Inline YAML brackets.
        let brackets = parse_allowed_tools("[read_file, grep_code]");
        assert_eq!(brackets, vec!["read_file".to_string(), "grep_code".to_string()]);
        // Semicolons, quotes, dashes, blanks, dedup — same rules as Swift.
        let messy = parse_allowed_tools("\"read_file\"; 'grep_code' , -  write_file ,,  ");
        assert_eq!(
            messy,
            vec![
                "read_file".to_string(),
                "grep_code".to_string(),
                "write_file".to_string()
            ]
        );
        // Whitespace-only value parses to no restriction.
        assert!(parse_allowed_tools("   ").is_empty());
    }

    #[test]
    fn allowed_tools_block_list_frontmatter_parses_end_to_end() {
        let temp = tempfile::tempdir().unwrap();
        write_skill(
            temp.path(),
            "blocked",
            "---\nname: blocked\ndescription: Block list form\nallowed-tools:\n  - read_file\n  - grep_code\n---\n\nBody.\n",
        );
        let skills = discover(temp.path(), None);
        let blocked = skills.iter().find(|skill| skill.name == "blocked").unwrap();
        assert_eq!(blocked.allowed_tools, vec!["read_file".to_string(), "grep_code".to_string()]);
    }

    #[test]
    fn allowed_tools_dash_key_wins_and_blank_falls_through() {
        let temp = tempfile::tempdir().unwrap();
        // Both alias keys non-empty: `allowed-tools` has priority
        // (Swift firstFrontmatterValue key order).
        write_skill(
            temp.path(),
            "both",
            "---\nname: both\ndescription: Both keys\nallowed-tools: read_file\nallowed_tools: grep_code\n---\n\nBody.\n",
        );
        // A blank `allowed-tools:` falls through to `allowed_tools`.
        write_skill(
            temp.path(),
            "alias",
            "---\nname: alias\ndescription: Alias keys\nallowed-tools:\nallowed_tools: grep_code\n---\n\nBody.\n",
        );
        let skills = discover(temp.path(), None);
        let both = skills.iter().find(|skill| skill.name == "both").unwrap();
        assert_eq!(both.allowed_tools, vec!["read_file".to_string()]);
        let alias = skills.iter().find(|skill| skill.name == "alias").unwrap();
        assert_eq!(alias.allowed_tools, vec!["grep_code".to_string()]);
    }

    #[test]
    fn session_tool_allowlist_trims_dedupes_and_treats_blank_as_none() {
        let list = vec![
            " read_file ".to_string(),
            "read_file".to_string(),
            String::new(),
            "   ".to_string(),
        ];
        let mut expected = HashSet::new();
        expected.insert("read_file".to_string());
        assert_eq!(session_tool_allowlist(&list), Some(expected));
        assert_eq!(session_tool_allowlist(&[]), None);
        assert_eq!(
            session_tool_allowlist(&[String::new(), " \t ".to_string()]),
            None
        );
    }

    // ── packed cua-driver skill (Swift EngineSkills.cuaDriverSkill) ──

    #[test]
    fn packed_cua_skill_discovered_only_for_cua_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        // The home seam keeps the real $HOME (which may hold a legacy
        // cua-driver skill) out of the test.
        let empty_home = temp.path().join("home");
        std::fs::create_dir_all(&empty_home).unwrap();
        // CUA disabled (the default discovery path): no packed skill.
        let (without, _) = discover_in(&project, None, Some(empty_home.clone()), false);
        assert!(!without.iter().any(|skill| skill.name == CUA_DRIVER_SKILL_NAME));
        // CUA enabled: the packed skill appears with the verbatim body.
        let (with, _) = discover_in(&project, None, Some(empty_home), true);
        let packed = with
            .iter()
            .find(|skill| skill.name == CUA_DRIVER_SKILL_NAME)
            .expect("packed cua-driver skill discovered");
        assert_eq!(packed.body, CUA_DRIVER_SKILL_BODY);
        assert_eq!(packed.scope, SkillScope::Bundled);
        assert!(packed.model_invocable);
        assert!(!packed.managed);
        // Body text ported verbatim: distinctive lines survive intact.
        assert!(packed.body.contains("# cua-driver (packed MCP)"));
        assert!(packed.body.contains("Never run `cua-driver` via `run_shell`"));
        assert!(packed.body.contains("Stop when the requested postcondition is verified."));
        // The loaded rendering shows the bundled source, like AgentCore's
        // formatSkillMessage nil-URL path.
        let loaded = format_loaded_skill(packed, None);
        assert!(loaded.contains("Source: bundled:cua-driver"));
        assert!(loaded.contains(CUA_DRIVER_SKILL_BODY));
    }

    #[test]
    fn project_cua_skill_wins_and_user_home_copy_is_pre_empted() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir_all(project.join(".vibecoder/skills/cua-driver")).unwrap();
        fs::write(
            project.join(".vibecoder/skills/cua-driver/SKILL.md"),
            "---\nname: cua-driver\ndescription: Project-local override\n---\nProject body.\n",
        )
        .unwrap();
        fs::create_dir_all(home.join(".vibecoder/skills/cua-driver")).unwrap();
        fs::write(
            home.join(".vibecoder/skills/cua-driver/SKILL.md"),
            "---\nname: cua-driver\ndescription: Legacy full-registry copy\n---\nLegacy body.\n",
        )
        .unwrap();

        // A project skill named cua-driver wins over the packed body.
        let (skills, _) = discover_in(&project, None, Some(home.clone()), true);
        assert_eq!(skills.iter().filter(|s| s.name == "cua-driver").count(), 1);
        let winner = skills.iter().find(|s| s.name == "cua-driver").unwrap();
        assert_eq!(winner.body, "Project body.\n");
        assert_eq!(winner.scope, SkillScope::Project);
        assert!(winner.managed);

        // Without a project copy the packed skill pre-empts the user's
        // legacy home copy of the same name.
        let bare = temp.path().join("bare");
        fs::create_dir_all(&bare).unwrap();
        let (skills, _) = discover_in(&bare, None, Some(home), true);
        assert_eq!(skills.iter().filter(|s| s.name == "cua-driver").count(), 1);
        let packed = skills.iter().find(|s| s.name == "cua-driver").unwrap();
        assert_eq!(packed.body, CUA_DRIVER_SKILL_BODY);
        assert_eq!(packed.scope, SkillScope::Bundled);
        // And with CUA disabled, the legacy home copy is the only one.
        let (skills, _) = discover_in(&bare, None, Some(temp.path().join("home")), false);
        let legacy = skills.iter().find(|s| s.name == "cua-driver").unwrap();
        assert_eq!(legacy.body, "Legacy body.\n");
    }

    // ── T15: atomic, locked SKILL.md toggles ──

    #[test]
    fn set_model_invocable_refuses_unterminated_frontmatter_and_preserves_file() {
        let temp = tempfile::tempdir().unwrap();
        let skill_dir = temp.path().join("torn");
        fs::create_dir_all(&skill_dir).unwrap();
        let skill_md = skill_dir.join("SKILL.md");
        // A file whose frontmatter opens with `---` but never closes it:
        // rewriting it used to wrap the whole text under a *second*
        // frontmatter block — a mangled user file. The toggle must refuse
        // and leave the file byte-identical instead.
        let torn = "---\nname: torn\ndescription: never closed\nbody without the closing delimiter\n";
        fs::write(&skill_md, torn).unwrap();
        let error = set_model_invocable(&skill_md, false).unwrap_err();
        assert!(
            error.contains("closing"),
            "the refusal must name the problem: {error}"
        );
        assert!(
            error.contains(skill_md.display().to_string().as_str()),
            "the refusal must name the file: {error}"
        );
        assert_eq!(
            fs::read_to_string(&skill_md).unwrap(),
            torn,
            "a refused toggle must leave the file untouched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn set_model_invocable_waits_for_the_cross_process_toggle_lock() {
        use std::sync::mpsc;
        use std::time::Duration;

        // Hold the toggle lock exactly the way a concurrent VibeCode
        // process (another session toggling a skill in the same project)
        // would: flock on the lock file beside SKILL.md.
        fn lock_path_for(skill_md: &Path) -> PathBuf {
            let mut name = skill_md
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            name.insert(0, '.');
            name.push_str(".lock");
            skill_md.with_file_name(name)
        }

        let temp = tempfile::tempdir().unwrap();
        let skill_dir = temp.path().join("locked");
        fs::create_dir_all(&skill_dir).unwrap();
        let skill_md = skill_dir.join("SKILL.md");
        fs::write(
            &skill_md,
            "---\nname: locked\ndescription: Lock demo\n---\nBody.\n",
        )
        .unwrap();

        let lock = {
            let lock = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(lock_path_for(&skill_md))
                .expect("open the toggle lock file");
            lock.lock().expect("test must hold the toggle lock");
            lock
        };

        let (tx, rx) = mpsc::channel();
        let toggle_path = skill_md.clone();
        let handle = std::thread::spawn(move || {
            set_model_invocable(&toggle_path, false).expect("toggle succeeds once the lock frees");
            tx.send(()).expect("report toggle completion");
        });

        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "the toggle must block while another process holds the lock"
        );
        drop(lock);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the toggle completes after the lock is released");
        handle.join().unwrap();
        let text = fs::read_to_string(&skill_md).unwrap();
        assert!(
            text.contains("disable-model-invocation: true"),
            "the blocked toggle applied after the lock freed: {text}"
        );
        // The atomic write leaves no temp-file residue in the skill dir.
        let leftovers: Vec<_> = fs::read_dir(&skill_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name != "SKILL.md" && !name.starts_with(".SKILL.md"))
            .collect();
        assert!(leftovers.is_empty(), "no tmp residue: {leftovers:?}");
    }

    // ── W10: the model-facing index must not silently truncate ──

    #[test]
    fn index_block_states_when_invocable_skills_were_truncated() {
        let skill = |name: &str| DiscoveredSkill {
            name: name.to_string(),
            description: format!("Skill {name}"),
            body: String::new(),
            file_path: PathBuf::new(),
            scope: SkillScope::Project,
            model_invocable: true,
            managed: true,
            allowed_tools: Vec::new(),
        };
        let skills: Vec<DiscoveredSkill> = (0..45)
            .map(|index| skill(&format!("skill-{index:02}")))
            .collect();
        let block = index_block(&skills, false).expect("index block exists");
        let listed = block.lines().filter(|line| line.starts_with("- `skill-")).count();
        assert_eq!(listed, 40, "the cap itself is unchanged: {block}");
        assert!(
            block.contains("45"),
            "the block must state the real invocable count: {block}"
        );
        assert!(
            block.contains("omitted"),
            "the block must say entries were omitted: {block}"
        );
        // Below the cap nothing is omitted and the notice must not appear.
        let small = index_block(&skills[..39], false).expect("index block exists");
        assert!(!small.contains("omitted"), "no truncation notice below the cap");
    }
}

/// Persist a skill's model-invocation switch in its SKILL.md frontmatter.
/// Enabling removes the disable key; disabling writes `true`.
///
/// T15: two sessions on one project can toggle the same skill, and a crash
/// mid-write used to truncate the file the skill is discovered from (a
/// truncated SKILL.md silently disappears from discovery). The rewrite is
/// therefore serialized across processes with an advisory `File::lock` on
/// a `.lock` file beside the skill (the same std-only pattern the
/// checkpoint store uses — flock/LockFileEx auto-releases on process
/// death, so a crash cannot leave the lock held) and lands through a
/// tmp+rename atomic write, so readers only ever see a complete file.
pub fn set_model_invocable(file_path: &Path, enabled: bool) -> Result<(), String> {
    // Serialize read→modify→write against other processes toggling the same
    // skill. Create (not truncate) so a concurrent holder's lock survives.
    let lock_name = format!(
        ".{}.lock",
        file_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "SKILL.md".to_string())
    );
    let lock_path = file_path.with_file_name(lock_name);
    let lock_file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| {
            format!(
                "could not open the skill toggle lock {}: {error}",
                lock_path.display()
            )
        })?;
    lock_file.lock().map_err(|error| {
        format!(
            "could not acquire the skill toggle lock {}: {error}",
            lock_path.display()
        )
    })?;
    // The OS lock is held for the whole read-modify-write cycle below;
    // dropping `lock_file` at scope end releases it.
    let _lock = lock_file;

    let text = fs::read_to_string(file_path).map_err(|error| {
        format!(
            "could not read {} before toggling its model invocation: {error}",
            file_path.display()
        )
    })?;
    let normalized = text.replace("\r\n", "\n");
    let (front, body) = if normalized.starts_with("---\n") {
        match normalized[4..].find("\n---") {
            Some(end) => {
                let front = normalized[4..4 + end].to_string();
                let body = normalized[4 + end + 4..].trim_start_matches('\n').to_string();
                (front, body)
            }
            // T15: a file whose frontmatter opens with `---` but never
            // closes it used to be re-wrapped under a *second* frontmatter
            // block — a mangled user file. Refuse instead; the caller
            // surfaces the refusal as a settings error.
            None => {
                return Err(format!(
                    "{} has a frontmatter opening `---` with no closing `---`; refusing to rewrite it (fix or remove the unterminated frontmatter, then toggle again)",
                    file_path.display()
                ))
            }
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
    write_atomic(file_path, &rebuilt).map_err(|error| {
        format!(
            "could not write {}: {error}",
            file_path.display()
        )
    })
}

/// Swift `String.write(atomically: true)` — temp file + rename (the same
/// pattern `memory.rs` uses for MEMORY.md): a crash mid-write can never
/// leave a truncated SKILL.md behind.
fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("md.tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, contents)?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(error)
        }
    }
}
