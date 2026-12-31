//! Aider-style SEARCH/REPLACE edit-block parser + applier, ported verbatim
//! from AgentCore's `Sources/AgentCore/EditBlock/EditBlock.swift` (itself
//! ported from Aider's `editblock_coder.py`, Apache 2.0).
//!
//! Why plain-text SEARCH/REPLACE blocks instead of JSON-wrapped diffs:
//! small open-source models cannot reliably escape backslashes, quotes and
//! keypath syntax inside a JSON string. Aider hit this wall years ago and
//! moved to plain-text blocks that have been ground against millions of
//! real edits since.
//!
//! Format (one or more blocks per request):
//!
//! ```text
//! path/to/file.rs
//! <<<<<<< SEARCH
//! old code, MUST match byte-for-byte (or with whitespace tolerance)
//! =======
//! new code that replaces the search section
//! >>>>>>> REPLACE
//! ```
//!
//! Marker tolerance: 5-9 `<`, `=`, `>` characters per marker line, with
//! optional `>` after SEARCH and trailing whitespace. Models routinely
//! emit 7 or 8 characters; refusing to parse 8 was a bad customer call.
//!
//! Three-tier match cascade (Aider's order, ported verbatim):
//!
//! 1. Perfect line-equality match — fastest path, most common case.
//! 2. Whitespace-flexible match — strip uniform leading whitespace from
//!    both SEARCH and REPLACE before retrying. Models often drop or
//!    reduce indentation; this catches >90% of those misses.
//! 3. Dotdotdots elision — `...` on its own line means "unchanged
//!    region." Splits SEARCH and REPLACE on `...`, applies each paired
//!    segment via literal string replacement.
//!
//! We DELIBERATELY do not port Aider's fuzzy edit-distance fallback. It
//! exists in Aider's source but is disabled there; per their issue tracker
//! the fuzzy match misfired more than it helped.
//!
//! All functions here are pure (input → output) with no I/O, so the tests
//! are exhaustive. The tool wrapper in `tools.rs` reads/writes the file.
//!
//! Deliberate deviations from the Swift source (behaviour otherwise 1:1):
//!
//! * `EditBlock::filename` is `Option<String>` to fit the crate's tool
//!   contract. `find_blocks` still fails when no filename is recoverable
//!   (Swift's parser throws `missingFilename`), so parsed blocks always
//!   carry `Some`.
//! * Under `replace_all`, an empty OR whitespace-only SEARCH section is
//!   applied exactly once (append). Swift also applies empty SEARCH once,
//!   but a whitespace-only SEARCH falls into its repeat loop and appends
//!   forever; we extend the once-only guard to it rather than port the
//!   hang.
//! * `strip_quoted_wrapping` on a single fenced line: Swift traps on the
//!   double removeFirst/removeLast; we drop the line once.
//! * The unique-match gate (Swift's `EditFileTool` runs it before apply)
//!   lives inside [`apply_blocks`], matching this crate's previous
//!   `edit_file` contract, and uses the same cascade via
//!   [`count_match_windows_with`].

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

// MARK: - Public types

/// One parsed SEARCH/REPLACE block. `filename` is whatever the parser
/// recovered from the up-to-3 lines preceding the SEARCH marker — see
/// [`find_filename`] for the precedence rules. `original`/`updated` keep
/// the raw section text including line endings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditBlock {
    pub filename: Option<String>,
    /// SEARCH section text, trailing newline included if present.
    pub original: String,
    /// REPLACE section text, trailing newline included if present.
    pub updated: String,
}

// MARK: - Parser

// Marker patterns. Aider allows 5-9 of each character; models sometimes
// emit 6, 7, 8. The trailing `?` on SEARCH and the `\s*$` permit a
// trailing `>` or whitespace some models add. Markers are matched against
// trimmed lines, so indented markers are accepted too.
static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^<{5,9} SEARCH>?\s*$").unwrap());
static DIVIDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^={5,9}\s*$").unwrap());
static REPLACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^>{5,9} REPLACE\s*$").unwrap());
static DOTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\s*\.\.\.\s*$\n?").unwrap());

/// Parse `content` (typically the `edits` argument of `edit_file`) into
/// zero or more edit blocks. Errors on the first malformed block — partial
/// parses aren't returned, by design: a half-parsed block is more
/// dangerous than a clean error. Error messages port AgentCore's format
/// exactly: explanation, processed prefix, `^^^` caret.
pub fn find_blocks(content: &str) -> Result<Vec<EditBlock>, String> {
    let lines = lines_with_endings(content);
    let mut blocks: Vec<EditBlock> = Vec::new();
    let mut current_filename: Option<String> = None;
    let mut i = 0;

    while i < lines.len() {
        let stripped = lines[i].trim();

        if HEAD.is_match(stripped) {
            // 1. Find filename in the up-to-3 lines preceding this HEAD.
            let lookback: Vec<&str> = lines[i.saturating_sub(3)..i]
                .iter()
                .map(String::as_str)
                .collect();
            let filename = match find_filename(&lookback).or_else(|| current_filename.clone()) {
                Some(name) => name,
                None => {
                    let ctx: String = lines[..(i + 1).min(lines.len())].concat();
                    return Err(format!(
                        "Bad/missing filename. The filename must be alone on the line before the opening `<<<<<<< SEARCH` marker.\n{ctx}\n^^^ no filename found in the preceding 3 lines"
                    ));
                }
            };
            current_filename = Some(filename.clone());

            // 2. Collect SEARCH lines until DIVIDER. A `>>>>>>> REPLACE`
            //    line inside SEARCH is literal content — only a divider
            //    (5-9 `=` alone on the line) ends the section.
            let mut original_lines: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() && !DIVIDER.is_match(lines[i].trim()) {
                original_lines.push(lines[i].as_str());
                i += 1;
            }
            if i >= lines.len() {
                let ctx: String = lines[..(i + 1).min(lines.len())].concat();
                return Err(format!(
                    "Expected `=======` divider between SEARCH and REPLACE.\n{ctx}\n^^^ divider missing"
                ));
            }

            // 3. Collect REPLACE lines until the REPLACE marker (or
            //    another DIVIDER, which Aider treats as a soft end).
            let mut updated_lines: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() {
                let s = lines[i].trim();
                if REPLACE.is_match(s) || DIVIDER.is_match(s) {
                    break;
                }
                updated_lines.push(lines[i].as_str());
                i += 1;
            }
            if i >= lines.len() {
                let ctx: String = lines[..(i + 1).min(lines.len())].concat();
                return Err(format!(
                    "Expected `>>>>>>> REPLACE` marker to close the block.\n{ctx}\n^^^ end marker missing"
                ));
            }

            blocks.push(EditBlock {
                filename: Some(filename),
                original: original_lines.concat(),
                updated: updated_lines.concat(),
            });
        }
        i += 1;
    }

    Ok(blocks)
}

