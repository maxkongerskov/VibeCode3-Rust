//! Lightweight path/symbol index for code navigation.
//!
//! Port of AgentCore `CodeIndex/SymbolIndex.swift` plus the text-index half
//! of `LSP/CodeNavService.swift` that `FindSymbolTool` drives. The Swift
//! index is a grep-like substring scan over source files — there are no
//! symbol kinds, no on-disk index format and no incremental updates to
//! port: the index is built **on demand** on every query (Swift keeps no
//! cache; the early `maxResults` break bounds the walk) and this port keeps
//! that behavior.
//!
//! Languages AgentCore indexes (the extension set in `SymbolIndex.find`):
//! Swift, TypeScript/JavaScript (ts/tsx/js/jsx), Python, Rust, Go and
//! Objective-C (m/h). Hidden files and the `.build`, `node_modules` and
//! `DerivedData` trees are skipped.
//!
//! Honest deviation from the Swift strings: AgentCore's
//! `FindSymbolTool`/`CodeNavService` prefers a pooled SourceKit-LSP session
//! and labels results `backend: lsp` when it answers. This harness has no
//! language-server client, so every result is `backend: text-index`; the
//! honesty line says so instead of describing an LSP path that cannot occur
//! here. The result *shape* (header / `action:` / `backend:` / honesty /
//! `note:` / `path:line: [source] snippet` hits) is the Swift
//! `CodeNavResult.formatToolOutput` contract unchanged.

use std::fs;
use std::path::Path;

use walkdir::WalkDir;

/// Extensions whose files are scanned (Swift `SymbolIndex.find` exts set).
const INDEXED_EXTENSIONS: &[&str] = &[
    "swift", "ts", "tsx", "js", "jsx", "py", "rs", "go", "m", "h",
];

/// Directory fragments skipped wherever they appear in the path
/// (Swift `path.contains("/.build/")` and friends).
const SKIPPED_PATH_FRAGMENTS: &[&str] = &["/.build/", "/node_modules/", "/DerivedData/"];

/// Backend label for tool-facing output. Only this value is ever emitted
/// (Swift `CodeNavBackend.textIndex` — the `lsp` case has no Rust backend).
pub const CODE_NAV_BACKEND: &str = "text-index";

/// Short honesty line for models/users (always present in tool output).
/// Swift emits this on every find_symbol result; this is the honest
/// no-language-server variant (see the module docs).
pub const HONESTY_LINE: &str = "honesty: Not full IDE navigation. This harness has no language server; every hit is a SymbolIndex substring scan (backend=text-index, not semantic).";

/// Port of Swift `SymbolHit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolHit {
    pub path: String,
    /// 1-based line number.
    pub line: usize,
    /// Trimmed matching line (Swift trims whitespace).
    pub snippet: String,
}

/// Grep-like symbol search under `project_root` — no LSP required.
/// Port of `SymbolIndex.find(symbol:projectRoot:maxResults:)`.
///
/// The needle is matched as a case-sensitive substring on whole lines.
/// Empty needles and needles containing `..` are rejected (Swift guard).
/// Walking skips hidden entries, non-indexed extensions and the build
/// dependency trees, and stops as soon as `max_results` hits collect.
pub fn find_symbol_hits(symbol: &str, project_root: &Path, max_results: usize) -> Vec<SymbolHit> {
    let needle = symbol.trim();
    if needle.is_empty() || needle.contains("..") {
        return Vec::new();
    }
    let mut hits: Vec<SymbolHit> = Vec::new();
    for entry in WalkDir::new(project_root)
        .into_iter()
        // Swift `.skipsHiddenFiles` at every depth; the root itself is
        // always allowed so a hidden project path still scans.
        .filter_entry(|entry| entry.depth() == 0 || !is_hidden(entry))
    {
        if hits.len() >= max_results {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(extension) = path.extension().and_then(|raw| raw.to_str()) else {
            continue;
        };
        if !INDEXED_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()) {
            continue;
        }
        let path_text = path.to_string_lossy();
        if SKIPPED_PATH_FRAGMENTS
            .iter()
            .any(|fragment| path_text.contains(fragment))
        {
            continue;
        }
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for (index, line) in text.split('\n').enumerate() {
            if line.contains(needle) {
                hits.push(SymbolHit {
                    path: path_text.to_string(),
                    line: index + 1,
                    snippet: line.trim().to_string(),
                });
                if hits.len() >= max_results {
                    break;
                }
            }
        }
    }
    hits
}

