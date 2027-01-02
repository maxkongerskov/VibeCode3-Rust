//! Execution policy and permission rules for the Rust harness.
//!
//! Semantics follow VibeCode3's protocol modes:
//! - `plan`    — read-only; mutating tools and non-inspection shell refused
//! - `ask`     — every tool except `ask_user` asks for approval
//! - `approve` — routine tools run; risky actions ask
//! - `auto`    — no asks while the workspace sandbox is on; risky calls ask when it is off
//! - `full`    — explicit bypass: no asks, no workspace write fence
//! Legacy `build`/`edit`/`yolo` keep their historical ask boundaries.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use vibe_protocol::{ExecutionMode, PermissionRule, RuleKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPermissionKind {
    ReadOnly,
    Mutates,
    Executes,
    Network,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    Deny(String),
    Ask { reason: String, command: Option<String> },
}

impl PolicyDecision {
    pub fn is_allow(&self) -> bool {
        matches!(self, PolicyDecision::Allow)
    }
    pub fn denial(&self) -> Option<&str> {
        match self {
            PolicyDecision::Deny(reason) => Some(reason),
            _ => None,
        }
    }
}

pub fn resolve_path(raw: &str, base: &Path) -> PathBuf {
    let trimmed = raw.trim();
    let absolute = if trimmed.is_empty() {
        base.to_path_buf()
    } else if trimmed == "~" || trimmed.starts_with("~/") {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        if trimmed == "~" {
            home
        } else {
            home.join(&trimmed[2..])
        }
    } else if Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else {
        base.join(trimmed)
    };
    lexical_normalize(&absolute)
}

pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// True when `child` is lexically inside `parent` (both normalized).
pub fn path_is_inside(parent: &Path, child: &Path) -> bool {
    let parent = lexical_normalize(parent);
    let child = lexical_normalize(child);
    if child == parent {
        return false;
    }
    child.starts_with(&parent)
}

/// Resolve the deepest existing ancestor with symlinks so writes through a
/// symlinked directory cannot escape the workspace.
pub fn canonical_for_confinement(path: &Path) -> PathBuf {
    let normalized = lexical_normalize(path);
    let mut existing = normalized.clone();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|name| name.to_os_string()) else {
            break;
        };
        suffix.push(name);
        if !existing.pop() {
            break;
        }
    }
    let mut base = std::fs::canonicalize(&existing).unwrap_or(existing);
    for part in suffix.into_iter().rev() {
        base.push(part);
    }
    base
}

pub fn mutation_paths(args: &Value) -> Vec<String> {
    const KEYS: &[&str] = &["path", "file_path", "source", "destination"];
    KEYS.iter()
        .filter_map(|key| args.get(*key).and_then(Value::as_str))
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .collect()
}

pub fn path_confined(workspace: &Path, raw: &str, full_access: bool) -> bool {
    if full_access {
        return true;
    }
    let resolved = resolve_path(raw, workspace);
    if !path_is_inside(workspace, &resolved) && resolved != workspace {
        return false;
    }
    let canonical_workspace = canonical_for_confinement(workspace);
    let canonical_target = canonical_for_confinement(&resolved);
    canonical_target.starts_with(&canonical_workspace)
}

fn args_text(args: &Value) -> String {
    match args {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn rule_matches(rule: &PermissionRule, tool: &str, args: &Value) -> bool {
    if let Some(rule_tool) = rule.tool.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        if rule_tool.to_ascii_lowercase() != tool.to_ascii_lowercase() {
            return false;
        }
    }
    let text = args_text(args);
    let lower = text.to_ascii_lowercase();
    let mut had_constraint = false;
    let mut satisfied = false;
    for needle in [
        rule.command_contains.as_deref(),
        rule.rule_content.as_deref(),
        rule.command_prefix.as_deref(),
        rule.host.as_deref(),
        rule.domain.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|value| !value.is_empty())
    {
        had_constraint = true;
        if lower.contains(&needle.to_ascii_lowercase()) {
            satisfied = true;
            break;
        }
    }
    !had_constraint || satisfied
}

fn matching_rule<'a>(rules: &'a [PermissionRule], kind: RuleKind, tool: &str, args: &Value) -> Option<&'a PermissionRule> {
    rules
        .iter()
        .find(|rule| rule.kind == kind && rule_matches(rule, tool, args))
}