/// Walk back through the preceding lines (already trimmed to a max of 3
/// by the caller) and recover a filename. Aider's heuristics,
/// summarised: strip fence markers, strip trailing colons, strip leading
/// `#`, strip wrapping backticks and asterisks. Skip `...`. Return the
/// first match.
fn find_filename(lookback: &[&str]) -> Option<String> {
    // Walk newest-to-oldest, but bail as soon as we hit a non-fence
    // non-filename line — keeps us from grabbing a filename five lines up
    // that belongs to an earlier block.
    for raw in lookback.iter().rev().take(3) {
        if let Some(name) = strip_filename(raw) {
            return Some(name);
        }
        // Continue only as long as we keep seeing fences.
        if !raw.trim().starts_with("```") {
            break;
        }
    }
    None
}

fn strip_filename(line: &str) -> Option<String> {
    let s = line.trim();
    if s == "..." || s.is_empty() {
        return None;
    }

    // Fenced filename like ```swift path/to/file.swift — strip the fence
    // and take what's after.
    if let Some(after) = s.strip_prefix("```") {
        // Bare ``` (no language tag, no filename): not a filename line.
        if after.is_empty() {
            return None;
        }
        // ```swift on its own: not a filename either, unless it also
        // contains a path separator or extension.
        if after.contains('.') || after.contains('/') {
            return Some(after.to_string());
        }
        return None;
    }

    let mut s = s.trim_matches(':').to_string();
    while let Some(rest) = s.strip_prefix('#') {
        s = rest.to_string();
    }
    let s = s.trim();
    let s = s.trim_matches(|c| c == '`' || c == '*');
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

// MARK: - Applier

/// Apply many blocks in order and return the final text plus per-block
/// failures as `(0-based block index, Aider-style diagnostic)`.
///
/// Strict mode (`partial_ok == false`): all-or-nothing — any failure
/// means nothing is applied and the original text is returned unchanged,
/// with a diagnostic for every failed block.
///
/// `partial_ok == true`: successful blocks are applied in order (Aider's
/// per-block apply semantics) and failures are reported individually.
///
/// `replace_all == true`: for blocks with a non-empty SEARCH, the
/// three-tier cascade is applied repeatedly until no more matches. A
/// block whose SEARCH never matches fails with
/// "SEARCH not found for replace_all". With `replace_all`, the
/// unique-match gate is disabled — that is the point.
///
/// Without `replace_all`, each non-empty SEARCH must match exactly once
/// under the same cascade (exact → whitespace-tolerant → blank-first-line
/// tolerant) or the block fails with an ambiguity diagnostic, mirroring
/// AgentCore's `EditFileTool` unique-match gate.
pub fn apply_blocks(
    original: &str,
    blocks: &[EditBlock],
    replace_all: bool,
    partial_ok: bool,
) -> (String, Vec<(usize, String)>) {
    let mut working = original.to_string();
    let mut failures: Vec<(usize, String)> = Vec::new();

    if replace_all {
        for (index, block) in blocks.iter().enumerate() {
            // Empty/whitespace-only SEARCH appends once — Swift applies
            // empty SEARCH a single time before the repeat loop; applying
            // it inside the loop would append forever (each pass changes
            // the content). See the module docs for the deliberate
            // extension to whitespace-only SEARCH.
            if block.original.trim().is_empty() {
                match apply_block_to_content(block, &working) {
                    Ok(next) => working = next,
                    Err(reason) => failures.push((index, reason)),
                }
                continue;
            }
            // Apply the 3-tier cascade repeatedly until no more matches.
            let mut applied_any = false;
            while let Ok(next) = apply_block_to_content(block, &working) {
                // Identical content means SEARCH is a prefix of
                // REPLACE (or already applied). Stop to avoid an
                // infinite loop.
                if next == working {
                    break;
                }
                working = next;
                applied_any = true;
            }
            if !applied_any {
                failures.push((
                    index,
                    format!(
                        "SEARCH not found for replace_all in {}",
                        block.filename.as_deref().unwrap_or("")
                    ),
                ));
            }
        }
    } else {
        for (index, block) in blocks.iter().enumerate() {
            if !block.original.trim().is_empty() {
                // Unique-match enforcement, counted with the SAME cascade
                // as apply so we don't reject indent-mismatched SEARCH
                // that would apply uniquely, or accept SEARCH that
                // matches multiple windows under the cascade.
                let count = count_match_windows_with(
                    &block.original,
                    &working,
                    block.filename.as_deref().unwrap_or(""),
                    &block.updated,
                );
                if count > 1 {
                    failures.push((
                        index,
                        format!(
                            "Ambiguous SEARCH match — found {count} regions (exact or whitespace-tolerant). Add surrounding lines so SEARCH matches exactly once, or set replace_all=true."
                        ),
                    ));
                    continue;
                }
            }
            match apply_block_to_content(block, &working) {
                Ok(next) => working = next,
                Err(reason) => failures.push((index, reason)),
            }
        }
    }

    if failures.is_empty() || partial_ok {
        return (working, failures);
    }
    // Strict: one bad block → nothing written.
    (original.to_string(), failures)
}

/// Apply a single block to `content`. `Ok` carries the new content;
/// `Err` carries an Aider-style diagnostic the model can act on directly
/// — "did you mean these actual lines" plus the "already applied" hint
/// when the REPLACE text is already in the file.
fn apply_block_to_content(block: &EditBlock, content: &str) -> Result<String, String> {
    let fname = block.filename.as_deref().unwrap_or("");
    let before_text = strip_quoted_wrapping(&block.original, fname);
    let after_text = strip_quoted_wrapping(&block.updated, fname);

    // Empty SEARCH means "append" (or "create"). Aider matches that
    // behaviour and so does Anthropic's patch format.
    if before_text.trim().is_empty() {
        let needs_newline = !content.is_empty() && !content.ends_with('\n');
        let mut out = String::from(content);
        if needs_newline {
            out.push('\n');
        }
        out.push_str(&after_text);
        return Ok(out);
    }

    // Three-tier cascade.
    match replace_most_similar_chunk(content, &before_text, &after_text) {
        Some(result) => Ok(result),
        None => Err(build_failure_hint(
            content,
            &before_text,
            &after_text,
            fname,
        )),
    }
}

// MARK: - Match cascade

/// Tier 1 + Tier 2 + Tier 3 in Aider's order.
fn replace_most_similar_chunk(whole: &str, part: &str, replace: &str) -> Option<String> {
    let (whole_norm, whole_lines) = prep(whole);
    let (_, part_lines) = prep(part);
    let (_, replace_lines) = prep(replace);

    // Tier 1+2 directly on the full part.
    if let Some(result) = perfect_or_whitespace(&whole_lines, &part_lines, &replace_lines) {
        return Some(result);
    }

    // Some models prepend a spurious blank line to SEARCH. Aider strips
    // it and retries — same here.
    if part_lines.len() > 2 && part_lines[0].trim().is_empty() {
        let trimmed_part = &part_lines[1..];
        if let Some(result) = perfect_or_whitespace(&whole_lines, trimmed_part, &replace_lines) {
            return Some(result);
        }
    }

    // Tier 3: dotdotdots elision. Swift swallows unpaired/unmatched-dot
    // errors here via `try?`, so they surface as a plain no-match.
    if let Ok(Some(result)) = apply_dotdotdots(&whole_norm, part, replace) {
        return Some(result);
    }

    None
}

/// Tier 1: exact line equality. Tier 2: leading-whitespace flexible.
fn perfect_or_whitespace(whole: &[String], part: &[String], replace: &[String]) -> Option<String> {
    perfect_replace(whole, part, replace)
        .or_else(|| replace_with_missing_leading_whitespace(whole, part, replace))
}

/// Tier 1: literal line-tuple match. The first window wins.
fn perfect_replace(whole: &[String], part: &[String], replace: &[String]) -> Option<String> {
    if part.len() > whole.len() {
        return None;
    }
    for i in 0..=(whole.len() - part.len()) {
        if whole[i..i + part.len()] == *part {
            let mut out: Vec<String> = Vec::with_capacity(whole.len() - part.len() + replace.len());
            out.extend(whole[..i].iter().cloned());
            out.extend(replace.iter().cloned());
            out.extend(whole[i + part.len()..].iter().cloned());
            return Some(out.concat());
        }
    }
    None
}

/// Count windows that match `part` with the same cascade as apply
/// (exact lines, then leading-whitespace flex, then the optional
/// blank-first-line strip). Aligns unique-match gates with what apply
/// would actually edit. Empty / whitespace-only SEARCH → 0
/// (create/append is not multi-match).
///
/// Mirrors Swift's `countMatchWindows(search:in:filename:replace:)`
/// called with its default arguments (`filename: ""`, `replace: ""`).
pub fn count_match_windows(search: &str, in_text: &str) -> usize {
    count_match_windows_with(search, in_text, "", "")
}

/// Full version of [`count_match_windows`] with the block's filename
/// (used to strip a filename-echo line from SEARCH) and the REPLACE text
/// (used to compute the outdent basis exactly like apply would).
pub fn count_match_windows_with(
    search: &str,
    in_text: &str,
    filename: &str,
    replace: &str,
) -> usize {
    let before_text = strip_quoted_wrapping(search, filename);
    if before_text.trim().is_empty() {
        return 0;
    }
    let (_, whole_lines) = prep(in_text);
    let (_, part_lines) = prep(&before_text);
    // Same outdent basis as apply: min leading WS of SEARCH and REPLACE.
    // Omitted/empty REPLACE is treated as 0-indent so we do not outdent
    // SEARCH further than apply would for a typical unindented REPLACE.
    let replace_lines: Vec<String> = if replace.is_empty() {
        vec!["x".to_string()]
    } else {
        prep(&strip_quoted_wrapping(replace, filename)).1
    };

    let exact = count_perfect_windows(&whole_lines, &part_lines);
    if exact > 0 {
        return exact;
    }

    let ws = count_whitespace_windows(&whole_lines, &part_lines, &replace_lines);
    if ws > 0 {
        return ws;
    }

    // Same as apply: strip a spurious leading blank line on SEARCH and retry.
    if part_lines.len() > 2 && part_lines[0].trim().is_empty() {
        let trimmed = &part_lines[1..];
        let e2 = count_perfect_windows(&whole_lines, trimmed);
        if e2 > 0 {
            return e2;
        }
        let w2 = count_whitespace_windows(&whole_lines, trimmed, &replace_lines);
        if w2 > 0 {
            return w2;
        }
    }
    0
}

fn count_perfect_windows(whole: &[String], part: &[String]) -> usize {
    if part.is_empty() || part.len() > whole.len() {
        return 0;
    }
    let mut count = 0;
    for i in 0..=(whole.len() - part.len()) {
        if whole[i..i + part.len()] == *part {
            count += 1;
        }
    }
    count
}

fn count_whitespace_windows(whole: &[String], part: &[String], replace: &[String]) -> usize {
    if part.is_empty() || part.len() > whole.len() {
        return 0;
    }
    // Outdent by min leading whitespace of SEARCH+REPLACE (same as apply).
    let part_adj = match uniform_outdent(part, replace) {
        Some(min_lead) if min_lead > 0 => outdent_lines(part, min_lead),
        _ => part.to_vec(),
    };
    if part_adj.len() > whole.len() {
        return 0;
    }
    let mut count = 0;
    for i in 0..=(whole.len() - part_adj.len()) {
        let window = &whole[i..i + part_adj.len()];
        if match_modulo_leading(window, &part_adj).is_some() {
            count += 1;
        }
    }
    count
}

/// Tier 2: same as Tier 1 but allow a uniform leading-whitespace offset
/// on both SEARCH and REPLACE. Handles the common case where the model
/// emitted SEARCH outdented by 4 or 8 spaces because it doesn't see
/// ambient indentation.
fn replace_with_missing_leading_whitespace(
    whole: &[String],
    part: &[String],
    replace: &[String],
) -> Option<String> {
    // Step 1 (Aider): outdent everything in part + replace by the
    // max-uniform leading-whitespace amount we can.
    let (part_adj, replace_adj) = match uniform_outdent(part, replace) {
        Some(min_lead) if min_lead > 0 => (
            outdent_lines(part, min_lead),
            outdent_lines(replace, min_lead),
        ),
        _ => (part.to_vec(), replace.to_vec()),
    };

    // Step 2: try each window. For each candidate position, check whether
    // the non-whitespace content matches AND whether the ambient
    // leading-whitespace offset is uniform across all lines — if so, that
    // offset is what REPLACE needs to be re-indented by.
    if part_adj.len() > whole.len() {
        return None;
    }
    for i in 0..=(whole.len() - part_adj.len()) {
        let window = &whole[i..i + part_adj.len()];
        let add_lead = match match_modulo_leading(window, &part_adj) {
            Some(lead) => lead,
            None => continue,
        };
        let reindented: Vec<String> = replace_adj
            .iter()
            .map(|line| {
                if line.trim().is_empty() {
                    line.clone()
                } else {
                    format!("{add_lead}{line}")
                }
            })
            .collect();
        let mut out: Vec<String> =
            Vec::with_capacity(whole.len() - part_adj.len() + reindented.len());
        out.extend(whole[..i].iter().cloned());
        out.extend(reindented);
        out.extend(whole[i + part_adj.len()..].iter().cloned());
        return Some(out.concat());
    }
    None
}

/// For a candidate window, return the uniform leading-whitespace prefix
/// the window has on top of `part` — or `None` if the match doesn't
/// survive whitespace normalisation. Mirrors Aider's
/// `match_but_for_leading_whitespace`.
fn match_modulo_leading(window: &[String], part: &[String]) -> Option<String> {
    if window.len() != part.len() {
        return None;
    }
    for (a, b) in window.iter().zip(part.iter()) {
        // Non-whitespace content must match exactly.
        let lst_a = a.trim_start_matches([' ', '\t']);
        let lst_b = b.trim_start_matches([' ', '\t']);
        if lst_a != lst_b {
            return None;
        }
    }
    // Are the offsets uniform across non-blank lines?
    let mut offsets: HashSet<String> = HashSet::new();
    for (a, b) in window.iter().zip(part.iter()) {
        if a.trim().is_empty() {
            continue;
        }
        let a_lead = leading_whitespace_count(a);
        let b_lead = leading_whitespace_count(b);
        if a_lead < b_lead {
            return None;
        }
        offsets.insert(a.chars().take(a_lead - b_lead).collect());
    }
    if offsets.len() == 1 {
        return offsets.into_iter().next();
    }
    if offsets.is_empty() {
        return Some(String::new()); // all-blank windows
    }
    None
}

/// Tier 3: `...` elision. SEARCH and REPLACE are split on lines that
/// contain ONLY `...` (with optional surrounding whitespace). Each
/// non-`...` paired segment is applied as a single literal replacement.
/// The dots themselves must match — i.e., SEARCH and REPLACE must have
/// the same number of `...` markers in the same positions.
///
/// Returns `Ok(None)` when the tier doesn't apply (no dots) or backs off
/// (a segment is missing or occurs more than once). `Err` carries the
/// pairing diagnostics; the cascade swallows them exactly like Swift's
/// `try?`.
fn apply_dotdotdots(whole: &str, part: &str, replace: &str) -> Result<Option<String>, String> {
    let part_pieces = split_keeping_delimiters(part, &DOTS);
    let replace_pieces = split_keeping_delimiters(replace, &DOTS);

    // No dots → None so the caller knows this tier doesn't apply (the
    // caller will already have tried Tier 1+2).
    if part_pieces.len() <= 1 && replace_pieces.len() <= 1 {
        return Ok(None);
    }

    if part_pieces.len() != replace_pieces.len() {
        return Err("Unpaired `...` in SEARCH/REPLACE block — every `...` in SEARCH must match a `...` in REPLACE.".into());
    }

    // The odd indices in the split arrays are the `...` matches
    // themselves — they must be identical in both halves.
    for i in (1..part_pieces.len()).step_by(2) {
        if part_pieces[i] != replace_pieces[i] {
            return Err("Unmatched `...` in SEARCH/REPLACE block — the text around each `...` must be identical in SEARCH and REPLACE.".into());
        }
    }

    // The even indices are the text between dots. Apply each pair by
    // single-occurrence replacement.
    let mut current = whole.to_string();
    for i in (0..part_pieces.len()).step_by(2) {
        let p = &part_pieces[i];
        let r = &replace_pieces[i];
        if p.is_empty() && r.is_empty() {
            continue;
        }
        if p.is_empty() && !r.is_empty() {
            // Append at end. Aider's behaviour.
            if !current.ends_with('\n') {
                current.push('\n');
            }
            current.push_str(r);
            continue;
        }
        // Must occur exactly once.
        let occurrences = current.split(p.as_str()).count() - 1;
        if occurrences == 0 {
            return Ok(None); // back-off
        }
        if occurrences > 1 {
            return Ok(None); // ambiguous, refuse
        }
        if let Some(pos) = current.find(p.as_str()) {
            current.replace_range(pos..pos + p.len(), r);
        }
    }
    Ok(Some(current))
}

// MARK: - Wrapping strip + helpers

/// Remove an optional leading "filename" line and an optional surrounding
/// triple-backtick fence from `res`. Aider strips both because models
/// sometimes include the filename inside the block for clarity.
fn strip_quoted_wrapping(res: &str, fname: &str) -> String {
    if res.is_empty() {
        return res.to_string();
    }
    let mut lines = lines_with_endings(res);
    let basename = last_path_component(fname);

    // Drop leading filename echo. Skip when the basename is empty —
    // otherwise every first line would "end with" the empty suffix.
    if !basename.is_empty() {
        if let Some(first) = lines.first() {
            if first.trim().ends_with(basename.as_str()) {
                lines.remove(0);
            }
        }
    }

    // Drop wrapping ``` fences. (Swift removes the first and last element
    // unconditionally; on a single fenced line it would trap on the
    // second removal — we remove the line once instead. See module docs.)
    if let (Some(first), Some(last)) = (lines.first(), lines.last()) {
        if first.trim().starts_with("```") && last.trim().starts_with("```") {
            lines.remove(0);
            lines.pop();
        }
    }

    let mut result = lines.concat();
    if !result.is_empty() && !result.ends_with('\n') {
        result.push('\n');
    }
    result
}

/// Normalise: ensure trailing newline, split into lines-with-endings.
fn prep(content: &str) -> (String, Vec<String>) {
    let mut s = content.to_string();
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    let lines = lines_with_endings(&s);
    (s, lines)
}

/// Build Aider's "did you mean..." style failure message — the model can
/// act on it directly instead of re-emitting the same broken block.
/// Format ported exactly from AgentCore's `buildFailureHint`.
fn build_failure_hint(content: &str, search: &str, replace: &str, path: &str) -> String {
    let mut msg = format!(
        "## SearchReplaceNoExactMatch: SEARCH block failed to match lines in {path}\n<<<<<<< SEARCH\n{search}=======\n{replace}>>>>>>> REPLACE\n\n"
    );
    if let Some(nearest) = find_similar_lines(search, content) {
        msg.push_str(&format!(
            "Did you mean to match one of these chunks from {path}?\n```\n{nearest}\n```\n\n"
        ));
    }
    if !replace.is_empty() && content.contains(replace) {
        msg.push_str(&format!(
            "Note: the REPLACE text is already in {path}. Are you sure this block is needed?\n\n"
        ));
    }
    msg.push_str("The SEARCH section must match an existing block in the file — exactly, OR with uniform leading-whitespace offset, OR with `...` markers for elided unchanged regions.\n");
    msg
}

/// Simple "find the most similar window" for the diagnostic. Line-set
/// Jaccard similarity over a sliding window — fast, no external deps,
/// good enough to point the model at the right area.
fn find_similar_lines(search: &str, content: &str) -> Option<String> {
    const THRESHOLD: f64 = 0.5;
    const CONTEXT: usize = 3;

    let search_lines = lines_with_endings(search);
    let content_lines = lines_with_endings(content);
    if search_lines.is_empty() || content_lines.is_empty() {
        return None;
    }

    let search_set: HashSet<String> = search_lines.iter().map(|l| l.trim().to_string()).collect();
    let window_size = search_lines.len();
    if window_size == 0 || window_size > content_lines.len() {
        return None;
    }

    let mut best_ratio = 0.0f64;
    let mut best_start: Option<usize> = None;
    for i in 0..=(content_lines.len() - window_size) {
        let window = &content_lines[i..i + window_size];
        let window_set: HashSet<String> = window.iter().map(|l| l.trim().to_string()).collect();
        let intersect = search_set.intersection(&window_set).count();
        let union = search_set.union(&window_set).count();
        if union == 0 {
            continue;
        }
        let ratio = intersect as f64 / union as f64;
        if ratio > best_ratio {
            best_ratio = ratio;
            best_start = Some(i);
        }
    }
    if best_ratio < THRESHOLD {
        return None;
    }
    let start = best_start?;
    let lo = start.saturating_sub(CONTEXT);
    let hi = (start + window_size + CONTEXT).min(content_lines.len());
    let joined = content_lines[lo..hi].concat();
    Some(joined.trim_matches(|c| c == '\n' || c == '\r').to_string())
}

// MARK: - String utilities

/// Split into lines but keep the line terminators on each line — the
/// inverse of `concat()`. Trailing line without a terminator is
/// preserved. Only `\n` terminates, so `\r\n` endings stay attached to
/// their lines.
fn lines_with_endings(s: &str) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in s.chars() {
        current.push(ch);
        if ch == '\n' {
            result.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        result.push(current);
    }
    result
}

/// Split a string on a regex, returning the alternating sequence of
/// non-match and match substrings — so odd indices are the delimiters
/// and even indices are the text between them.
fn split_keeping_delimiters(s: &str, regex: &Regex) -> Vec<String> {
    let mut pieces: Vec<String> = Vec::new();
    let mut last_end = 0;
    for m in regex.find_iter(s) {
        pieces.push(s[last_end..m.start()].to_string());
        pieces.push(s[m.start()..m.end()].to_string());
        last_end = m.end();
    }
    pieces.push(s[last_end..].to_string());
    pieces
}

/// Number of leading space/tab characters (Swift counts Characters of
/// `' '`/`'\t'` only — other Unicode whitespace doesn't count).
fn leading_whitespace_count(line: &str) -> usize {
    line.chars().take_while(|c| *c == ' ' || *c == '\t').count()
}

/// Min leading-whitespace over all non-blank lines of SEARCH+REPLACE.
/// `None` when every line is blank.
fn uniform_outdent(part: &[String], replace: &[String]) -> Option<usize> {
    part.iter()
        .chain(replace.iter())
        .filter(|line| !line.trim().is_empty())
        .map(|line| leading_whitespace_count(line))
        .min()
}

fn drop_first_chars(line: &str, n: usize) -> String {
    line.chars().skip(n).collect()
}

/// Outdent non-blank lines by `n` characters; whitespace-only lines are
/// kept verbatim (Aider's behaviour).
fn outdent_lines(lines: &[String], n: usize) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                line.clone()
            } else {
                drop_first_chars(line, n)
            }
        })
        .collect()
}