fn is_hidden(entry: &walkdir::DirEntry) -> bool {
    entry
        .file_name()
        .to_str()
        .map(|name| name.starts_with('.'))
        .unwrap_or(false)
}

/// Port of Swift `CodeNavAction` (definition | references |
/// workspace_symbol) with its alias table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeNavAction {
    Definition,
    References,
    WorkspaceSymbol,
}

impl CodeNavAction {
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return Self::WorkspaceSymbol;
        };
        match raw.to_ascii_lowercase().as_str() {
            "definition" | "def" | "goto_definition" | "go_to_definition" => Self::Definition,
            "references" | "refs" | "find_references" => Self::References,
            "workspace_symbol" | "workspace-symbol" | "symbol" | "search" => Self::WorkspaceSymbol,
            _ => Self::WorkspaceSymbol,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Definition => "definition",
            Self::References => "references",
            Self::WorkspaceSymbol => "workspace_symbol",
        }
    }
}

/// Port of Swift `CodeNavHit` (source is always the text index here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeNavHit {
    pub path: String,
    /// 1-based line number.
    pub line: usize,
    pub snippet: String,
}

/// Port of Swift `CodeNavResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeNavResult {
    pub action: CodeNavAction,
    pub hits: Vec<CodeNavHit>,
    /// Always [`CODE_NAV_BACKEND`] in this harness.
    pub backend: &'static str,
    pub note: Option<String>,
}

impl CodeNavResult {
    /// Canonical tool-facing text (Swift `formatToolOutput`): always
    /// includes the `backend:` line and the honesty line, on the empty
    /// path as well.
    pub fn format_tool_output(&self, symbol: &str) -> String {
        let mut lines: Vec<String> = Vec::new();
        if self.hits.is_empty() {
            lines.push(format!("No hits for {symbol}"));
        } else {
            lines.push(format!("# Symbol hits for {symbol}"));
        }
        lines.push(format!("action: {}", self.action.as_str()));
        lines.push(format!("backend: {}", self.backend));
        lines.push(HONESTY_LINE.to_string());
        if let Some(note) = self.note.as_deref().filter(|note| !note.is_empty()) {
            lines.push(format!("note: {note}"));
        }
        if !self.hits.is_empty() {
            lines.push(String::new());
            for hit in &self.hits {
                lines.push(format!(
                    "{}:{}: [{}] {}",
                    hit.path, hit.line, self.backend, hit.snippet
                ));
            }
        }
        lines.join("\n")
    }
}

/// Navigate over the text index. Port of `CodeNavService.navigate` reduced
/// to its fallback path: this harness has no LSP client, so the answer is
/// always the SymbolIndex scan with `backend: text-index`.
///
/// `definition` prefers definition-looking lines (Swift
/// `definitionScore` ranking); `references` and `workspace_symbol` keep
/// the raw scan order. `max_results` is clamped to 1..=50 like the Swift
/// call site; the raw scan collects up to twice that before ranking.
pub fn navigate(
    action: CodeNavAction,
    symbol: &str,
    project_root: &Path,
    max_results: i64,
) -> CodeNavResult {
    let max = max_results.clamp(1, 50) as usize;
    let raw = find_symbol_hits(symbol, project_root, max.saturating_mul(2));
    let mut ranked = raw;
    if action == CodeNavAction::Definition {
        ranked.sort_by(|a, b| {
            definition_score(&b.snippet, symbol).cmp(&definition_score(&a.snippet, symbol))
        });
    }
    let hits = ranked
        .into_iter()
        .take(max)
        .map(|hit| CodeNavHit {
            path: hit.path,
            line: hit.line,
            snippet: hit.snippet,
        })
        .collect();
    CodeNavResult {
        action,
        hits,
        backend: CODE_NAV_BACKEND,
        note: Some("no LSP client in this harness; SymbolIndex text scan".to_string()),
    }
}