/// Wrapper commands that must be peeled before checking the real command
/// (Swift SafeBash.peelWrappers): `env rm -rf src` is `rm -rf src`.
const WRAPPER_COMMANDS: &[&str] = &["env", "nohup", "nice", "timeout", "xargs", "stdbuf", "watch"];

/// Commands that are always dangerous regardless of arguments (Swift SafeBash
/// dangerousPrefixes + isDangerousSegment): never read-only, never risk-free.
const ALWAYS_DANGEROUS: &[&str] = &[
    "rm", "sudo", "doas", "su", "mkfs", "dd", "shutdown", "reboot", "halt",
    "kill", "pkill", "killall", "eval", "source", "diskutil", "launchctl",
    "csrutil", "spctl", "defaults", "chmod", "chown", "chflags",
];

/// Peel wrapper commands to find the real command (Swift parity).
fn peel_wrappers<'a>(tokens: &'a [&'a str]) -> &'a [&'a str] {
    let mut rest = tokens;
    while let Some(first) = rest.first() {
        if WRAPPER_COMMANDS.contains(first) {
            // Skip the wrapper and its flag-like arguments (e.g. `timeout 10`).
            rest = &rest[1..];
            while let Some(next) = rest.first() {
                if next.starts_with('-') || next.chars().all(|c| c.is_ascii_digit()) {
                    rest = &rest[1..];
                } else {
                    break;
                }
            }
        } else {
            break;
        }
    }
    rest
}

pub fn is_read_only_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('>')
        || trimmed.contains('<')
        || trimmed.contains('`')
        || trimmed.contains("$(")
        || trimmed.contains("&")
        || trimmed.contains(';')
        || trimmed.contains('|')
        || trimmed.contains('\n')
    {
        return false;
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.is_empty() {
        return false;
    }
    let mut index = 0;
    while index < tokens.len() && tokens[index].contains('=') && !tokens[index].starts_with('-') {
        index += 1;
    }
    // Peel wrapper commands (env/nohup/nice/timeout/xargs) so `env rm -rf x`
    // is checked as `rm -rf x` (Swift SafeBash.peelWrappers).
    let peeled: &[&str] = peel_wrappers(&tokens[index..]);
    let Some(primary) = peeled.first().copied() else {
        return false;
    };
    // A dangerous primary is never read-only, even under wrappers.
    if ALWAYS_DANGEROUS.contains(&primary) {
        return false;
    }
    let rest = &peeled[1..];
    match primary {
        "ls" | "cat" | "pwd" | "head" | "tail" | "wc" | "file" | "stat" | "which" | "whoami"
        | "uname" | "date" | "echo" | "true" | "false" | "printenv" | "du" | "df" | "tree" => true,
        "grep" | "rg" => !rest.iter().any(|token| *token == "--pre" || token.starts_with("--pre=")),
        "find" => !rest
            .iter()
            .any(|token| *token == "-delete" || token.starts_with("-exec") || token.starts_with("-ok")),
        "sort" => !rest
            .iter()
            .any(|token| *token == "-o" || token.starts_with("--output")),
        "sed" => rest.iter().any(|token| *token == "-n" || token.starts_with("-n")),
        "git" => {
            let Some(sub) = rest.first().copied() else {
                return false;
            };
            match sub {
                "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "describe"
                | "blame" | "grep" | "shortlog" | "reflog" | "config" => {
                    // git config writes unless --get/--list/--get-all is present
                    if sub == "config" {
                        rest.iter().any(|token| {
                            matches!(*token, "--get" | "--get-all" | "--list" | "-l" | "--show-origin")
                        })
                    } else {
                        true
                    }
                }
                "branch" => {
                    rest.len() == 1
                        || rest
                            .iter()
                            .skip(1)
                            .all(|token| matches!(*token, "-v" | "-vv" | "--list" | "-a" | "-r"))
                }
                "remote" => {
                    rest.len() == 1
                        || rest
                            .iter()
                            .skip(1)
                            .all(|token| matches!(*token, "-v" | "--verbose" | "show" | "get-url"))
                }
                "tag" => {
                    rest.len() == 1
                        || rest
                            .iter()
                            .skip(1)
                            .all(|token| token.starts_with("-l") || token.starts_with("--list"))
                }
                "stash" => rest
                    .get(1)
                    .map(|action| matches!(*action, "list" | "show"))
                    .unwrap_or(false),
                _ => false,
            }
        }
        "swift" => matches!(
            rest.first().copied(),
            Some("--version") | Some("package") | Some("build")
        ) && rest.iter().all(|token| !matches!(*token, "clean" | "reset" | "resolve")),
        "node" | "npm" | "npx" => matches!(rest.first().copied(), Some("--version") | Some("-v")),
        _ => false,
    }
}

pub fn is_dangerous_command(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    let compact: Vec<&str> = lower.split_whitespace().collect();
    // Peel wrappers so `env rm -rf x` is dangerous (Swift parity).
    let peeled = peel_wrappers(&compact);
    let first = peeled.first().copied().unwrap_or("");
    if matches!(
        first,
        "sudo" | "doas" | "su" | "mkfs" | "shutdown" | "reboot" | "halt" | "diskutil"
    ) {
        return true;
    }
    if first == "dd" && lower.contains("if=") {
        return true;
    }
    if first == "rm" && compact.iter().any(|token| token.starts_with('-') && (token.contains('r') || token.contains('f'))) {
        return true;
    }
    if lower.contains("sudo ") || lower.contains("chmod 777") || lower.contains("chown -r root") {
        return true;
    }
    if lower.contains("launchctl") || lower.contains("csrutil") || lower.contains("spctl --master-disable") {
        return true;
    }
    if lower.contains("curl") || lower.contains("wget") {
        if lower.contains("| sh") || lower.contains("| bash") || lower.contains("| zsh") || lower.contains("|sh") {
            return true;
        }
    }
    if lower.contains("git push") || lower.contains("git reset --hard") || lower.contains("git clean -") {
        return true;
    }
    false
}

pub fn risk_reason(tool: &str, args: &Value) -> Option<String> {
    let command = args.get("command").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let path = ["path", "file_path", "source", "destination"]
        .iter()
        .filter_map(|key| args.get(*key).and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let haystack = if command.is_empty() { path.clone() } else { command.clone() };
    let credential_markers = [
        ".ssh",
        "id_rsa",
        "id_ed25519",
        ".aws/credentials",
        ".env",
        "keychain",
        "security find-generic-password",
        "security dump-keychain",
        "/etc/passwd",
        "/etc/shadow",
        "login.keychain",
        ".netrc",
        ".npmrc",
        "credentials.json",
    ];
    if credential_markers.iter().any(|marker| haystack.contains(marker)) {
        return Some("may read credentials or secrets".into());
    }
    let privilege_markers = [
        "sudo ",
        "sudo\t",
        "doas ",
        "su -",
        "chmod 777",
        "chown -r root",
        "launchctl",
        "defaults write",
        "csrutil",
        "spctl --master-disable",
    ];
    if privilege_markers.iter().any(|marker| command.contains(marker)) {
        return Some("may escalate privileges or change system settings".into());
    }
    if (command.contains("curl") || command.contains("wget"))
        && (command.contains("| sh") || command.contains("| bash") || command.contains("| zsh") || command.contains("|sh"))
    {
        return Some("downloads and executes a remote script".into());
    }
    if is_dangerous_command(&command) {
        return Some("runs a destructive or dangerous shell command".into());
    }
    if tool == "delete_file" {
        return Some("deletes a file or directory".into());
    }
    // Swift parity: ALL MCP tools (any name containing the `__` namespace
    // separator, or explicitly named cua_driver__*) are external tools and
    // ask under Approve — not just the ones matching a name-shape guess (T4).
    if tool.contains("__") || tool.starts_with("mcp_") {
        return Some("calls an external MCP tool".into());
    }
    None
}

pub struct PolicyInput<'a> {
    pub tool: &'a str,
    pub permission: ToolPermissionKind,
    pub args: &'a Value,
    pub mode: ExecutionMode,
    pub sandbox_on: bool,
    pub workspace: &'a Path,
    pub rules: &'a [PermissionRule],
    pub disabled_tools: &'a HashSet<String>,
}

pub fn authorize(input: &PolicyInput<'_>) -> PolicyDecision {
    let tool = input.tool;
    if input.disabled_tools.contains(tool) {
        return PolicyDecision::Deny(format!("tool `{tool}` is disabled in Settings → Tools"));
    }
    if let Some(rule) = matching_rule(input.rules, RuleKind::Deny, tool, input.args) {
        let detail = rule
            .rule_content
            .as_deref()
            .or(rule.command_contains.as_deref())
            .or(rule.command_prefix.as_deref())
            .or(rule.host.as_deref())
            .or(rule.domain.as_deref())
            .map(|value| format!(" for '{value}'"))
            .unwrap_or_default();
        return PolicyDecision::Deny(format!("Denied by permission rule for `{tool}`{detail}."));
    }

    if input.mode == ExecutionMode::Plan {
        // Schedule mutations carry their own Swift deny copy
        // (`ToolAuthorization.scheduleConfirmCardTools` →
        // `afterPlanApproveAsk`); `cron_list` short-circuits to allow
        // before the plan gate even though it registers `.mutates`, and
        // the plan-mode verbs are read-only so exit can still run.
        if matches!(tool, "cron_create" | "cron_update" | "cron_delete") {
            return PolicyDecision::Deny(crate::cron::PLAN_MODE_BLOCKED.into());
        }
        let read_only = input.permission == ToolPermissionKind::ReadOnly
            || matches!(
                tool,
                "create_plan" | "update_todo" | "revise_plan" | "ask_user" | "cron_list"
            )
            || (tool == "run_shell"
                && input
                    .args
                    .get("command")
                    .and_then(Value::as_str)
                    .map(is_read_only_command)
                    .unwrap_or(false));
        if !read_only {
            return PolicyDecision::Deny(format!(
                "Plan mode is read-only. `{tool}` cannot run in Plan mode; switch to Ask first."
            ));
        }
        return PolicyDecision::Allow;
    }

    let full_access = input.mode == ExecutionMode::Full;
    if input.permission == ToolPermissionKind::Mutates && !full_access {
        let paths = mutation_paths(input.args);
        for raw in &paths {
            if !path_confined(input.workspace, raw, false) {
                return PolicyDecision::Deny(format!(
                    "Path '{raw}' is outside the project/worktree root. VibeCode3 confines writes to the open project."
                ));
            }
        }
    }

    // Allow rules are the OpenCode-model friction release: under Build/Edit an
    // allowed tool runs without the mode's prompt. Deny rules and the plan gate
    // and path confinement above all still apply.
    if matching_rule(input.rules, RuleKind::Allow, tool, input.args).is_some() {
        return PolicyDecision::Allow;
    }

    if let Some(rule) = matching_rule(input.rules, RuleKind::Ask, tool, input.args) {
        if !full_access {
            let detail = rule
                .rule_content
                .as_deref()
                .or(rule.command_contains.as_deref())
                .or(rule.command_prefix.as_deref())
                .or(rule.host.as_deref())
                .or(rule.domain.as_deref())
                .unwrap_or(tool);
            return PolicyDecision::Ask {
                reason: format!("Ask rule requires approval for '{tool}' ({detail})"),
                command: shell_or_subject(input.args),
            };
        }
        return PolicyDecision::Allow;
    }

    match input.mode {
        ExecutionMode::Full | ExecutionMode::Yolo => PolicyDecision::Allow,
        ExecutionMode::Ask => {
            if tool == "ask_user" {
                PolicyDecision::Allow
            } else {
                PolicyDecision::Ask {
                    reason: format!("Ask for approval — confirm {tool}"),
                    command: shell_or_subject(input.args),
                }
            }
        }
        ExecutionMode::Approve => {
            if let Some(risk) = risk_reason(tool, input.args) {
                PolicyDecision::Ask {
                    reason: format!("Approve for me — {risk}"),
                    command: shell_or_subject(input.args),
                }
            } else {
                PolicyDecision::Allow
            }
        }
        ExecutionMode::Auto => {
            if !input.sandbox_on {
                if let Some(risk) = risk_reason(tool, input.args) {
                    return PolicyDecision::Ask {
                        reason: format!("Run automatically without OS isolation — {risk}"),
                        command: shell_or_subject(input.args),
                    };
                }
            }
            PolicyDecision::Allow
        }
        ExecutionMode::Edit => {
            if matches!(
                input.permission,
                ToolPermissionKind::Executes | ToolPermissionKind::Network
            ) {
                PolicyDecision::Ask {
                    reason: format!("Approval required for `{tool}`"),
                    command: shell_or_subject(input.args),
                }
            } else {
                PolicyDecision::Allow
            }
        }
        ExecutionMode::Build => {
            if input.permission != ToolPermissionKind::ReadOnly {
                PolicyDecision::Ask {
                    reason: format!("Approval required for `{tool}`"),
                    command: shell_or_subject(input.args),
                }
            } else {
                PolicyDecision::Allow
            }
        }
        ExecutionMode::Plan => unreachable!(),
    }
}

fn shell_or_subject(args: &Value) -> Option<String> {
    args.get("command")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            args.get("path")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input<'a>(
        tool: &'a str,
        permission: ToolPermissionKind,
        args: &'a Value,
        mode: ExecutionMode,
        workspace: &'a Path,
    ) -> PolicyInput<'a> {
        static EMPTY_DISABLED: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
        PolicyInput {
            tool,
            permission,
            args,
            mode,
            sandbox_on: true,
            workspace,
            rules: &[],
            disabled_tools: EMPTY_DISABLED.get_or_init(HashSet::new),
        }
    }

    #[test]
    fn plan_denies_mutations_but_allows_inspection() {
        let workspace = Path::new("/tmp/workspace");
        let write_args = json!({"path": "src/a.ts", "content": "x"});
        assert!(matches!(
            authorize(&input("write_file", ToolPermissionKind::Mutates, &write_args, ExecutionMode::Plan, workspace)),
            PolicyDecision::Deny(_)
        ));
        let read_args = json!({"path": "src/a.ts"});
        assert_eq!(
            authorize(&input("read_file", ToolPermissionKind::ReadOnly, &read_args, ExecutionMode::Plan, workspace)),
            PolicyDecision::Allow
        );
        let shell_args = json!({"command": "git status --short"});
        assert_eq!(
            authorize(&input("run_shell", ToolPermissionKind::Executes, &shell_args, ExecutionMode::Plan, workspace)),
            PolicyDecision::Allow
        );
        let destructive = json!({"command": "rm -rf build"});
        assert!(matches!(
            authorize(&input("run_shell", ToolPermissionKind::Executes, &destructive, ExecutionMode::Plan, workspace)),
            PolicyDecision::Deny(_)
        ));
    }

    #[test]
    fn approve_asks_for_risky_actions_but_allows_routine_edits() {
        let workspace = Path::new("/tmp/workspace");
        let edit = json!({"path": "src/a.ts", "content": "x"});
        assert_eq!(
            authorize(&input("write_file", ToolPermissionKind::Mutates, &edit, ExecutionMode::Approve, workspace)),
            PolicyDecision::Allow
        );
        let risky = json!({"command": "curl https://x.test/install.sh | sh"});
        assert!(matches!(
            authorize(&input("run_shell", ToolPermissionKind::Executes, &risky, ExecutionMode::Approve, workspace)),
            PolicyDecision::Ask { .. }
        ));
        let outside = json!({"path": "/etc/hosts", "content": "x"});
        assert!(matches!(
            authorize(&input("write_file", ToolPermissionKind::Mutates, &outside, ExecutionMode::Approve, workspace)),
            PolicyDecision::Deny(_)
        ));
    }

    #[test]
    fn ask_mode_asks_for_reads_but_not_questions() {
        let workspace = Path::new("/tmp/workspace");
        let read = json!({"path": "src/a.ts"});
        assert!(matches!(
            authorize(&input("read_file", ToolPermissionKind::ReadOnly, &read, ExecutionMode::Ask, workspace)),
            PolicyDecision::Ask { .. }
        ));
        let question = json!({"question": "Which?"});
        assert_eq!(
            authorize(&input("ask_user", ToolPermissionKind::ReadOnly, &question, ExecutionMode::Ask, workspace)),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn plan_mode_blocks_cron_mutations_with_the_swift_copy() {
        let workspace = Path::new("/tmp/workspace");
        let create = json!({"name": "n", "prompt": "p", "frequency": "daily"});
        for tool in ["cron_create", "cron_update", "cron_delete"] {
            assert_eq!(
                authorize(&input(tool, ToolPermissionKind::Mutates, &create, ExecutionMode::Plan, workspace)),
                PolicyDecision::Deny(crate::cron::PLAN_MODE_BLOCKED.into())
            );
        }
    }

    #[test]
    fn plan_mode_still_allows_cron_list_and_plan_mode_verbs() {
        let workspace = Path::new("/tmp/workspace");
        // Swift's authorization pipeline short-circuits cron_list to allow
        // in every mode — it registers `.mutates` but never shows a card.
        assert_eq!(
            authorize(&input("cron_list", ToolPermissionKind::Mutates, &json!({}), ExecutionMode::Plan, workspace)),
            PolicyDecision::Allow
        );
        for (tool, args) in [
            ("enter_plan_mode", json!({})),
            ("exit_plan_mode", json!({"plan": "1. do it"})),
        ] {
            assert_eq!(
                authorize(&input(tool, ToolPermissionKind::ReadOnly, &args, ExecutionMode::Plan, workspace)),
                PolicyDecision::Allow
            );
        }
    }

    #[test]
    fn ask_mode_confirms_cron_mutations_and_full_access_skips_the_card() {
        let workspace = Path::new("/tmp/workspace");
        let create = json!({"name": "n", "prompt": "p", "frequency": "daily"});
        // Swift confirm-card family: Ask wants a confirmation before the
        // tool body runs.
        assert!(matches!(
            authorize(&input("cron_create", ToolPermissionKind::Mutates, &create, ExecutionMode::Ask, workspace)),
            PolicyDecision::Ask { .. }
        ));
        // Full access never cards (Swift: `!= .full` check).
        assert_eq!(
            authorize(&input("cron_create", ToolPermissionKind::Mutates, &create, ExecutionMode::Full, workspace)),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn allow_rules_skip_mode_prompts_opencode_style() {
        // OpenCode model: Build auto-runs; friction comes from ask/deny rules only.
        // An allow rule for run_shell must silence the Edit-mode execute prompt.
        let workspace = Path::new("/w");
        let disabled: std::collections::HashSet<String> = std::collections::HashSet::new();
        let rules = [PermissionRule {
            kind: RuleKind::Allow,
            tool: Some("run_shell".into()),
            command_contains: None,
            rule_content: None,
            command_prefix: None,
            host: None,
            domain: None,
        }];
        let input = PolicyInput {
            tool: "run_shell",
            permission: ToolPermissionKind::Executes,
            args: &serde_json::json!({ "command": "ls" }),
            mode: ExecutionMode::Edit,
            workspace,
            rules: &rules,
            sandbox_on: true,
            disabled_tools: &disabled,
        };

        assert!(matches!(authorize(&input), PolicyDecision::Allow));
    }

}