/// Approximation of `NSString.lastPathComponent`: last non-empty `/`-
/// separated component; `/` for all-slash paths; `""` for empty input.
fn last_path_component(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    if path == "/" {
        return "/".to_string();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    trimmed.rsplit('/').next().unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(filename: &str, original: &str, updated: &str) -> EditBlock {
        EditBlock {
            filename: Some(filename.to_string()),
            original: original.to_string(),
            updated: updated.to_string(),
        }
    }

    // ───────────────────────── parser: blocks ─────────────────────────

    #[test]
    fn find_blocks_parses_single_block_with_filename_header() {
        let blocks =
            find_blocks("notes.txt\n<<<<<<< SEARCH\nhello\n=======\nhi\n>>>>>>> REPLACE\n")
                .unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].filename.as_deref(), Some("notes.txt"));
        assert_eq!(blocks[0].original, "hello\n");
        assert_eq!(blocks[0].updated, "hi\n");
    }

    #[test]
    fn find_blocks_parses_multiple_blocks_with_headers() {
        let text = "a.txt\n<<<<<<< SEARCH\none\n=======\nuno\n>>>>>>> REPLACE\nb.txt\n<<<<<<< SEARCH\ntwo\n=======\ndos\n>>>>>>> REPLACE\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].filename.as_deref(), Some("a.txt"));
        assert_eq!(blocks[0].original, "one\n");
        assert_eq!(blocks[1].filename.as_deref(), Some("b.txt"));
        assert_eq!(blocks[1].original, "two\n");
        assert_eq!(blocks[1].updated, "dos\n");
    }

    #[test]
    fn find_blocks_inherits_current_filename_across_blank_line() {
        // A blank line right before the marker breaks the lookback walk,
        // so the parser falls back to the current filename from the
        // previous block.
        let text = "a.txt\n<<<<<<< SEARCH\none\n=======\nuno\n>>>>>>> REPLACE\n\n<<<<<<< SEARCH\ntwo\n=======\ndos\n>>>>>>> REPLACE\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].filename.as_deref(), Some("a.txt"));
        assert_eq!(blocks[1].filename.as_deref(), Some("a.txt"));
    }

    #[test]
    fn find_blocks_walkback_can_grab_replace_marker_line_as_filename() {
        // Faithful to AgentCore: strip_filename never rejects marker-like
        // lines, so a back-to-back second block without its own header
        // inherits the previous `>>>>>>> REPLACE` line as its filename.
        // Swift has the same quirk; the Rust tool only checks the FIRST
        // block's header against `path`, so it is harmless there.
        let text = "a.txt\n<<<<<<< SEARCH\none\n=======\nuno\n>>>>>>> REPLACE\n<<<<<<< SEARCH\ntwo\n=======\ndos\n>>>>>>> REPLACE\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1].filename.as_deref(), Some(">>>>>>> REPLACE"));
    }

    #[test]
    fn find_blocks_errors_on_missing_filename() {
        let err = find_blocks("<<<<<<< SEARCH\nhello\n=======\nhi\n>>>>>>> REPLACE\n").unwrap_err();
        assert!(err.contains(
            "Bad/missing filename. The filename must be alone on the line before the opening `<<<<<<< SEARCH` marker."
        ));
        assert!(err.contains("<<<<<<< SEARCH\n"));
        assert!(err.contains("^^^ no filename found in the preceding 3 lines"));
    }

    #[test]
    fn find_blocks_errors_on_missing_divider() {
        let err = find_blocks("notes.txt\n<<<<<<< SEARCH\nhello\n").unwrap_err();
        assert!(err.contains("Expected `=======` divider between SEARCH and REPLACE."));
        assert!(err.contains("notes.txt\n<<<<<<< SEARCH\nhello\n"));
        assert!(err.contains("^^^ divider missing"));
    }

    #[test]
    fn find_blocks_errors_on_missing_replace_marker() {
        let err = find_blocks("notes.txt\n<<<<<<< SEARCH\nhello\n=======\nhi\n").unwrap_err();
        assert!(err.contains("Expected `>>>>>>> REPLACE` marker to close the block."));
        assert!(err.contains("^^^ end marker missing"));
    }

    #[test]
    fn find_blocks_accepts_marker_length_and_suffix_tolerance() {
        // 5, 8 and 9 marker characters; trailing `>` after SEARCH;
        // trailing whitespace; indented markers.
        let text = "notes.txt\n<<<<< SEARCH\nhello\n========\nhi\n>>>>>>>>> REPLACE\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].original, "hello\n");
        assert_eq!(blocks[0].updated, "hi\n");

        let text = "notes.txt\n<<<<<<< SEARCH>  \nhello\n=======   \nhi\n>>>>>>> REPLACE\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks.len(), 1);

        let text = "notes.txt\n    <<<<<<< SEARCH\nhello\n    =======\nhi\n    >>>>>>> REPLACE\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].original, "hello\n");
    }

    #[test]
    fn find_blocks_treats_short_markers_as_content() {
        // 4 `<` is not a SEARCH marker → nothing parses.
        let blocks =
            find_blocks("notes.txt\n<<<< SEARCH\nhello\n====\nhi\n>>>>>>> REPLACE\n").unwrap();
        assert!(blocks.is_empty());
        // A 4-`=` divider inside a real block is literal SEARCH content,
        // so the block runs to EOF and fails with a missing divider.
        let err = find_blocks("notes.txt\n<<<<<<< SEARCH\nhello\n====\nhi\n>>>>>>> REPLACE\n")
            .unwrap_err();
        assert!(err.contains("^^^ divider missing"));
    }

    #[test]
    fn find_blocks_divider_like_line_inside_replace_soft_ends_block() {
        // A divider-like line inside the REPLACE section is a soft end
        // (Aider's rule): the block closes and the rest is ignored.
        let text = "notes.txt\n<<<<<<< SEARCH\nold\n=======\nnew\n=======\ntail\n>>>>>>> REPLACE\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].original, "old\n");
        assert_eq!(blocks[0].updated, "new\n");
    }

    #[test]
    fn find_blocks_keeps_replace_marker_text_inside_search_literal() {
        // Only a divider ends SEARCH — `>>>>>>> REPLACE` inside the
        // SEARCH section is literal content.
        let text = "notes.txt\n<<<<<<< SEARCH\nline with >>>>>>> REPLACE inside\n=======\nnew\n>>>>>>> REPLACE\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].original, "line with >>>>>>> REPLACE inside\n");
    }

    #[test]
    fn find_blocks_filename_heuristics() {
        let parse = |header: &str| {
            find_blocks(&format!(
                "{header}<<<<<<< SEARCH\nx\n=======\ny\n>>>>>>> REPLACE\n"
            ))
            .unwrap()[0]
                .filename
                .clone()
                .unwrap()
        };
        // Trailing colon stripped.
        assert_eq!(parse("notes.txt:\n"), "notes.txt");
        // Markdown heading markers stripped.
        assert_eq!(parse("## notes.txt\n"), "notes.txt");
        // Wrapping backticks and asterisks stripped.
        assert_eq!(parse("`notes.txt`\n"), "notes.txt");
        assert_eq!(parse("**notes.txt**\n"), "notes.txt");
        // Fenced filename line.
        assert_eq!(parse("```notes.txt\n"), "notes.txt");
        // Fence language tag: not a filename, but the walk continues to
        // the older line.
        assert_eq!(parse("real.swift\n```python\n"), "real.swift");
        // Bare fence: not a filename, not a blocker either.
        assert_eq!(parse("real.swift\n```\n"), "real.swift");

        // A `...` line directly before the marker blocks the walk and
        // there is no current filename yet → missing-filename error.
        let err =
            find_blocks("notes.txt\n...\n<<<<<<< SEARCH\nold\n=======\nnew\n>>>>>>> REPLACE\n")
                .unwrap_err();
        assert!(err.contains("no filename found in the preceding 3 lines"));
    }

    #[test]
    fn find_blocks_parses_empty_search_and_replace_sections() {
        let text = "notes.txt\n<<<<<<< SEARCH\n=======\nnew content\n>>>>>>> REPLACE\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].original, "");
        assert_eq!(blocks[0].updated, "new content\n");

        let text = "notes.txt\n<<<<<<< SEARCH\nold\n=======\n>>>>>>> REPLACE\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks[0].original, "old\n");
        assert_eq!(blocks[0].updated, "");
    }

    #[test]
    fn find_blocks_handles_crlf_payloads() {
        let text = "notes.txt\r\n<<<<<<< SEARCH\r\nhello\r\n=======\r\nhi\r\n>>>>>>> REPLACE\r\n";
        let blocks = find_blocks(text).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].filename.as_deref(), Some("notes.txt"));
        assert_eq!(blocks[0].original, "hello\r\n");
        assert_eq!(blocks[0].updated, "hi\r\n");
        // End-to-end against a CRLF file: markers trim the \r, content
        // lines keep their \r\n endings.
        let (next, failures) = apply_blocks("hello\r\nworld\r\n", &blocks, false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "hi\r\nworld\r\n");
    }

    // ───────────────────────── cascade tiers ─────────────────────────

    #[test]
    fn apply_exact_match_wins_before_whitespace_tier() {
        // The file matches BOTH exactly (window 2) and modulo whitespace
        // (window 1). Tier 1 runs first, so window 2 is edited.
        let b = block("notes.txt", "x\n", "y\n");
        let (next, failures) = apply_blocks("    x\nx\n", &[b], false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "    x\ny\n");
    }

    #[test]
    fn apply_whitespace_tier_reindents_replace() {
        // Model emitted SEARCH/REPLACE without ambient indentation; the
        // file is indented. Tier 2 matches modulo a uniform 4-space
        // offset and re-indents REPLACE by it.
        let b = block(
            "notes.txt",
            "fn a() {\n    x += 1\n}\n",
            "fn a() {\n    y += 1\n}\n",
        );
        let file = "mod m {\n    fn a() {\n        x += 1\n    }\n}\n";
        let (next, failures) = apply_blocks(file, &[b], false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "mod m {\n    fn a() {\n        y += 1\n    }\n}\n");
    }

    #[test]
    fn apply_whitespace_tier_requires_uniform_offset() {
        // "beta" is indented in the file but "gamma" is not — the
        // leading-whitespace offset is not uniform, so tier 2 refuses.
        let b = block("notes.txt", "alpha\nbeta\ngamma\n", "x\n");
        let (_, failures) = apply_blocks("alpha\n    beta\ngamma\n", &[b], false, false);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].1.contains("SearchReplaceNoExactMatch"));
    }

    #[test]
    fn apply_whitespace_tier_outdents_search_and_replace_together() {
        // Model emitted everything indented by 4, file has no indent.
        // The tier outdents SEARCH *and* REPLACE by the shared minimum,
        // then matches exactly.
        let b = block(
            "notes.txt",
            "    alpha\n    beta\n",
            "    ALPHA\n    BETA\n",
        );
        let (next, failures) = apply_blocks("alpha\nbeta\n", &[b], false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "ALPHA\nBETA\n");
    }

    #[test]
    fn apply_tolerates_spurious_leading_blank_line_in_search() {
        // SEARCH carries a spurious blank first line (>2 lines total) —
        // the cascade strips it and retries tiers 1+2.
        let b = block("notes.txt", "\nalpha\nbeta\ngamma\n", "ALPHA\n");
        let (next, failures) = apply_blocks("alpha\nbeta\ngamma\n", &[b], false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "ALPHA\n");
        // A blank first line in a 2-line SEARCH is NOT stripped.
        let b = block("notes.txt", "\nalpha\n", "ALPHA\n");
        let (_, failures) = apply_blocks("alpha\n", &[b], false, false);
        assert_eq!(failures.len(), 1);
    }

    #[test]
    fn apply_dotdotdots_skip_unchanged_regions() {
        // `...` on its own line means "unchanged region": only the
        // paired segments around the dots are edited.
        let file = "def f():\n    alpha\n    middle\n    beta\n    return\n";
        let b = block(
            "notes.txt",
            "def f():\n    alpha\n...\n    beta\n    return\n",
            "def f():\n    ALPHA\n...\n    beta\n    return\n",
        );
        let (next, failures) = apply_blocks(file, &[b], false, false);
        assert!(failures.is_empty());
        assert_eq!(
            next,
            "def f():\n    ALPHA\n    middle\n    beta\n    return\n"
        );
    }

    #[test]
    fn apply_dotdotdots_back_off_on_missing_or_duplicated_piece() {
        // A paired segment missing from the file → back off, no edit.
        let b = block("notes.txt", "alpha\n...\nz\n", "ALPHA\n...\nZ\n");
        let (next, failures) = apply_blocks("alpha\n", &[b], false, false);
        assert_eq!(failures.len(), 1);
        assert_eq!(next, "alpha\n");
        assert!(failures[0].1.contains("SearchReplaceNoExactMatch"));

        // A paired segment occurring twice → ambiguous, refuse.
        let b = block("notes.txt", "alpha\n...\nz\n", "ALPHA\n...\nZ\n");
        let (next, failures) = apply_blocks("alpha\nalpha\nz\n", &[b], false, false);
        assert_eq!(failures.len(), 1);
        assert_eq!(next, "alpha\nalpha\nz\n");
    }

    #[test]
    fn apply_dotdotdots_pairing_errors_swallowed_by_cascade() {
        // Swift wraps the dots tier in `try?`, so pairing errors surface
        // as a plain no-match with the standard hint, not as dot errors.
        let b = block("notes.txt", "a\n...\nb\n...\nc\n", "A\n...\nC\n");
        let (_, failures) = apply_blocks("a\nb\nc\n", &[b], false, false);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].1.contains("SearchReplaceNoExactMatch"));
        assert!(!failures[0].1.contains("Unpaired"));
    }

    #[test]
    fn apply_dotdotdots_pairing_error_messages() {
        // Unpaired: different `...` counts in SEARCH and REPLACE.
        let err = apply_dotdotdots("whole", "a\n...\nb\n...\nc\n", "A\n...\nC\n").unwrap_err();
        assert_eq!(
            err,
            "Unpaired `...` in SEARCH/REPLACE block — every `...` in SEARCH must match a `...` in REPLACE."
        );
        // Unmatched: same count, but the `...` lines themselves differ
        // (surrounding whitespace is part of the delimiter).
        let err = apply_dotdotdots("whole", "a\n ... \nb\n", "a\n...\nb\n").unwrap_err();
        assert_eq!(
            err,
            "Unmatched `...` in SEARCH/REPLACE block — the text around each `...` must be identical in SEARCH and REPLACE."
        );
        // No dots at all → the tier does not apply.
        assert_eq!(apply_dotdotdots("whole", "a\n", "b\n").unwrap(), None);
    }

    #[test]
    fn apply_dotdotdots_appends_when_search_leads_with_dots() {
        // SEARCH starts with `...` (empty first piece) and REPLACE's
        // first piece is non-empty → Aider appends it at the end.
        let b = block("notes.txt", "...\ntail\n", "NEW\n...\nTAIL\n");
        let (next, failures) = apply_blocks("tail\n", &[b], false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "TAIL\nNEW\n");
    }

    #[test]
    fn apply_failure_hint_includes_nearest_chunk() {
        let file = "fn one() {\n    a\n}\nfn two() {\n    b\n}\n";
        let b = block(
            "src.rs",
            "fn one() {\n    zzz\n}\n",
            "fn one() {\n    c\n}\n",
        );
        let (_, failures) = apply_blocks(file, &[b], false, false);
        assert_eq!(failures.len(), 1);
        let reason = &failures[0].1;
        assert!(reason.starts_with(
            "## SearchReplaceNoExactMatch: SEARCH block failed to match lines in src.rs\n<<<<<<< SEARCH\n"
        ));
        assert!(reason.contains(
            "fn one() {\n    zzz\n}\n=======\nfn one() {\n    c\n}\n>>>>>>> REPLACE\n\n"
        ));
        assert!(reason.contains("Did you mean to match one of these chunks from src.rs?\n```\n"));
        assert!(reason.contains("fn one() {\n    a\n}\nfn two() {\n    b\n}\n```\n"));
        assert!(!reason.contains("already in src.rs"));
        assert!(reason.contains("The SEARCH section must match an existing block in the file — exactly, OR with uniform leading-whitespace offset, OR with `...` markers for elided unchanged regions.\n"));
    }

    #[test]
    fn apply_failure_hint_notes_replace_already_present() {
        let b = block("notes.txt", "target\nold\n", "target\ndone\n");
        let (_, failures) = apply_blocks("target\ndone\n", &[b], false, false);
        assert_eq!(failures.len(), 1);
        assert!(failures[0]
            .1
            .contains("Note: the REPLACE text is already in notes.txt. Are you sure this block is needed?\n\n"));
    }

    // ───────────────────────── count_match_windows ─────────────────────────

    #[test]
    fn count_match_windows_absent_empty_and_unique() {
        assert_eq!(count_match_windows("hello\n", "hello\nworld\n"), 1);
        assert_eq!(count_match_windows("nope\n", "hello\n"), 0);
        // Empty / whitespace-only SEARCH → 0: create/append is not a match.
        assert_eq!(count_match_windows("", "hello\n"), 0);
        assert_eq!(count_match_windows("   \n", "hello\n"), 0);
    }

    #[test]
    fn count_match_windows_counts_multiple_exact_windows() {
        assert_eq!(count_match_windows("hello\n", "hello\nhello\nhello\n"), 3);
    }

    #[test]
    fn count_match_windows_counts_whitespace_tolerant_duplicates() {
        // File has the region indented twice; SEARCH is outdented (the
        // model dropped the indentation). Whitespace tier counts both.
        let file = "mod a {\n    x\n    y\n}\nmod b {\n    x\n    y\n}\n";
        assert_eq!(count_match_windows("x\ny\n", file), 2);
        // Unique under the same tier.
        let file = "mod a {\n    x\n    y\n}\nrest\n";
        assert_eq!(count_match_windows("x\ny\n", file), 1);
    }

    #[test]
    fn count_match_windows_aligns_with_apply_via_filename_and_replace() {
        let file = "    keep\n    drop\n";
        // With the filename the SEARCH's filename-echo line is stripped,
        // so the outdented SEARCH matches the indented file exactly once
        // under the whitespace tier — same as apply would.
        let search = "src.rs\nkeep\ndrop\n";
        let replace = "gone\n";
        assert_eq!(count_match_windows_with(search, file, "src.rs", replace), 1);
        let b = block("src.rs", search, replace);
        let (next, failures) = apply_blocks(file, &[b], false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "    gone\n");
        // Without the filename the echo line is part of SEARCH → 0.
        assert_eq!(count_match_windows(search, file), 0);
    }

    #[test]
    fn count_match_windows_strips_blank_first_line_like_apply() {
        // Same blank-first-line tolerance as the apply cascade.
        let search = "\nalpha\nbeta\ngamma\n";
        let file = "alpha\nbeta\ngamma\n";
        assert_eq!(count_match_windows(search, file), 1);
        // ...but a 2-line SEARCH starting blank has no retry.
        assert_eq!(count_match_windows("\nalpha\n", "alpha\n"), 0);
    }

    // ───────────────────────── apply_blocks ─────────────────────────

    #[test]
    fn apply_blocks_strict_writes_nothing_when_any_block_fails() {
        let blocks = vec![
            block("notes.txt", "alpha\n", "ALPHA\n"),
            block("notes.txt", "missing\n", "X\n"),
        ];
        let (next, failures) = apply_blocks("alpha\nbeta\n", &blocks, false, false);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, 1);
        assert!(failures[0].1.contains("SearchReplaceNoExactMatch"));
        // All-or-nothing: the good block's edit is discarded.
        assert_eq!(next, "alpha\nbeta\n");
    }

    #[test]
    fn apply_blocks_partial_ok_applies_successful_blocks() {
        let blocks = vec![
            block("notes.txt", "alpha\n", "ALPHA\n"),
            block("notes.txt", "missing\n", "X\n"),
        ];
        let (next, failures) = apply_blocks("alpha\nbeta\n", &blocks, false, true);
        assert_eq!(failures.len(), 1);
        assert_eq!(next, "ALPHA\nbeta\n");
    }

    #[test]
    fn apply_blocks_partial_ok_reports_each_failed_block_index() {
        let blocks = vec![
            block("notes.txt", "miss1\n", "X\n"),
            block("notes.txt", "alpha\n", "ALPHA\n"),
            block("notes.txt", "miss2\n", "Y\n"),
        ];
        let (next, failures) = apply_blocks("alpha\n", &blocks, false, true);
        assert_eq!(next, "ALPHA\n");
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].0, 0);
        assert_eq!(failures[1].0, 2);
    }

    #[test]
    fn apply_blocks_applies_blocks_sequentially() {
        // The second block's SEARCH matches text produced by the first
        // block's REPLACE — blocks compose in order.
        let blocks = vec![
            block("notes.txt", "alpha\n", "alpha2\n"),
            block("notes.txt", "alpha2\n", "gamma\n"),
        ];
        let (next, failures) = apply_blocks("alpha\n", &blocks, false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "gamma\n");
    }

    #[test]
    fn apply_blocks_creates_new_file_from_empty_search() {
        // Empty SEARCH appends (or seeds a new file); whitespace-only
        // SEARCH behaves the same after the quoted-wrapping strip.
        let blocks = vec![
            block("notes.txt", "", "line one\n"),
            block("notes.txt", "  \n", "line two\n"),
        ];
        let (next, failures) = apply_blocks("", &blocks, false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "line one\nline two\n");
    }

    #[test]
    fn apply_blocks_append_repairs_missing_trailing_newline() {
        let b = block("notes.txt", "", "added\n");
        let (next, failures) = apply_blocks("no trailing newline", &[b], false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "no trailing newline\nadded\n");
    }

    #[test]
    fn apply_blocks_full_file_rewrite() {
        let b = block("notes.txt", "a\nb\nc\n", "x\ny\n");
        let (next, failures) = apply_blocks("a\nb\nc\n", &[b], false, false);
        assert!(failures.is_empty());
        assert_eq!(next, "x\ny\n");
    }

    #[test]
    fn apply_blocks_replace_all_repeats_until_exhausted() {
        let b = block("notes.txt", "dup\n", "sing\n");
        let (next, failures) = apply_blocks("dup\nkeep\ndup\ndup\n", &[b], true, false);
        assert!(failures.is_empty());
        assert_eq!(next, "sing\nkeep\nsing\nsing\n");
    }

    #[test]
    fn apply_blocks_replace_all_noop_reports_failure() {
        // SEARCH == REPLACE under replace_all: the first apply is a no-op,
        // the loop stops before recording progress → reported as a
        // failure, exactly like Swift's guard-then-break ordering.
        let b = block("notes.txt", "same\n", "same\n");
        let (next, failures) = apply_blocks("same\nx\n", &[b], true, false);
        assert_eq!(failures.len(), 1);
        assert!(failures[0]
            .1
            .contains("SEARCH not found for replace_all in notes.txt"));
        assert_eq!(next, "same\nx\n");
    }

    #[test]
    fn apply_blocks_rejects_ambiguous_search_without_replace_all() {
        let b = block("notes.txt", "dup\n", "x\n");
        let (next, failures) = apply_blocks("dup\ndup\n", std::slice::from_ref(&b), false, false);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].1.contains("Ambiguous SEARCH match"));
        assert!(failures[0].1.contains("found 2 regions"));
        assert!(failures[0].1.contains("or set replace_all=true."));
        // Strict: unchanged.
        assert_eq!(next, "dup\ndup\n");
        // replace_all unlocks it.
        let (next, failures) = apply_blocks("dup\ndup\n", std::slice::from_ref(&b), true, false);
        assert!(failures.is_empty());
        assert_eq!(next, "x\nx\n");
    }

    #[test]
    fn apply_blocks_rejects_whitespace_ambiguous_search() {
        // Two indented copies; the outdented SEARCH is ambiguous under
        // the whitespace tier of the SAME cascade the applier uses.
        let file = "m {\n    dup\n}\nn {\n    dup\n}\n";
        let b = block("notes.txt", "dup\n", "x\n");
        let (_, failures) = apply_blocks(file, &[b], false, false);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].1.contains("found 2 regions"));
    }

    // ───────────────────────── strip_quoted_wrapping ─────────────────────────

    #[test]
    fn strip_quoted_wrapping_drops_filename_echo_and_fences() {
        let out = strip_quoted_wrapping("notes.txt\n```rust\nfn a() {}\n```\n", "notes.txt");
        assert_eq!(out, "fn a() {}\n");
        // Directory-qualified filename still matches a bare echo.
        let out = strip_quoted_wrapping("dir/notes.txt\nfoo\n", "dir/notes.txt");
        assert_eq!(out, "foo\n");
        // Fences without an echo.
        let out = strip_quoted_wrapping("```\nfoo\n```\n", "notes.txt");
        assert_eq!(out, "foo\n");
        // Single fenced line: dropped once (Swift would trap here).
        assert_eq!(strip_quoted_wrapping("```tag\n", "notes.txt"), "");
    }

    #[test]
    fn strip_quoted_wrapping_keeps_non_matching_echo_and_ensures_newline() {
        // The echo strip requires the line to end with the block's own
        // basename — a different filename line is kept.
        let out = strip_quoted_wrapping("other.txt\nfoo\n", "notes.txt");
        assert_eq!(out, "other.txt\nfoo\n");
        // A trailing newline is added when missing.
        assert_eq!(strip_quoted_wrapping("foo", "notes.txt"), "foo\n");
        // Empty input passes through.
        assert_eq!(strip_quoted_wrapping("", "notes.txt"), "");
    }
}