/// Port of Swift `definitionScore`: lines that look like a definition of
/// `symbol` (keyword-prefixed declarations) outrank plain usages.
fn definition_score(snippet: &str, symbol: &str) -> i64 {
    let text = snippet.trim();
    let mut score = 0;
    let keywords = [
        "func ",
        "class ",
        "struct ",
        "enum ",
        "protocol ",
        "actor ",
        "typealias ",
        "var ",
        "let ",
    ];
    for keyword in keywords {
        if text.contains(&format!("{keyword}{symbol}"))
            || (text.contains(keyword) && text.contains(symbol))
        {
            score += 10;
        }
    }
    if text.contains(&format!("func {symbol}"))
        || text.contains(&format!("struct {symbol}"))
        || text.contains(&format!("class {symbol}"))
        || text.contains(&format!("enum {symbol}"))
        || text.contains(&format!("protocol {symbol}"))
    {
        score += 20;
    }
    score
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn sample_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Sources/App.swift",
            "import Foundation\n\nstruct ContentView {\n    var title: String = \"Hello\"\n\n    func render() -> String {\n        return title\n    }\n}\n\nlet view = ContentView()\n",
        );
        write(
            root,
            "src/api.py",
            "def process(order):\n    \"\"\"Process an order.\"\"\"\n    return process(order)\n\nclass Order:\n    pass\n",
        );
        write(
            root,
            "web/handler.ts",
            "export function handler(event: Event): Response {\n  return handler(event);\n}\n",
        );
        write(root, "node_modules/pkg/index.js", "function handler() {}\n");
        write(root, ".hidden/secret.swift", "struct Hidden {}\n");
        write(
            root,
            "docs/notes.md",
            "process mentions in markdown are not indexed\n",
        );
        dir
    }

    #[test]
    fn find_hits_swift_python_and_typescript() {
        let project = sample_project();
        let hits = find_symbol_hits("ContentView", project.path(), 20);
        assert_eq!(hits.len(), 2);
        let struct_hit = hits
            .iter()
            .find(|hit| hit.snippet == "struct ContentView {")
            .expect("declaration line found");
        assert!(struct_hit.path.ends_with("Sources/App.swift"));
        assert_eq!(struct_hit.line, 3);

        // src/api.py: "process" matches `def process(order):` (line 1) and
        // `return process(order)` (line 3) — the docstring says "Process"
        // with a capital P and substring match is case-sensitive.
        let python = find_symbol_hits("process", project.path(), 20);
        assert_eq!(python.len(), 2);
        assert!(python.iter().all(|hit| hit.path.ends_with("src/api.py")));
        assert!(python
            .iter()
            .any(|hit| hit.snippet == "def process(order):" && hit.line == 1));

        let ts = find_symbol_hits("handler", project.path(), 20);
        // web/handler.ts has two hits; node_modules is skipped.
        assert_eq!(ts.len(), 2);
        assert!(ts.iter().all(|hit| hit.path.ends_with("web/handler.ts")));
    }

    #[test]
    fn find_skips_hidden_and_unindexed_files() {
        let project = sample_project();
        assert!(find_symbol_hits("Hidden", project.path(), 20).is_empty());
        // Markdown is not in the indexed extension set.
        assert!(find_symbol_hits("markdown", project.path(), 20).is_empty());
        // Nonexistent symbols produce no hits at all.
        assert!(find_symbol_hits("DoesNotExist", project.path(), 20).is_empty());
    }

    #[test]
    fn find_rejects_empty_and_dotdot_symbols() {
        let project = sample_project();
        assert!(find_symbol_hits("   ", project.path(), 20).is_empty());
        assert!(find_symbol_hits("../etc", project.path(), 20).is_empty());
    }

    #[test]
    fn find_caps_results_at_max() {
        let project = sample_project();
        let hits = find_symbol_hits("process", project.path(), 1);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn find_on_missing_root_is_empty() {
        assert!(find_symbol_hits(
            "anything",
            Path::new("/nonexistent-root-for-vibecode3-tests"),
            20
        )
        .is_empty());
    }

    #[test]
    fn action_parses_swift_aliases() {
        use CodeNavAction::*;
        assert_eq!(CodeNavAction::parse(None), WorkspaceSymbol);
        assert_eq!(CodeNavAction::parse(Some("")), WorkspaceSymbol);
        assert_eq!(CodeNavAction::parse(Some("   ")), WorkspaceSymbol);
        assert_eq!(CodeNavAction::parse(Some("definition")), Definition);
        assert_eq!(CodeNavAction::parse(Some(" DEF ")), Definition);
        assert_eq!(CodeNavAction::parse(Some("goto_definition")), Definition);
        assert_eq!(CodeNavAction::parse(Some("go_to_definition")), Definition);
        assert_eq!(CodeNavAction::parse(Some("references")), References);
        assert_eq!(CodeNavAction::parse(Some("refs")), References);
        assert_eq!(CodeNavAction::parse(Some("find_references")), References);
        assert_eq!(
            CodeNavAction::parse(Some("workspace_symbol")),
            WorkspaceSymbol
        );
        assert_eq!(
            CodeNavAction::parse(Some("workspace-symbol")),
            WorkspaceSymbol
        );
        assert_eq!(CodeNavAction::parse(Some("symbol")), WorkspaceSymbol);
        assert_eq!(CodeNavAction::parse(Some("search")), WorkspaceSymbol);
        assert_eq!(CodeNavAction::parse(Some("banana")), WorkspaceSymbol);
        for (action, raw) in [(Definition, "definition"), (References, "references")] {
            assert_eq!(action.as_str(), raw);
        }
        assert_eq!(WorkspaceSymbol.as_str(), "workspace_symbol");
    }

    #[test]
    fn definition_action_ranks_declaration_lines_first() {
        let project = sample_project();
        let result = navigate(CodeNavAction::Definition, "ContentView", project.path(), 20);
        assert_eq!(result.backend, "text-index");
        assert!(!result.hits.is_empty());
        assert_eq!(result.hits[0].snippet, "struct ContentView {");
        // References keep the raw scan order (declaration first here too,
        // because the declaration line precedes the usage in the file).
        let references = navigate(CodeNavAction::References, "ContentView", project.path(), 20);
        assert_eq!(references.hits[0].snippet, "struct ContentView {");
    }

    #[test]
    fn definition_score_matches_swift_weights() {
        // keyword match (+10) plus exact declaration (+20) = 30.
        assert_eq!(definition_score("func render() -> String {", "render"), 30);
        assert_eq!(definition_score("struct ContentView {", "ContentView"), 30);
        // Usage without any declaration keyword scores zero.
        assert_eq!(definition_score("return title", "title"), 0);
        // Keyword present and symbol present — even not adjacent — still
        // gets the +10 keyword weight (Swift `s.contains(k) && s.contains(symbol)`).
        assert_eq!(
            definition_score("let view = ContentView()", "ContentView"),
            10
        );
        assert_eq!(
            definition_score("var x = 1 // ContentView", "ContentView"),
            10
        );
    }

    #[test]
    fn format_tool_output_matches_swift_contract() {
        let project = sample_project();
        let result = navigate(
            CodeNavAction::WorkspaceSymbol,
            "ContentView",
            project.path(),
            20,
        );
        let output = result.format_tool_output("ContentView");
        assert!(output.starts_with("# Symbol hits for ContentView\n"));
        assert!(output.contains("action: workspace_symbol\n"));
        assert!(output.contains("backend: text-index\n"));
        assert!(output.contains(HONESTY_LINE));
        assert!(output.contains("note: no LSP client in this harness; SymbolIndex text scan"));
        let hit_line = result.hits[0].path.clone() + ":3: [text-index] struct ContentView {";
        assert!(output.contains(&hit_line), "missing hit line {hit_line}");

        let empty = navigate(
            CodeNavAction::WorkspaceSymbol,
            "NopeMissing",
            project.path(),
            20,
        );
        let empty_output = empty.format_tool_output("NopeMissing");
        assert!(empty_output.starts_with("No hits for NopeMissing\n"));
        assert!(empty_output.contains("backend: text-index"));
        assert!(empty_output.contains(HONESTY_LINE));
        assert!(!empty_output.contains("[text-index]"));
    }

    #[test]
    fn navigate_clamps_max_results_between_1_and_50() {
        let project = sample_project();
        let zero = navigate(CodeNavAction::WorkspaceSymbol, "process", project.path(), 0);
        assert_eq!(zero.hits.len(), 1);
        let negative = navigate(
            CodeNavAction::WorkspaceSymbol,
            "process",
            project.path(),
            -5,
        );
        assert_eq!(negative.hits.len(), 1);
        let capped = navigate(
            CodeNavAction::WorkspaceSymbol,
            "process",
            project.path(),
            500,
        );
        assert_eq!(capped.hits.len(), 2);
    }
}
