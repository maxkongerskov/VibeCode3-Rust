//! Memory backend and memory tools, ported from AgentCore.
//!
//! Source of truth (Swift, ported faithfully):
//! - `Sources/AgentCore/Memory/MemoryBackend.swift` — remember / recall /
//!   flush / dream facade.
//! - `Sources/AgentCore/Memory/MemoryStorage.swift` — markdown memory layout
//!   (Grok Build xai-grok-memory port).
//! - `Sources/AgentCore/Memory/MemoryIndex.swift` — chunk store + keyword
//!   (FTS-style) hybrid search with recency/frequency scoring.
//! - `Sources/AgentCore/Memory/MemoryDream` (in MemoryBackend.swift) — dream
//!   gates + extractive consolidation.
//! - `Sources/AgentCore/Memory/MemoryUpdateReminder.swift` — mid-turn
//!   reminder payload for memory writes.
//! - `Sources/AgentCore/Tools/Builtins/{MemoryTool,MemorySearchTool,MemoryGetTool}.swift`.
//!
//! Honesty (mirrors the Swift module docs):
//! - Search is keyword/FTS-style — **no embeddings**, no sqlite-vec, no MMR
//!   vector store. Retrieval results are only ever real chunks from disk.
//! - Dream (consolidation) is **extractive only** here. Swift's optional LLM
//!   consolidator (`dreamLLMEnabled` / `MemoryConsolidating` /
//!   `LLMMemoryConsolidator`) is **not ported**; `consolidate: true` in the
//!   engine settings runs the extractive path, which is Swift's own default.
//!
//! Storage-root mapping: Swift roots memory at the engine's Application
//! Support child (`AppSupport.directory("memory")`, i.e.
//! `~/Library/Application Support/VibeCoder/memory`) with per-workspace
//! subfolders `<slug>-<hash8>`. The Rust harness has no own Application
//! Support folder — its engine home is the host-owned `store_dir` (the
//! Tauri app data dir) — so the engine and tools root memory at
//! `<store_dir>/memory` via [`engine_memory_root`]. `MemoryStorage::new`
//! with `root: None` keeps Swift's literal default for API parity.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::conversation::ChatMessage;
use crate::permissions::{path_confined, resolve_path};
use crate::tools::{ToolOutcome, ToolRuntime, arg_i64, arg_opt_str, arg_str};

// ───────────────────────────── shared helpers ─────────────────────────────

/// Unix seconds now (Swift `Date().timeIntervalSince1970`).
fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// `ISO8601DateFormatter().string(from: Date())` — "2026-12-31T09:30:00Z".
fn iso8601_now() -> String {
    format!("{}", chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"))
}

/// Swift `String.write(atomically: true)` — temp file + rename.
fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, contents)?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(error)
        }
    }
}

/// Swift `trimmingCharacters(in: .whitespacesAndNewlines)`.
fn trim_full(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace())
}

fn chars_of(text: &str) -> Vec<char> {
    text.chars().collect()
}

/// First index in `hay` where `needle` occurs, in char positions.
fn find_char_subslice(hay: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()] == *needle)
}

/// Where the harness engine and tools root the memory store: the Rust engine
/// home is the host-owned `store_dir`, so memory lives in its `memory` child
/// (the mapping of Swift's `AppSupport.directory("memory")`).
pub fn engine_memory_root(store_dir: &Path) -> PathBuf {
    store_dir.join("memory")
}

// ────────────────────────────── MemoryScope ───────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryScope {
    Global,
    Workspace,
    Session,
}

impl MemoryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryScope::Global => "global",
            MemoryScope::Workspace => "workspace",
            MemoryScope::Session => "session",
        }
    }
}

// ───────────────────────────── MemoryStorage ───────────────────────────────

pub struct MemoryStorage {
    pub global_dir: PathBuf,
    pub workspace_dir: PathBuf,
    pub workspace_path: PathBuf,
    pub ephemeral: bool,
}

/// Swift serializes appends through a static lock so concurrent writers
/// cannot interleave read-modify-write cycles.
static APPEND_LOCK: Mutex<()> = Mutex::new(());

impl MemoryStorage {
    /// Swift's literal default root: the engine app-support `memory` folder.
    /// The harness never uses this — engine and tools pass the store-dir root
    /// (see [`engine_memory_root`]).
    fn default_root() -> PathBuf {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library/Application Support/VibeCoder")
                .join("memory");
        }
        PathBuf::from(".vibecoder").join("memory")
    }

    pub fn new(workspace_path: &Path, root: Option<&Path>) -> Self {
        let global = root
            .map(Path::to_path_buf)
            .unwrap_or_else(Self::default_root);
        let hash = Self::workspace_hash(workspace_path);
        let workspace_dir = global.join(hash);
        let text = workspace_path.to_string_lossy();
        let temp = std::env::temp_dir();
        let ephemeral = text.starts_with(temp.to_string_lossy().as_ref())
            || text.contains("TemporaryDirectory");
        Self {
            global_dir: global,
            workspace_dir,
            workspace_path: workspace_path.to_path_buf(),
            ephemeral,
        }
    }

    /// Explicit-parts constructor (Swift's test/init(globalDir:workspaceDir:…)).
    pub fn with_dirs(
        global_dir: PathBuf,
        workspace_dir: PathBuf,
        workspace_path: &Path,
        ephemeral: bool,
    ) -> Self {
        Self {
            global_dir,
            workspace_dir,
            workspace_path: workspace_path.to_path_buf(),
            ephemeral,
        }
    }

    /// `<slug>-<sha256-8>` workspace identity. Worktree paths of the same
    /// project hash differently — Swift's AgentLoop keys by projectRoot so
    /// worktrees share memory; the tools key by workingDirectory (Swift's
    /// own split, kept here).
    pub fn workspace_hash(path: &Path) -> String {
        let normalized = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let digest = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(normalized.to_string_lossy().as_bytes());
            hex::encode(hasher.finalize())
        };
        let slug: String = path
            .file_name()
            .map(|name| name.to_string_lossy().replace(' ', "-"))
            .unwrap_or_default()
            .chars()
            .take(32)
            .collect();
        format!("{}-{}", slug, &digest[..8])
    }

    pub fn global_memory_file(&self) -> PathBuf {
        self.global_dir.join("MEMORY.md")
    }
    pub fn workspace_memory_file(&self) -> PathBuf {
        self.workspace_dir.join("MEMORY.md")
    }
    pub fn sessions_dir(&self) -> PathBuf {
        self.workspace_dir.join("sessions")
    }
    pub fn index_file(&self) -> PathBuf {
        self.workspace_dir.join("index.jsonl")
    }
    pub fn dream_lock_file(&self) -> PathBuf {
        self.workspace_dir.join(".dream-lock")
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        fs::create_dir_all(&self.global_dir)?;
        if !self.ephemeral {
            fs::create_dir_all(&self.workspace_dir)?;
            fs::create_dir_all(self.sessions_dir())?;
        }
        Ok(())
    }

    pub fn read_memory(&self, scope: MemoryScope) -> Option<String> {
        let url = if scope == MemoryScope::Global {
            self.global_memory_file()
        } else {
            self.workspace_memory_file()
        };
        let text = fs::read_to_string(url).ok()?;
        let trimmed = trim_full(&text);
        if trimmed.is_empty() {
            return None;
        }
        Some(trimmed.to_string())
    }

    pub fn append_memory(&self, scope: MemoryScope, text: &str) -> std::io::Result<()> {
        self.ensure_dirs()?;
        if self.ephemeral && scope != MemoryScope::Global {
            return Ok(());
        }
        let url = if scope == MemoryScope::Global {
            self.global_memory_file()
        } else {
            self.workspace_memory_file()
        };
        let stamp = iso8601_now();
        let block = format!("\n\n## {stamp}\n\n{}\n", trim_full(text));
        let _guard = APPEND_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if url.exists() {
            // Atomic append: read existing content, append, write back. A
            // crash mid-write must not corrupt the memory file.
            let bytes = fs::read(&url)?;
            let existing = String::from_utf8(bytes)
                .map_err(|_| std::io::Error::other("memory file is not valid UTF-8"))?;
            write_atomic(&url, &format!("{existing}{block}"))
        } else {
            let owner = if scope == MemoryScope::Global {
                "machine"
            } else {
                "project"
            };
            let header = format!("# Memory\n\nCurated long-term notes for this {owner}.\n");
            write_atomic(&url, &format!("{header}{block}"))
        }
    }

    pub fn write_session_log(
        &self,
        session_id: &str,
        content: &str,
    ) -> std::io::Result<Option<PathBuf>> {
        // T16: a bare `ensure_dirs?` error carries no path ("File exists"),
        // which turns the caller's honest failure message into an
        // undiagnosable one. Name the directory that could not be created.
        self.ensure_dirs().map_err(|error| {
            std::io::Error::other(format!(
                "session log could not be created under {}: {error}",
                self.sessions_dir().display()
            ))
        })?;
        if self.ephemeral {
            return Ok(None);
        }
        let day: String = iso8601_now().chars().take(10).collect();
        let slug: String = self
            .workspace_path
            .file_name()
            .map(|name| name.to_string_lossy().replace(' ', "-"))
            .unwrap_or_default()
            .chars()
            .take(16)
            .collect();
        let sid8: String = session_id.replace('-', "").chars().take(8).collect();
        // Unique suffix per flush so multi-turn same-day sessions do not
        // overwrite prior logs when dream is throttled.
        let uniq: String = uuid::Uuid::new_v4().to_string().chars().take(8).collect();
        let name = format!("{day}-{slug}-{sid8}-{uniq}.md");
        let url = self.sessions_dir().join(name);
        write_atomic(&url, content)?;
        Ok(Some(url))
    }

    pub fn list_session_logs(&self) -> Vec<PathBuf> {
        let Ok(files) = fs::read_dir(self.sessions_dir()) else {
            return Vec::new();
        };
        let mut logs: Vec<PathBuf> = files
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .map(|name| !name.to_string_lossy().starts_with('.'))
                    .unwrap_or(false)
                    && path.extension().map(|ext| ext == "md").unwrap_or(false)
            })
            .collect();
        logs.sort_by_key(|path| {
            path.file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default()
        });
        logs
    }

    pub fn read_file(&self, url: &Path) -> Option<String> {
        fs::read_to_string(url).ok()
    }
}

// ─────────────────────────── chunks + hits ────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryChunk {
    pub id: String,
    pub path: String,
    pub source: String,
    pub text: String,
    pub start_line: i64,
    pub end_line: i64,
    pub created_at: f64,
}

impl MemoryChunk {
    fn new(path: &str, source: &str, text: String, start_line: i64, end_line: i64) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            path: path.to_string(),
            source: source.to_string(),
            text,
            start_line,
            end_line,
            created_at: unix_now(),
        }
    }

    /// Content-derived stable id. Swift's `chunkMarkdown` mints a fresh UUID
    /// on every reindex — but each memory tool call constructs a backend
    /// (which reindexes), so in Swift the id printed by `memory_search` is
    /// already gone when `memory_get` runs, breaking that tool's documented
    /// contract ("Fetch a full memory chunk by id from a **prior**
    /// memory_search result"). This port derives file-chunk ids from
    /// (path, startLine, text) — the same key Swift already uses to
    /// preserve `createdAt` across reindex — so the id in a search result
    /// still resolves later. Deliberate, documented divergence; explicitly
    /// upserted chunks (tool facts, compaction recovery) keep Swift's
    /// random UUIDs because reindex preserves those as-is.
    fn from_content(
        path: &str,
        source: &str,
        text: String,
        start_line: i64,
        end_line: i64,
    ) -> Self {
        let key = format!("{path}\0{start_line}\0{text}");
        let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, key.as_bytes()).to_string();
        Self {
            id,
            path: path.to_string(),
            source: source.to_string(),
            text,
            start_line,
            end_line,
            created_at: unix_now(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MemorySearchHit {
    pub chunk: MemoryChunk,
    pub score: f64,
    pub snippet: String,
}

// ───────────────────────────── MemoryIndex ───────────────────────────────

pub struct MemoryIndex {
    index_path: PathBuf,
    chunks: Mutex<Vec<MemoryChunk>>,
    /// W10: entries dropped at load because their line was corrupt. A
    /// non-zero count means the on-disk index is lossy — the backend
    /// surfaces it once per turn start instead of presenting a silently
    /// truncated recall view.
    unreadable_entries: std::sync::atomic::AtomicUsize,
}

impl MemoryIndex {
    pub fn load(index_path: &Path) -> Self {
        let index = Self {
            index_path: index_path.to_path_buf(),
            chunks: Mutex::new(Vec::new()),
            unreadable_entries: std::sync::atomic::AtomicUsize::new(0),
        };
        index.load_from_disk();
        index
    }

    fn load_from_disk(&self) {
        let raw = match fs::read_to_string(&self.index_path) {
            Ok(raw) => raw,
            Err(_) => {
                // No index yet — Swift leaves chunks empty without warning.
                return;
            }
        };
        // Skip lines that cannot be decoded rather than discarding the file,
        // but W10: never silently. A corrupt `index.jsonl` used to be
        // treated as empty with no trace while the retrieval recall block
        // claimed to be a real memory view.
        let mut decoded: Vec<MemoryChunk> = Vec::new();
        let mut unreadable = 0usize;
        for line in raw.lines().filter(|line| !line.is_empty()) {
            match serde_json::from_str(line) {
                Ok(chunk) => decoded.push(chunk),
                Err(_) => unreadable += 1,
            }
        }
        let mut slot = self.lock_chunks();
        *slot = decoded;
        drop(slot);
        self.unreadable_entries
            .store(unreadable, std::sync::atomic::Ordering::Relaxed);
    }

    fn lock_chunks(&self) -> std::sync::MutexGuard<'_, Vec<MemoryChunk>> {
        self.chunks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn count(&self) -> usize {
        self.lock_chunks().len()
    }

    /// W10: entries dropped at load because their `index.jsonl` line was
    /// corrupt. Zero for a healthy or not-yet-created index.
    pub fn unreadable_entries(&self) -> usize {
        self.unreadable_entries
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn all_chunks(&self) -> Vec<MemoryChunk> {
        self.lock_chunks().clone()
    }

    fn set_chunks(&self, next: Vec<MemoryChunk>) -> std::io::Result<()> {
        *self.lock_chunks() = next.clone();
        self.persist(&next)
    }

    pub fn upsert(&self, chunk: MemoryChunk) -> std::io::Result<()> {
        let mut chunks = self.lock_chunks();
        if let Some(existing) = chunks.iter_mut().find(|c| c.id == chunk.id) {
            *existing = chunk;
        } else {
            chunks.push(chunk);
        }
        let snapshot = chunks.clone();
        drop(chunks);
        self.persist(&snapshot)
    }

    pub fn upsert_many(&self, new_chunks: Vec<MemoryChunk>) -> std::io::Result<()> {
        let mut chunks = self.lock_chunks();
        for chunk in new_chunks {
            if let Some(existing) = chunks.iter_mut().find(|c| c.id == chunk.id) {
                *existing = chunk;
            } else {
                chunks.push(chunk);
            }
        }
        let snapshot = chunks.clone();
        drop(chunks);
        self.persist(&snapshot)
    }

    /// Rebuild chunks from memory files + session logs. Keeps explicitly
    /// upserted tool/injection/compaction_recovery chunks, drops older
    /// auto-generated ones, and preserves `createdAt` so age decay still
    /// applies after a reindex.
    pub fn reindex(&self, storage: &MemoryStorage) {
        let mut built: Vec<MemoryChunk> = Vec::new();
        if let Some(global) = storage.read_memory(MemoryScope::Global) {
            built.extend(chunk_markdown(
                &global,
                &storage.global_memory_file().to_string_lossy(),
                "global",
            ));
        }
        if let Some(workspace) = storage.read_memory(MemoryScope::Workspace) {
            built.extend(chunk_markdown(
                &workspace,
                &storage.workspace_memory_file().to_string_lossy(),
                "workspace",
            ));
        }
        for session in storage.list_session_logs() {
            if let Some(text) = storage.read_file(&session) {
                built.extend(chunk_markdown(&text, &session.to_string_lossy(), "session"));
            }
        }
        // Project-root files the user keeps by hand (Swift reindex reads
        // MEMORY.md / DECISIONS.md / SESSION_HANDOFF.md from workspacePath).
        for name in ["MEMORY.md", "DECISIONS.md", "SESSION_HANDOFF.md"] {
            let url = storage.workspace_path.join(name);
            if let Some(text) = storage.read_file(&url) {
                if !text.is_empty() {
                    built.extend(chunk_markdown(&text, &url.to_string_lossy(), "workspace"));
                }
            }
        }

        let previous = self.all_chunks();
        let keep: Vec<MemoryChunk> = previous
            .iter()
            .filter(|c| {
                matches!(
                    c.source.as_str(),
                    "tool" | "injection" | "compaction_recovery"
                )
            })
            .cloned()
            .collect();
        let new_texts: HashSet<&str> = built.iter().map(|c| c.text.as_str()).collect();
        let kept: Vec<MemoryChunk> = keep
            .into_iter()
            .filter(|c| !new_texts.contains(c.text.as_str()))
            .collect();
        // Preserve createdAt (last write wins, like Swift's dictionary fill).
        let mut age_by_key: HashMap<String, f64> = HashMap::new();
        for chunk in &previous {
            age_by_key.insert(format!("{}\0{}", chunk.path, chunk.text), chunk.created_at);
        }
        let aged: Vec<MemoryChunk> = built
            .into_iter()
            .map(|mut chunk| {
                if let Some(old) = age_by_key.get(&format!("{}\0{}", chunk.path, chunk.text)) {
                    chunk.created_at = *old;
                }
                chunk
            })
            .collect();
        let next: Vec<MemoryChunk> = kept.into_iter().chain(aged).collect();
        if let Err(error) = self.set_chunks(next) {
            // W10: a failed index persist silently dropped every chunk that
            // only lived in index.jsonl (compaction-recovery chunks in
            // particular — they vanish across restart with no trace).
            eprintln!(
                "vibe-harness: project memory index could not be persisted to {}: {error}. Memory written this turn may not survive a restart.",
                self.index_path.display()
            );
        }
    }

    pub fn search(&self, query: &str, max_results: usize) -> Vec<MemorySearchHit> {
        self.search_with(query, max_results, 0.05)
    }

    fn search_with(&self, query: &str, max_results: usize, min_score: f64) -> Vec<MemorySearchHit> {
        let tokens = tokenize(query);
        if tokens.is_empty() {
            return Vec::new();
        }
        let snapshot = self.all_chunks();
        let now = unix_now();
        let mut hits: Vec<MemorySearchHit> = Vec::new();
        for chunk in &snapshot {
            if is_content_free(&chunk.text, &chunk.source) {
                continue;
            }
            let score = score(&tokens, &chunk.text, &chunk.source, chunk.created_at, now);
            if score < min_score {
                continue;
            }
            hits.push(MemorySearchHit {
                chunk: chunk.clone(),
                score,
                snippet: make_snippet(&chunk.text, &tokens, 240),
            });
        }
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut selected: Vec<MemorySearchHit> = Vec::new();
        for hit in hits {
            let too_similar = selected.iter().any(|existing| {
                jaccard(&tokenize(&existing.snippet), &tokenize(&hit.snippet)) > 0.85
            });
            if !too_similar {
                selected.push(hit);
            }
            if selected.len() >= max_results {
                break;
            }
        }
        selected
    }

    /// Always write, including an empty snapshot, so a full reindex cannot
    /// leave a stale index.jsonl behind (Swift's persist note).
    fn persist(&self, snapshot: &[MemoryChunk]) -> std::io::Result<()> {
        let mut out = String::new();
        for chunk in snapshot {
            if let Ok(line) = serde_json::to_string(chunk) {
                out.push_str(&line);
                out.push('\n');
            }
        }
        write_atomic(&self.index_path, &out)
    }
}

// ─────────────────────── indexing internals (verbatim port) ───────────────

/// Swift `MemoryIndex.chunkMarkdown(maxChars: 1200)`: split on "\n## ",
/// keep the pre-first-heading body as section 0, hard-split long sections.
pub fn chunk_markdown(text: &str, path: &str, source: &str) -> Vec<MemoryChunk> {
    chunk_markdown_limited(text, path, source, 1200)
}

pub fn chunk_markdown_limited(
    text: &str,
    path: &str,
    source: &str,
    max_chars: usize,
) -> Vec<MemoryChunk> {
    let sections: Vec<&str> = text.split("\n## ").collect();
    let mut out: Vec<MemoryChunk> = Vec::new();
    let mut line_cursor: i64 = 1;
    for (index, raw) in sections.iter().enumerate() {
        let body = if index == 0 {
            (*raw).to_string()
        } else {
            format!("## {raw}")
        };
        let trimmed = trim_full(&body).to_string();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() <= max_chars {
            let lines = trimmed.split('\n').count() as i64;
            out.push(MemoryChunk::from_content(
                path,
                source,
                trimmed,
                line_cursor,
                line_cursor + lines - 1,
            ));
            line_cursor += lines;
        } else {
            let chars = chars_of(&trimmed);
            let mut start = 0usize;
            while start < chars.len() {
                let end = (start + max_chars).min(chars.len());
                let piece: String = chars[start..end].iter().collect();
                let lines = piece.split('\n').count() as i64;
                out.push(MemoryChunk::from_content(
                    path,
                    source,
                    piece,
                    line_cursor,
                    line_cursor + lines - 1,
                ));
                line_cursor += lines;
                start = end;
            }
        }
    }
    out
}

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "into", "your", "have", "been", "were",
    "was", "are", "but", "not", "you", "all", "any", "can", "our", "out", "use", "using", "via",
    "about",
];

pub fn tokenize(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| token.chars().count() >= 2 && !STOPWORDS.contains(token))
        .map(str::to_string)
        .collect()
}

/// Swift `MemoryIndex.score` — the recall scoring math, constants verbatim:
/// - coverage `hits / tokens`
/// - `+0.15` when the whole joined query appears in the text
/// - source weight: global/workspace `1.15`, tool/injection/compaction
///   `1.05`, everything else `1.0`
/// - age decay: session half-life `14d`, global/workspace `180d`
///   (`exp(-ln2/halfLife * ageDays)`)
/// - final cap `min(1.0, base)`
fn score(tokens: &[String], text: &str, source: &str, created_at: f64, now: f64) -> f64 {
    let doc = tokenize(text);
    if doc.is_empty() {
        return 0.0;
    }
    let set: HashSet<&String> = doc.iter().collect();
    let mut hits = 0usize;
    for token in tokens {
        if set.contains(token) {
            hits += 1;
        }
    }
    if hits == 0 {
        return 0.0;
    }
    let mut base = hits as f64 / tokens.len() as f64;
    if tokens.len() >= 2 {
        let joined = tokens.join(" ");
        if text.to_lowercase().contains(&joined) {
            base += 0.15;
        }
    }
    let weight: f64 = match source {
        "global" | "workspace" => 1.15,
        "tool" | "injection" | "compaction_recovery" => 1.05,
        _ => 1.0,
    };
    base *= weight;
    // Age decay: session memories expire faster while global/workspace decay
    // slowly so 100-day-old content cannot permanently dominate fresh hits.
    let age_days = ((now - created_at) / 86_400.0).max(0.0);
    if source == "session" {
        let half_life = 14.0;
        let lambda = f64::ln(2.0) / half_life;
        base *= f64::exp(-lambda * age_days);
    } else if source == "global" || source == "workspace" {
        let half_life = 180.0;
        let lambda = f64::ln(2.0) / half_life;
        base *= f64::exp(-lambda * age_days);
    }
    base.min(1.0)
}

/// Swift `makeSnippet(maxLen: 240)`: window around the first query token —
/// 40 chars before the match, 240 after it — trimmed, else the text prefix.
fn make_snippet(text: &str, tokens: &[String], max_len: usize) -> String {
    let text_chars = chars_of(text);
    let lower_chars = chars_of(&text.to_lowercase());
    if let (Some(token), true) = (tokens.first(), text_chars.len() == lower_chars.len()) {
        let needle = chars_of(token);
        if let Some(pos) = find_char_subslice(&lower_chars, &needle) {
            let start = pos.saturating_sub(40);
            let end = (pos + needle.len() + max_len).min(text_chars.len());
            let slice: String = text_chars[start..end].iter().collect();
            return trim_full(&slice).to_string();
        }
    }
    text_chars.iter().take(max_len).collect()
}

fn is_content_free(text: &str, source: &str) -> bool {
    let trimmed = trim_full(text);
    if trimmed.is_empty() {
        return true;
    }
    let lines: Vec<&str> = trimmed.split('\n').map(trim_full).collect();
    let content_lines: Vec<&&str> = lines
        .iter()
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with("<!--"))
        .collect();
    if content_lines.is_empty() {
        return true;
    }
    if (source == "global" || source == "workspace")
        && trimmed.contains("Curated long-term notes")
        && content_lines.len() < 2
    {
        return true;
    }
    false
}

fn jaccard(a: &[String], b: &[String]) -> f64 {
    let sa: HashSet<&String> = a.iter().collect();
    let sb: HashSet<&String> = b.iter().collect();
    if sa.is_empty() && sb.is_empty() {
        return 0.0;
    }
    let intersection = sa.intersection(&sb).count();
    let union = sa.union(&sb).count();
    intersection as f64 / union as f64
}

// ─────────────────────── capture results (structured) ─────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFlushDecision {
    pub should_flush: bool,
    /// `ok` | `trivial_transcript` | `empty_messages`.
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndTurnCaptureResult {
    pub did_flush: bool,
    pub did_dream: bool,
    pub flush_reason: &'static str,
    pub dream_reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DreamResult {
    pub did_run: bool,
    pub dream_reason: String,
}

/// Time + volume gate outcome (Swift `MemoryDream.Gate`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DreamGate {
    pub should_run: bool,
    /// `ok` | `not_enough_sessions` | `too_soon`.
    pub reason: &'static str,
}

// ───────────────────────────── MemoryDream ────────────────────────────────

pub struct MemoryDream;

impl MemoryDream {
    /// Default minimum hours between MEMORY.md consolidations (end-of-turn).
    pub const DEFAULT_MIN_HOURS: f64 = 1.0;
    /// Default minimum session log files before dream may run.
    pub const DEFAULT_MIN_SESSIONS: usize = 1;
    /// Default min user chars for flush (assistant/tool substance still flushes).
    pub const DEFAULT_MIN_USER_CHARS: usize = 16;
    /// Cap of session logs read into one dream pass.
    pub const MAX_SESSION_LOGS_PER_DREAM: usize = 12;
    /// Skip dream when the combined session blob is thinner than this.
    pub const MIN_SESSION_BLOB_CHARS: usize = 48;

    /// Time + volume gates only (does not read log bodies).
    pub fn evaluate(
        lock: &Path,
        session_count: usize,
        min_sessions: usize,
        min_hours: f64,
        now: f64,
    ) -> DreamGate {
        if session_count < min_sessions {
            return DreamGate {
                should_run: false,
                reason: "not_enough_sessions",
            };
        }
        if min_hours > 0.0 {
            if let Ok(metadata) = fs::metadata(lock) {
                if let Ok(modified) = metadata.modified() {
                    let mtime = modified
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    let hours = (now - mtime) / 3600.0;
                    if hours < min_hours {
                        return DreamGate {
                            should_run: false,
                            reason: "too_soon",
                        };
                    }
                }
            }
        }
        DreamGate {
            should_run: true,
            reason: "ok",
        }
    }

    pub fn record_consolidation(lock: &Path) {
        if let Some(parent) = lock.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = write_atomic(lock, "");
    }

    /// Extractive consolidate — **not** an embedding/LLM dream. Returns
    /// `NO_REPLY` when no durable signals so callers can skip the append.
    pub fn extractive_consolidate(input: &str) -> String {
        let lines: Vec<&str> = input.split('\n').collect();
        let mut decisions: Vec<String> = Vec::new();
        let mut facts: Vec<String> = Vec::new();
        for line in &lines {
            let trimmed = trim_full(line);
            let lower = trimmed.to_lowercase();
            if lower.contains("decision") || lower.contains("decided") || lower.contains("avoid") {
                decisions.push(trimmed.chars().take(200).collect());
            } else if trimmed.starts_with("- **") || trimmed.starts_with("**Decision") {
                facts.push(trimmed.chars().take(200).collect());
            }
        }
        if decisions.is_empty() && facts.is_empty() {
            let userish: Vec<&&str> = lines
                .iter()
                .filter(|l| l.contains("**user:**") || l.contains("- **user:**"))
                .collect();
            if userish.is_empty() {
                return "NO_REPLY".to_string();
            }
            let suffix: Vec<&&str> = userish.iter().rev().take(5).rev().copied().collect();
            let bullets: Vec<String> = suffix.iter().map(|l| format!("- {l}")).collect();
            return format!("Session notes:\n{}", bullets.join("\n"));
        }
        let mut out = String::from("Consolidated memory\n");
        if !decisions.is_empty() {
            let suffix: Vec<String> = decisions
                .iter()
                .rev()
                .take(8)
                .rev()
                .map(|l| format!("- {l}"))
                .collect();
            out.push_str(&format!("\n### Decisions\n{}", suffix.join("\n")));
        }
        if !facts.is_empty() {
            let suffix: Vec<String> = facts
                .iter()
                .rev()
                .take(8)
                .rev()
                .map(|l| format!("- {l}"))
                .collect();
            out.push_str(&format!("\n### Facts\n{}", suffix.join("\n")));
        }
        out
    }
}

// ──────────────────────────── MemoryBackend ───────────────────────────────

pub struct MemoryBackend {
    pub storage: MemoryStorage,
    index: MemoryIndex,
}

impl MemoryBackend {
    /// Swift `init(workspacePath:root:)`: ensure dirs, load the index, and
    /// reindex from the memory files.
    pub fn new(workspace_path: &Path, root: Option<PathBuf>) -> Self {
        let storage = MemoryStorage::new(workspace_path, root.as_deref());
        let _ = storage.ensure_dirs();
        let index = MemoryIndex::load(&storage.index_file());
        index.reindex(&storage);
        Self { storage, index }
    }

    /// Swift's explicit-parts constructor (`init(storage:index:)`).
    pub fn with_parts(storage: MemoryStorage, index: MemoryIndex) -> Self {
        Self { storage, index }
    }

    pub fn index(&self) -> &MemoryIndex {
        &self.index
    }

    /// Hybrid recall block for the system prompt (Swift `recallBlock`,
    /// defaults `budgetChars: 2400`, `maxResults: 6`). `None` when there
    /// are no real hits — retrieval results are never faked.
    pub fn recall_block(&self, query: &str) -> Option<String> {
        self.recall_block_with(query, 2_400, 6)
    }

    pub fn recall_block_with(
        &self,
        query: &str,
        budget_chars: usize,
        max_results: usize,
    ) -> Option<String> {
        self.index.reindex(&self.storage);
        let hits = self.index.search(query, max_results);
        if hits.is_empty() {
            return None;
        }
        let mut out = String::from(
            "# Retrieved project memory (not exhaustive)\nUse if relevant; call `memory_search` for more. Sources are tagged.",
        );
        let mut used = out.chars().count();
        for hit in hits {
            let line = format!(
                "\n- [{}] {}",
                hit.chunk.source,
                hit.snippet.replace('\n', " ")
            );
            if used + line.chars().count() > budget_chars {
                break;
            }
            out.push_str(&line);
            used += line.chars().count();
        }
        Some(out)
    }

    pub fn remember(&self, text: &str) -> std::io::Result<()> {
        self.remember_scoped(text, MemoryScope::Workspace)
    }

    pub fn remember_scoped(&self, text: &str, scope: MemoryScope) -> std::io::Result<()> {
        self.storage.append_memory(scope, text)?;
        let path = if scope == MemoryScope::Global {
            self.storage.global_memory_file()
        } else {
            self.storage.workspace_memory_file()
        };
        let chunks = chunk_markdown(text, &path.to_string_lossy(), scope.as_str());
        // W10: the MEMORY.md append succeeded but the index persist is what
        // makes the note retrievable — a silent failure here would leave
        // "remembered" text unfindable by memory_search forever. Surface it.
        self.index.upsert_many(chunks).map_err(|error| {
            std::io::Error::other(format!(
                "the memory file was appended but the memory index could not be persisted to {}: {error}",
                self.storage.index_file().display()
            ))
        })
    }

    pub fn remember_tool_fact(&self, text: &str) {
        let chunk = MemoryChunk::new(
            "tool://memory",
            "tool",
            text.to_string(),
            1,
            1,
        );
        if let Err(error) = self.index.upsert(chunk) {
            // Out-of-band fact; no caller can retry, but it must not vanish
            // silently (W10).
            eprintln!(
                "vibe-harness: tool memory fact could not be persisted to {}: {error}",
                self.storage.index_file().display()
            );
        }
    }

    pub fn write_session_log(
        &self,
        session_id: &str,
        content: &str,
    ) -> std::io::Result<Option<PathBuf>> {
        let written = self.storage.write_session_log(session_id, content)?;
        self.index.reindex(&self.storage);
        Ok(written)
    }

    pub fn search(&self, query: &str, max_results: usize) -> Vec<MemorySearchHit> {
        self.index.search(query, max_results)
    }

    pub fn get(&self, chunk_id: &str) -> Option<MemoryChunk> {
        self.index
            .all_chunks()
            .into_iter()
            .find(|chunk| chunk.id == chunk_id)
    }

    pub fn flush_conversation(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        planted_note: Option<&str>,
    ) -> std::io::Result<()> {
        let mut lines: Vec<String> = vec!["# Session flush".into(), String::new()];
        if let Some(note) = planted_note.filter(|note| !note.is_empty()) {
            lines.push("## Durable note".into());
            lines.push(note.to_string());
            lines.push(String::new());
        }
        lines.push("## Transcript excerpts".into());
        let recent: Vec<&ChatMessage> = messages.iter().rev().take(40).rev().collect();
        for message in recent {
            let role = role_raw(message);
            let body: String = message.content.chars().take(500).collect();
            if body.is_empty() {
                continue;
            }
            lines.push(format!("- **{role}:** {body}"));
        }
        self.write_session_log(session_id, &lines.join("\n"))
            .map(|_| ())
    }

    /// Decide whether end-of-turn should write a session log (independent of
    /// dream). Substantive = enough user text, or any assistant/tool substance.
    pub fn flush_decision(messages: &[ChatMessage]) -> MemoryFlushDecision {
        Self::flush_decision_with(messages, MemoryDream::DEFAULT_MIN_USER_CHARS)
    }

    pub fn flush_decision_with(
        messages: &[ChatMessage],
        min_user_chars: usize,
    ) -> MemoryFlushDecision {
        if messages.is_empty() {
            return MemoryFlushDecision {
                should_flush: false,
                reason: "empty_messages",
            };
        }
        let user_chars: usize = messages
            .iter()
            .filter(|m| m.role == crate::conversation::Role::User)
            .map(|m| trim_full(&m.content).chars().count())
            .sum();
        let has_assistant = messages.iter().any(|m| {
            m.role == crate::conversation::Role::Assistant && !trim_full(&m.content).is_empty()
        });
        let has_tool = messages.iter().any(|m| {
            m.role == crate::conversation::Role::Tool && !trim_full(&m.content).is_empty()
        });
        if user_chars >= min_user_chars || has_assistant || has_tool {
            return MemoryFlushDecision {
                should_flush: true,
                reason: "ok",
            };
        }
        MemoryFlushDecision {
            should_flush: false,
            reason: "trivial_transcript",
        }
    }

    /// End-of-turn capture (PC3): try flush on substantive turns so dream has
    /// fuel, then optionally dream. Default `min_hours` is 1 so extractive
    /// dream does not append to MEMORY.md on every micro-turn.
    pub async fn end_turn_capture(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        dream_enabled: bool,
        consolidator: Option<&DreamConsolidator<'_>>,
        cancel: &CancellationToken,
    ) -> std::io::Result<EndTurnCaptureResult> {
        self.end_turn_capture_with(
            session_id,
            messages,
            dream_enabled,
            MemoryDream::DEFAULT_MIN_USER_CHARS,
            MemoryDream::DEFAULT_MIN_SESSIONS,
            MemoryDream::DEFAULT_MIN_HOURS,
            consolidator,
            cancel,
        )
        .await
    }

    pub async fn end_turn_capture_with(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        dream_enabled: bool,
        min_user_chars: usize,
        min_sessions: usize,
        min_hours: f64,
        consolidator: Option<&DreamConsolidator<'_>>,
        cancel: &CancellationToken,
    ) -> std::io::Result<EndTurnCaptureResult> {
        let flush_gate = Self::flush_decision_with(messages, min_user_chars);
        let mut did_flush = false;
        if flush_gate.should_flush {
            let assistants: Vec<&ChatMessage> = messages
                .iter()
                .filter(|m| m.role == crate::conversation::Role::Assistant)
                .collect();
            let durable: Vec<String> = assistants
                .iter()
                .rev()
                .take(3)
                .rev()
                .map(|m| m.content.chars().take(200).collect())
                .collect();
            let note = if durable.is_empty() {
                None
            } else {
                Some(durable.join("\n"))
            };
            self.flush_conversation(session_id, messages, note.as_deref())?;
            did_flush = true;
        }
        if !dream_enabled {
            return Ok(EndTurnCaptureResult {
                did_flush,
                did_dream: false,
                flush_reason: flush_gate.reason,
                dream_reason: "dream_disabled".to_string(),
            });
        }
        let dream = self
            .dream_if_needed_with(min_sessions, min_hours, consolidator, cancel)
            .await?;
        Ok(EndTurnCaptureResult {
            did_flush,
            did_dream: dream.did_run,
            flush_reason: flush_gate.reason,
            dream_reason: dream.dream_reason,
        })
    }

    /// Swift `dreamIfNeeded` default `minHours: 0`; `end_turn_capture` passes
    /// its own default (1h) through.
    pub async fn dream_if_needed(
        &self,
        consolidator: Option<&DreamConsolidator<'_>>,
        cancel: &CancellationToken,
    ) -> std::io::Result<DreamResult> {
        self.dream_if_needed_with(
            MemoryDream::DEFAULT_MIN_SESSIONS,
            0.0,
            consolidator,
            cancel,
        )
        .await
    }

    pub async fn dream_if_needed_with(
        &self,
        min_sessions: usize,
        min_hours: f64,
        consolidator: Option<&DreamConsolidator<'_>>,
        cancel: &CancellationToken,
    ) -> std::io::Result<DreamResult> {
        let logs = self.storage.list_session_logs();
        let session_count = logs.len();
        let gate = MemoryDream::evaluate(
            &self.storage.dream_lock_file(),
            session_count,
            min_sessions,
            min_hours,
            unix_now(),
        );
        if !gate.should_run {
            return Ok(DreamResult {
                did_run: false,
                dream_reason: gate.reason.to_string(),
            });
        }
        if logs.is_empty() {
            return Ok(DreamResult {
                did_run: false,
                dream_reason: "no_session_logs".to_string(),
            });
        }
        let mut blob = String::new();
        let mut content_chars = 0usize;
        let consumed: Vec<PathBuf> = logs
            .iter()
            .rev()
            .take(MemoryDream::MAX_SESSION_LOGS_PER_DREAM)
            .rev()
            .cloned()
            .collect();
        for url in &consumed {
            if let Some(text) = self.storage.read_file(url) {
                content_chars += trim_full(&text).chars().count();
                let name = url
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                blob.push_str(&format!("\n\n--- {name} ---\n"));
                blob.push_str(&text);
            }
        }
        // Gate on log bodies only (filenames excluded from the threshold).
        if content_chars < MemoryDream::MIN_SESSION_BLOB_CHARS {
            // Do not stamp the dream lock — a thin/cancelled turn must not
            // block a later substantive consolidation for minHours.
            return Ok(DreamResult {
                did_run: false,
                dream_reason: "logs_too_thin".to_string(),
            });
        }
        let existing = self
            .storage
            .read_memory(MemoryScope::Workspace)
            .unwrap_or_default();
        let combined = format!("{existing}\n\n# Sessions\n{blob}");
        let prompt_input: String = combined.chars().take(32_000).collect();

        let (consolidated, reason_tag) =
            run_consolidate(&prompt_input, consolidator, cancel).await;

        // W10: NO_REPLY is the exact return value meaning "no durable
        // signals". A substring check dropped real consolidations whose
        // text merely *mentions* the sentinel (e.g. a user discussing the
        // sentinel itself) — compare against the exact sentinel value.
        if trim_full(&consolidated).is_empty() || consolidated == "NO_REPLY" {
            return Ok(DreamResult {
                did_run: false,
                dream_reason: if reason_tag == "extractive" {
                    "extractive_no_signal".to_string()
                } else {
                    "no_signal_after_fallback".to_string()
                },
            });
        }
        self.storage
            .append_memory(MemoryScope::Workspace, &consolidated)?;
        // Only delete session logs that were included in the consolidation
        // blob — older logs beyond the cap must not be wiped. W10: a failed
        // deletion used to be silently swallowed, so the next dream would
        // re-consolidate the same logs and duplicate the memory entry.
        for url in &consumed {
            if let Err(error) = fs::remove_file(url) {
                return Err(std::io::Error::other(format!(
                    "the consolidated memory was appended, but the consumed session log {} could not be deleted: {error} — the next dream would duplicate this consolidation",
                    url.display()
                )));
            }
        }
        self.index.reindex(&self.storage);
        MemoryDream::record_consolidation(&self.storage.dream_lock_file());
        let success_reason = match reason_tag {
            "llm" => "consolidated_llm",
            "llm_empty_extractive_fallback" | "llm_error_extractive_fallback" => reason_tag,
            _ => "consolidated_extractive",
        };
        Ok(DreamResult {
            did_run: true,
            dream_reason: success_reason.to_string(),
        })
    }

    pub fn inject_recovery(&self, query: &str) -> Option<String> {
        let recovery: Vec<String> = self
            .index
            .all_chunks()
            .iter()
            .filter(|chunk| chunk.source == "compaction_recovery")
            .map(|chunk| chunk.text.clone())
            .collect();
        if !recovery.is_empty() {
            let body: Vec<&str> = recovery
                .iter()
                .rev()
                .take(5)
                .rev()
                .map(String::as_str)
                .collect();
            return Some(format!(
                "# Memory recovery after compaction\n\n{}",
                body.join("\n\n")
            ));
        }
        self.recall_block(query)
    }

    pub fn mark_compaction_recovery(&self, text: &str) {
        let chunk = MemoryChunk::new(
            "compaction://recovery",
            "compaction_recovery",
            text.to_string(),
            1,
            1,
        );
        if let Err(error) = self.index.upsert(chunk) {
            // W10: a recovery chunk that fails to persist silently vanished
            // across restart — the post-compaction session then had no
            // memory recovery with no trace.
            eprintln!(
                "vibe-harness: compaction recovery chunk could not be persisted to {}: {error}. Memory recovery after compaction will be missing this note.",
                self.storage.index_file().display()
            );
        }
    }
}

/// The dream consolidator (Swift `MemoryConsolidating`): the extractive
/// default, a test-injected closure, or one LLM chat completion.
pub enum DreamConsolidator<'a> {
    /// The extractive default — also the fail-open target for every
    /// LLM failure (Swift `ExtractiveMemoryConsolidator`).
    Extractive,
    /// Test/host injection (Swift `ClosureMemoryConsolidator`).
    Closure(&'a (dyn Fn(&str) -> Result<String, String> + Send + Sync)),
    /// One short no-tools chat completion on the turn's backend + model
    /// (Swift `LLMMemoryConsolidator`).
    Llm {
        client: &'a reqwest::Client,
        backend: &'a vibe_protocol::BackendConfig,
        model: &'a str,
    },
}

/// Swift `LLMMemoryConsolidator.systemPrompt`, verbatim.
pub const LLM_CONSOLIDATOR_SYSTEM_PROMPT: &str = "You consolidate project agent session notes into durable MEMORY.\nOutput ONLY concise markdown: decisions, constraints, open todos, files that matter.\nNo preamble. No tool calls. If nothing durable, reply exactly: NO_REPLY";

/// Swift `LLMMemoryConsolidator` input clip: the first 24 000 characters
/// of the (already 32 000-clipped) prompt input.
const LLM_CONSOLIDATOR_MAX_INPUT_CHARS: usize = 24_000;

/// One short no-tools chat completion (Swift `LLMMemoryConsolidator.consolidate`):
/// temperature 0.2, max_tokens 600, top_p at the `ChatRequest::new` default
/// (0.95, the Swift's own `SamplingParams` default), no tools, no reasoning
/// replay. Only content deltas are accumulated (Swift ignores reasoning/
/// toolCall/usage chunks). Any backend error propagates to the caller's
/// extractive fail-open — it never aborts the turn.
async fn llm_consolidate(
    client: &reqwest::Client,
    backend: &vibe_protocol::BackendConfig,
    model: &str,
    prompt_input: &str,
    cancel: &CancellationToken,
) -> Result<String, crate::backend::BackendError> {
    let clipped: String = prompt_input
        .chars()
        .take(LLM_CONSOLIDATOR_MAX_INPUT_CHARS)
        .collect();
    let mut request = crate::backend::ChatRequest::new(
        model,
        LLM_CONSOLIDATOR_SYSTEM_PROMPT,
        vec![ChatMessage::user(clipped)],
        Vec::new(),
    );
    request.temperature = 0.2;
    request.max_tokens = Some(600);
    let completion =
        crate::backend::stream_completion(client, backend, &request, cancel, &mut |_| {})
            .await?;
    Ok(completion.content.trim().to_string())
}

/// Apply the optional consolidator with extractive fail-open (Swift
/// `MemoryBackend.runConsolidate`): no consolidator → extractive; an LLM/closure
/// result that is empty or exactly `NO_REPLY` → extractive with
/// `llm_empty_extractive_fallback`; any error → extractive with
/// `llm_error_extractive_fallback`. A model error never aborts the turn.
///
/// Deliberate deviation from Swift, kept consistent with the W10 fix:
/// Swift tests the sentinel with `contains`, which drops real
/// consolidations that merely mention `NO_REPLY` mid-document. This port
/// uses exact-match at BOTH the consolidator and the `dream_if_needed`
/// gate so the sentinel policy is one rule, not two contradictory ones.
async fn run_consolidate(
    prompt_input: &str,
    consolidator: Option<&DreamConsolidator<'_>>,
    cancel: &CancellationToken,
) -> (String, &'static str) {
    let Some(consolidator) = consolidator else {
        return (
            MemoryDream::extractive_consolidate(prompt_input),
            "extractive",
        );
    };
    let llm_result: Result<String, ()> = match consolidator {
        DreamConsolidator::Extractive => {
            return (
                MemoryDream::extractive_consolidate(prompt_input),
                "extractive",
            );
        }
        DreamConsolidator::Closure(consolidate) => consolidate(prompt_input).map_err(|_| ()),
        DreamConsolidator::Llm {
            client,
            backend,
            model,
        } => {
            llm_consolidate(client, backend, model, prompt_input, cancel)
                .await
                .map_err(|_| ())
        }
    };
    match llm_result {
        Ok(text) if !trim_full(&text).is_empty() && text.trim() != "NO_REPLY" => {
            (text, "llm")
        }
        Ok(_) => (
            MemoryDream::extractive_consolidate(prompt_input),
            "llm_empty_extractive_fallback",
        ),
        Err(()) => (
            MemoryDream::extractive_consolidate(prompt_input),
            "llm_error_extractive_fallback",
        ),
    }
}

fn role_raw(message: &ChatMessage) -> &'static str {
    match message.role {
        crate::conversation::Role::System => "system",
        crate::conversation::Role::User => "user",
        crate::conversation::Role::Assistant => "assistant",
        crate::conversation::Role::Tool => "tool",
    }
}

// ─────────────────────── MemoryUpdateReminder ─────────────────────────────

/// Mid-turn reminder payload when `memory` writes durable notes (port of
/// AgentCore `MemoryUpdateReminder`). The reminder is folded into the tool
/// content (and carried in `extras`) so the model treats just-written memory
/// as current for the rest of the turn.
pub struct MemoryUpdateReminder;

impl MemoryUpdateReminder {
    pub const EXTRAS_KEY: &'static str = "memory_update";
    pub const HEADING: &'static str = "# System reminder — memory update";
    pub const DEFAULT_MAX_CHARS: usize = 400;
    const WRITE_ACTIONS: [&'static str; 3] = ["remember", "log_decision", "write_handoff"];

    pub fn should_emit(action: &str, is_error: bool, body: &str) -> bool {
        !is_error && Self::WRITE_ACTIONS.contains(&action) && !trim_full(body).is_empty()
    }

    pub fn format(action: &str, body: &str) -> String {
        Self::format_with(action, body, Self::DEFAULT_MAX_CHARS)
    }

    pub fn format_with(action: &str, body: &str, max_chars: usize) -> String {
        format!(
            "{}\nAction: {}\nThe following was just written to project memory. The cached memory block in the system prompt is stale until the next user turn — treat this as current.\n\n{}",
            Self::HEADING,
            action,
            Self::clip(body, max_chars)
        )
    }

    pub fn clip(body: &str, max_chars: usize) -> String {
        let trimmed = trim_full(body);
        if trimmed.chars().count() <= max_chars {
            return trimmed.to_string();
        }
        format!("{}…", trimmed.chars().take(max_chars).collect::<String>())
    }

    pub fn is_memory_update(text: &str) -> bool {
        trim_full(text).starts_with(Self::HEADING)
    }

    /// Successful write → ack content + reminder payload.
    pub fn result(
        content: impl Into<String>,
        action: &str,
        body: &str,
        mutated_paths: Vec<String>,
    ) -> ToolOutcome {
        if !Self::should_emit(action, false, body) {
            return ToolOutcome {
                content: content.into(),
                mutated_paths,
                ..ToolOutcome::default()
            };
        }
        let reminder = Self::format(action, body);
        let mut outcome = ToolOutcome {
            content: format!("{}\n\n{}", content.into(), reminder),
            mutated_paths,
            ..ToolOutcome::default()
        };
        outcome
            .extras
            .insert(Self::EXTRAS_KEY.to_string(), reminder);
        outcome
    }
}

// ──────────────────────────── the three tools ─────────────────────────────

/// Header written exactly once, the first time DECISIONS.md is created.
pub const DECISIONS_HEADER: &str = "# Design Decisions\n\nThis file is maintained automatically. Each entry records a non-obvious design choice with its rationale so future sessions don't re-litigate settled decisions.\n";

fn iso_timestamp() -> String {
    iso8601_now()
}

fn relative_path(url: &Path, base: &Path) -> String {
    let base_text = base.to_string_lossy();
    let base_text = if base_text.ends_with('/') {
        base_text.to_string()
    } else {
        format!("{base_text}/")
    };
    let url_text = url.to_string_lossy();
    if let Some(stripped) = url_text.strip_prefix(&base_text) {
        return stripped.to_string();
    }
    url_text.to_string()
}

fn resolve_memory_path(args: &Value, default_name: &str, base: &Path) -> PathBuf {
    match arg_opt_str(args, "path").filter(|p| !p.is_empty()) {
        Some(path) => resolve_path(path, base),
        None => base.join(default_name),
    }
}

fn confine_or_error(runtime: &ToolRuntime, raw: &str) -> Option<ToolOutcome> {
    if path_confined(&runtime.workspace, raw, runtime.full_access()) {
        return None;
    }
    Some(ToolOutcome::error(format!(
        "Path '{raw}' is outside the project/worktree root. VibeCode3 confines writes to the open project."
    )))
}

/// The `memory` tool — write/append project memory (Swift `MemoryTool`).
pub fn tool_memory(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let Some(action_raw) = arg_opt_str(args, "action") else {
        return ToolOutcome::error("memory: Missing string 'action'");
    };
    let lowered = action_raw.to_lowercase();
    let action = if lowered == "log_design_decision" {
        "log_decision".to_string()
    } else {
        lowered
    };
    // Swift's ToolContext.workingDirectory == worktree ?? project root;
    // ToolRuntime.workspace is the same workspace root.
    let base = runtime.workspace.clone();
    match action.as_str() {
        "log_decision" => memory_log_decision(runtime, args, &base),
        "write_handoff" => memory_write_handoff(runtime, args, &base),
        "read" => memory_read(runtime, args, &base),
        "remember" => memory_remember(runtime, args, &base),
        other => ToolOutcome::error(format!(
            "Unknown action '{other}'. Use log_decision, write_handoff, read, or remember."
        )),
    }
}

fn memory_log_decision(runtime: &ToolRuntime, args: &Value, base: &Path) -> ToolOutcome {
    let decision = trim_full(arg_opt_str(args, "decision").unwrap_or("")).to_string();
    let rationale = trim_full(arg_opt_str(args, "rationale").unwrap_or("")).to_string();
    let avoid = trim_full(arg_opt_str(args, "avoid").unwrap_or("")).to_string();
    if decision.is_empty() || rationale.is_empty() {
        return ToolOutcome::error(
            "Error: `decision` and `rationale` are both required for log_decision.",
        );
    }
    let raw_path = arg_opt_str(args, "path")
        .filter(|p| !p.is_empty())
        .unwrap_or("DECISIONS.md");
    let url = resolve_memory_path(args, "DECISIONS.md", base);
    if let Some(error) = confine_or_error(runtime, raw_path) {
        return error;
    }
    let timestamp = iso_timestamp();
    let mut entry = format!(
        "\n---\n\n## {timestamp}\n\n**Decision:** {decision}\n\n**Rationale:** {rationale}\n"
    );
    if !avoid.is_empty() {
        entry.push_str(&format!("\n**Avoid:** {avoid}\n"));
    }
    if let Some(parent) = url.parent() {
        let _ = fs::create_dir_all(parent);
    }
    // T13 parity (main): a failed checkpoint capture refuses the mutation —
    // the memory tool captures DECISIONS.md's pre-state, and mutating
    // without it would lose the rewind forever while reporting success.
    if !runtime.checkpoints.capture_before(&runtime.turn_id, &url) {
        return ToolOutcome::error(format!(
            "memory: checkpoint persistence failed before mutation: the pre-mutation snapshot of {} could not be saved. No changes were made.",
            url.display()
        ));
    }
    if !url.exists() {
        if let Err(error) = write_atomic(&url, DECISIONS_HEADER) {
            return ToolOutcome::error(format!("Error creating {}: {error}", url.display()));
        }
    }
    let append = fs::OpenOptions::new().append(true).open(&url);
    match append {
        Err(_) => ToolOutcome::error(format!(
            "Error: could not open {} for writing.",
            url.display()
        )),
        Ok(mut handle) => {
            if let Err(error) = handle.write_all(entry.as_bytes()) {
                return ToolOutcome::error(format!(
                    "Error appending to {}: {error}",
                    url.display()
                ));
            }
            let mut note = decision.clone();
            note.push_str(&format!("\nRationale: {rationale}"));
            if !avoid.is_empty() {
                note.push_str(&format!("\nAvoid: {avoid}"));
            }
            MemoryUpdateReminder::result(
                format!("Decision logged to {}.", url.display()),
                "log_decision",
                &note,
                vec![relative_path(&url, base)],
            )
        }
    }
}

fn memory_write_handoff(runtime: &ToolRuntime, args: &Value, base: &Path) -> ToolOutcome {
    let summary = trim_full(arg_opt_str(args, "summary").unwrap_or("")).to_string();
    let next_steps = trim_full(arg_opt_str(args, "nextSteps").unwrap_or("")).to_string();
    let current_state = trim_full(arg_opt_str(args, "currentState").unwrap_or("")).to_string();
    if summary.is_empty() {
        return ToolOutcome::error("Error: `summary` is required for write_handoff.");
    }
    let raw_path = arg_opt_str(args, "path")
        .filter(|p| !p.is_empty())
        .unwrap_or("SESSION_HANDOFF.md");
    let url = resolve_memory_path(args, "SESSION_HANDOFF.md", base);
    if let Some(error) = confine_or_error(runtime, raw_path) {
        return error;
    }
    let timestamp = iso_timestamp();
    let date_only: String = timestamp.chars().take(10).collect();
    let state_section = if current_state.is_empty() {
        "Not recorded.".to_string()
    } else {
        current_state
    };
    let next_section = if next_steps.is_empty() {
        "Not recorded.".to_string()
    } else {
        next_steps
    };
    let content = format!(
        "# Session Handoff — {date_only}\n\n> Generated at {timestamp}. Read this before making any changes in a new session.\n\n## What Was Done\n\n{summary}\n\n## Current Build / Test State\n\n{state_section}\n\n## Next Steps (in priority order)\n\n{next_section}\n\n---\n*Read DECISIONS.md for architectural context on past choices.*"
    );
    // T13 parity (main): a failed checkpoint capture refuses the mutation.
    if !runtime.checkpoints.capture_before(&runtime.turn_id, &url) {
        return ToolOutcome::error(format!(
            "memory: checkpoint persistence failed before mutation: the pre-mutation snapshot of {} could not be saved. No changes were made.",
            url.display()
        ));
    }
    match write_atomic(&url, &content) {
        Ok(()) => MemoryUpdateReminder::result(
            format!("Session handoff written to {}.", url.display()),
            "write_handoff",
            &summary,
            vec![relative_path(&url, base)],
        ),
        Err(error) => ToolOutcome::error(format!("Error writing handoff: {error}")),
    }
}

fn memory_read(runtime: &ToolRuntime, args: &Value, base: &Path) -> ToolOutcome {
    let url = match arg_opt_str(args, "path").filter(|p| !p.is_empty()) {
        Some(path) => {
            let resolved = resolve_path(path, base);
            // T8: explicit paths get the same read confinement as
            // `read_file` — without this, `memory action=read
            // path=~/.ssh/id_ed25519` read any file on disk while the
            // write actions were already confined.
            let canonical = crate::tools::canonical_for_read(&resolved);
            if !crate::tools::read_allowed(runtime, &canonical) {
                return ToolOutcome::error(format!(
                    "Error reading {path}: path is outside the workspace."
                ));
            }
            resolved
        }
        None => {
            let which = arg_opt_str(args, "file")
                .unwrap_or("decisions")
                .to_lowercase();
            let name = match which.as_str() {
                "handoff" => "SESSION_HANDOFF.md",
                "memory" => "MEMORY.md",
                _ => "DECISIONS.md",
            };
            base.join(name)
        }
    };
    match fs::read_to_string(&url) {
        Ok(text) => ToolOutcome::ok(text),
        Err(_) => ToolOutcome::error(format!("Error: could not read {}.", url.display())),
    }
}

fn memory_remember(runtime: &ToolRuntime, args: &Value, base: &Path) -> ToolOutcome {
    let text = trim_full(
        arg_opt_str(args, "text")
            .or_else(|| arg_opt_str(args, "decision"))
            .unwrap_or(""),
    )
    .to_string();
    if text.is_empty() {
        return ToolOutcome::error("Error: `text` is required for remember.");
    }
    let backend = MemoryBackend::new(base, Some(engine_memory_root(&runtime.store_dir)));
    if let Err(error) = backend.remember(&text) {
        return ToolOutcome::error(format!("Error remembering: {error}"));
    }
    // Keep DECISIONS.md human-readable export when rationale present. W10:
    // the discarded export result used to report clean success while the
    // DECISIONS.md write silently never happened — the ack must say so.
    let mut export_note = String::new();
    if arg_opt_str(args, "rationale")
        .map(|r| !trim_full(r).is_empty())
        .unwrap_or(false)
    {
        let export = memory_log_decision(runtime, args, base);
        if export.is_error {
            export_note = format!(
                "\n\nWarning: the memory was written, but the human-readable DECISIONS.md export failed: {}",
                export.content
            );
        }
    }
    let clipped: String = text.chars().take(80).collect();
    MemoryUpdateReminder::result(
        format!("Remembered in workspace memory ({clipped}…).{export_note}"),
        "remember",
        &text,
        Vec::new(),
    )
}

/// The `memory_search` tool (Swift `MemorySearchTool`).
pub fn tool_memory_search(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let query = match arg_str(args, "query") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("memory_search: {error}")),
    };
    let max = arg_i64(args, "max_results").unwrap_or(8).clamp(1, 20) as usize;
    let backend = MemoryBackend::new(
        &runtime.workspace,
        Some(engine_memory_root(&runtime.store_dir)),
    );
    let hits = backend.search(query, max);
    if hits.is_empty() {
        return ToolOutcome::ok(format!("No memory hits for query: {query}"));
    }
    let mut lines = vec![format!("# Memory search results for: {query}")];
    for (index, hit) in hits.iter().enumerate() {
        lines.push(format!(
            "{}. [{}] score={:.2} id={}",
            index + 1,
            hit.chunk.source,
            hit.score,
            hit.chunk.id
        ));
        lines.push(format!("   {}", hit.snippet.replace('\n', " ")));
    }
    ToolOutcome::ok(lines.join("\n"))
}

/// The `memory_get` tool (Swift `MemoryGetTool`).
pub fn tool_memory_get(runtime: &ToolRuntime, args: &Value) -> ToolOutcome {
    let chunk_id = match arg_str(args, "chunk_id") {
        Ok(value) => value,
        Err(error) => return ToolOutcome::error(format!("memory_get: {error}")),
    };
    let backend = MemoryBackend::new(
        &runtime.workspace,
        Some(engine_memory_root(&runtime.store_dir)),
    );
    match backend.get(chunk_id) {
        None => ToolOutcome::error(format!("Unknown chunk_id: {chunk_id}")),
        Some(chunk) => ToolOutcome::ok(format!(
            "# Memory chunk {}\nsource: {}\npath: {}\nlines: {}-{}\n\n{}",
            chunk.id, chunk.source, chunk.path, chunk.start_line, chunk.end_line, chunk.text
        )),
    }
}

// ──────────────────────────────── tests ───────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{ChatMessage, Role};
    use crate::tools::test_support::harness;
    use serde_json::json;
    use vibe_protocol::ExecutionMode;

    /// Mirrors Swift's test fixture: explicit storage dirs, ephemeral=false.
    fn make_backend(_label: &str) -> (MemoryBackend, tempfile::TempDir) {
        let root = tempfile::tempdir().expect("memory test root");
        let storage = MemoryStorage::with_dirs(
            root.path().join("g"),
            root.path().join("w"),
            root.path(),
            false,
        );
        storage.ensure_dirs().unwrap();
        let index = MemoryIndex::load(&storage.index_file());
        (MemoryBackend::with_parts(storage, index), root)
    }

    fn message(role: Role, content: &str) -> ChatMessage {
        ChatMessage::new(role, content)
    }

    // ── GrokPortMemoryTests mirrors ──

    #[test]
    fn remember_then_search_retrieves_fact() {
        let (backend, _root) = make_backend("grok-1");
        backend
            .remember("Decision: use worktree isolation for all agent edits to protect main.")
            .unwrap();
        let hits = backend.search("worktree isolation agent edits", 5);
        assert!(
            !hits.is_empty(),
            "expected a search hit for the planted decision"
        );
        let blob = hits
            .iter()
            .map(|hit| hit.snippet.clone())
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        assert!(
            blob.contains("worktree") || blob.contains("isolation"),
            "hit should mention worktree/isolation, got: {blob}"
        );
    }

    #[tokio::test]
    async fn dream_consolidates_session_log() {
        let cancel = CancellationToken::new();
        let (backend, _root) = make_backend("grok-2");
        backend
            .write_session_log(
                "session-1",
                "# Session\n- **user:** Should we use worktrees?\n- **assistant:** Decision: always use git worktrees for agent edits.",
            )
            .unwrap();
        let ran = backend
            .dream_if_needed_with(1, 0.0, None, &cancel)
            .await
            .unwrap();
        assert!(
            ran.did_run,
            "dream should run with one session log: {}",
            ran.dream_reason
        );
        let mem = backend
            .storage
            .read_memory(MemoryScope::Workspace)
            .unwrap_or_default();
        assert!(
            mem.to_lowercase().contains("worktree")
                || mem.to_lowercase().contains("decision")
                || mem.to_lowercase().contains("session"),
            "workspace memory should contain consolidated content: {}",
            mem.chars().take(300).collect::<String>()
        );
    }

    #[test]
    fn recall_block_non_empty_after_remember() {
        let (backend, _root) = make_backend("grok-3");
        backend
            .remember("Avoid full-file rewrites on large Swift sources.")
            .unwrap();
        let block = backend
            .recall_block("Swift rewrites avoid full file")
            .unwrap();
        assert!(
            block.contains("Retrieved") || block.to_lowercase().contains("avoid"),
            "{block}"
        );
    }

    #[tokio::test]
    async fn end_turn_capture_flushes_then_dream_consolidates() {
        let (backend, _root) = make_backend("grok-4");
        assert!(backend.storage.list_session_logs().is_empty());
        let cancel = CancellationToken::new();
        let empty_dream = backend
            .dream_if_needed_with(1, 0.0, None, &cancel)
            .await
            .unwrap();
        assert!(!empty_dream.did_run);

        let messages = vec![
            message(
                Role::User,
                "Should we isolate agent edits with git worktrees?",
            ),
            message(
                Role::Assistant,
                "Decision: always use git worktrees for agent edits to protect main.",
            ),
        ];
        let ran = backend
            .end_turn_capture_with("session-2", &messages, true, 16, 1, 0.0, None, &cancel)
            .await
            .unwrap();
        assert!(
            ran.did_flush && ran.did_dream,
            "endTurnCapture should flush then dream: {ran:?}"
        );
        let mem = backend
            .storage
            .read_memory(MemoryScope::Workspace)
            .unwrap_or_default();
        assert!(
            mem.to_lowercase().contains("worktree") || mem.to_lowercase().contains("decision"),
            "expected consolidated memory after end-turn flush: {}",
            mem.chars().take(400).collect::<String>()
        );
    }

    #[tokio::test]
    async fn end_turn_capture_skips_trivial_user_only() {
        let (backend, _root) = make_backend("grok-5");
        let cancel = CancellationToken::new();
        backend
            .end_turn_capture("session-3", &[message(Role::User, "hi")], true, None, &cancel)
            .await
            .unwrap();
        assert!(backend.storage.list_session_logs().is_empty());
    }

    #[test]
    fn memory_tool_schema_includes_text_for_remember() {
        let schema = crate::tools::tool_schemas()
            .into_iter()
            .find(|schema| schema.name == "memory")
            .expect("memory tool schema registered");
        assert!(schema.parameters["properties"].get("text").is_some());
        assert!(schema.parameters["required"].as_array().unwrap()[0] == "action");
    }

    #[test]
    fn session_logs_do_not_overwrite_same_day_same_conversation() {
        let (backend, _root) = make_backend("grok-6");
        backend.write_session_log("sid-1234", "# first\n").unwrap();
        backend.write_session_log("sid-1234", "# second\n").unwrap();
        let logs = backend.storage.list_session_logs();
        assert_eq!(logs.len(), 2, "expected unique session log files");
    }

    #[tokio::test]
    async fn end_turn_capture_default_throttle_skips_immediate_second_dream() {
        let cancel = CancellationToken::new();
        let (backend, _root) = make_backend("grok-7");
        let messages = vec![
            message(
                Role::User,
                "Decision topic: use worktrees for isolation please",
            ),
            message(
                Role::Assistant,
                "Decision: always use git worktrees for agent edits.",
            ),
        ];
        let first = backend
            .end_turn_capture_with("s-a", &messages, true, 16, 1, 0.0, None, &cancel)
            .await
            .unwrap();
        assert!(first.did_dream);
        // Default min_hours = 1 must skip re-consolidation immediately.
        let second = backend
            .end_turn_capture("s-b", &messages, true, None, &cancel)
            .await
            .unwrap();
        assert!(
            !second.did_dream,
            "second dream should be throttled by min_hours default"
        );
        assert_eq!(second.dream_reason, "too_soon");
        assert!(!backend.storage.list_session_logs().is_empty());
    }

    // ── PhaseCMemoryDreamTests mirrors ──

    #[test]
    fn flush_decision_skips_empty_and_trivial() {
        let empty = MemoryBackend::flush_decision(&[]);
        assert!(!empty.should_flush);
        assert_eq!(empty.reason, "empty_messages");
        let trivial = MemoryBackend::flush_decision(&[message(Role::User, "hi")]);
        assert!(!trivial.should_flush);
        assert_eq!(trivial.reason, "trivial_transcript");
    }

    #[test]
    fn flush_decision_accepts_assistant_or_long_user() {
        let asst = MemoryBackend::flush_decision(&[
            message(Role::User, "x"),
            message(Role::Assistant, "Working on it."),
        ]);
        assert!(asst.should_flush);
        assert_eq!(asst.reason, "ok");
        let long_user = MemoryBackend::flush_decision(&[message(Role::User, &"a".repeat(20))]);
        assert!(long_user.should_flush);
    }

    #[test]
    fn flush_decision_accepts_tool_substance() {
        let tool_only = MemoryBackend::flush_decision(&[message(Role::User, "ok"), {
            let mut tool = message(Role::Tool, "Edited Sources/Foo.swift");
            tool.tool_call_id = Some("c1".into());
            tool
        }]);
        assert!(
            tool_only.should_flush,
            "tool results should fuel session logs"
        );
    }

    #[test]
    fn dream_evaluate_not_enough_sessions() {
        let lock = std::env::temp_dir().join(format!("dream-lock-{}", uuid::Uuid::new_v4()));
        let gate = MemoryDream::evaluate(&lock, 0, 1, 0.0, unix_now());
        assert!(!gate.should_run);
        assert_eq!(gate.reason, "not_enough_sessions");
    }

    #[test]
    fn dream_evaluate_too_soon() {
        let root = tempfile::tempdir().unwrap();
        let lock = root.path().join(".dream-lock");
        MemoryDream::record_consolidation(&lock);
        let gate = MemoryDream::evaluate(&lock, 2, 1, 1.0, unix_now());
        assert!(!gate.should_run);
        assert_eq!(gate.reason, "too_soon");
    }

    #[test]
    fn dream_evaluate_ok_when_no_lock() {
        let lock = std::env::temp_dir().join(format!("missing-lock-{}", uuid::Uuid::new_v4()));
        let gate = MemoryDream::evaluate(&lock, 1, 1, 1.0, unix_now());
        assert!(gate.should_run);
        assert_eq!(gate.reason, "ok");
    }

    #[tokio::test]
    async fn end_turn_flush_without_dream_when_disabled() {
        let cancel = CancellationToken::new();
        let (backend, _root) = make_backend("pc3-1");
        let messages = vec![
            message(Role::User, "Please use worktrees for agent edits."),
            message(Role::Assistant, "Decision: always use git worktrees."),
        ];
        let cancel = CancellationToken::new();
        let result = backend
            .end_turn_capture_with("s-c", &messages, false, 16, 1, 0.0, None, &cancel)
            .await
            .unwrap();
        assert!(result.did_flush);
        assert_eq!(result.flush_reason, "ok");
        assert!(!result.did_dream);
        assert_eq!(result.dream_reason, "dream_disabled");
        assert!(!backend.storage.list_session_logs().is_empty());
    }

    #[tokio::test]
    async fn end_turn_skips_trivial_does_not_flush() {
        let cancel = CancellationToken::new();
        let (backend, _root) = make_backend("pc3-2");
        let cancel = CancellationToken::new();
        let result = backend
            .end_turn_capture_with("s-d", &[message(Role::User, "yo")], true, 16, 1, 0.0, None, &cancel)
            .await
            .unwrap();
        assert!(!result.did_flush);
        assert_eq!(result.flush_reason, "trivial_transcript");
        assert!(!result.did_dream);
        assert!(backend.storage.list_session_logs().is_empty());
    }

    #[tokio::test]
    async fn end_turn_flush_then_dream_consolidates_extractive() {
        let cancel = CancellationToken::new();
        let (backend, _root) = make_backend("pc3-3");
        let messages = vec![
            message(
                Role::User,
                "Should we isolate agent edits with git worktrees?",
            ),
            message(
                Role::Assistant,
                "Decision: always use git worktrees for agent edits to protect main.",
            ),
        ];
        let result = backend
            .end_turn_capture_with("s-e", &messages, true, 16, 1, 0.0, None, &cancel)
            .await
            .unwrap();
        assert!(result.did_flush);
        assert!(result.did_dream, "dream_reason={}", result.dream_reason);
        assert_eq!(result.dream_reason, "consolidated_extractive");
        let mem = backend
            .storage
            .read_memory(MemoryScope::Workspace)
            .unwrap_or_default();
        assert!(
            mem.to_lowercase().contains("worktree") || mem.to_lowercase().contains("decision"),
            "{}",
            mem.chars().take(400).collect::<String>()
        );
    }

    #[tokio::test]
    async fn dream_logs_too_thin_skips_without_appending_memory() {
        let cancel = CancellationToken::new();
        let (backend, _root) = make_backend("pc3-4");
        backend.write_session_log("tiny", "x").unwrap();
        let dream = backend
            .dream_if_needed_with(1, 0.0, None, &cancel)
            .await
            .unwrap();
        assert!(!dream.did_run);
        assert_eq!(dream.dream_reason, "logs_too_thin");
        assert!(
            backend
                .storage
                .read_memory(MemoryScope::Workspace)
                .is_none()
        );
        // Thin skip must not stamp the lock — a later fat log should still dream.
        backend
            .write_session_log("fat", &"Decision: use worktrees for isolation.\n".repeat(8))
            .unwrap();
        let later = backend
            .dream_if_needed_with(1, 1.0, None, &cancel)
            .await
            .unwrap();
        assert!(
            later.did_run,
            "thin skip must not lock out a later consolidation: {}",
            later.dream_reason
        );
    }

    #[test]
    fn extractive_no_signal_returns_no_reply() {
        let out = MemoryDream::extractive_consolidate("hello world\nno durable markers");
        assert_eq!(out, "NO_REPLY");
    }

    #[test]
    fn dream_constants_match_swift() {
        assert_eq!(MemoryDream::DEFAULT_MIN_HOURS, 1.0);
        assert_eq!(MemoryDream::DEFAULT_MIN_SESSIONS, 1);
        assert_eq!(MemoryDream::DEFAULT_MIN_USER_CHARS, 16);
        assert_eq!(MemoryDream::MAX_SESSION_LOGS_PER_DREAM, 12);
        assert_eq!(MemoryDream::MIN_SESSION_BLOB_CHARS, 48);
    }

    // ── scoring math (Swift constants, verbatim) ──

    fn tokens(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn scoring_math_matches_swift_constants() {
        let t = 1_000_000.0;
        // No hits → 0.
        assert_eq!(
            score(&tokens(&["alpha"]), "beta beta", "session", t, t),
            0.0
        );
        // Full coverage, no decay → 1.0 (ratio 1 * weight 1.0 * decay 1).
        assert!((score(&tokens(&["alpha"]), "alpha machine", "session", t, t) - 1.0).abs() < 1e-9);
        // Partial coverage: 1 of 2 tokens → 0.5.
        assert!(
            (score(
                &tokens(&["alpha", "gamma"]),
                "alpha things",
                "session",
                t,
                t
            ) - 0.5)
                .abs()
                < 1e-9
        );
        // Workspace weight 1.15: 0.5 coverage → 0.575.
        assert!(
            (score(
                &tokens(&["alpha", "gamma"]),
                "alpha things",
                "workspace",
                t,
                t
            ) - 0.575)
                .abs()
                < 1e-9
        );
        // Tool weight 1.05: 0.5 coverage → 0.525.
        assert!(
            (score(&tokens(&["alpha", "gamma"]), "alpha things", "tool", t, t) - 0.525).abs()
                < 1e-9
        );
        // Session half-life 14 days: full hit decays to one half.
        assert!(
            (score(
                &tokens(&["alpha"]),
                "alpha machine",
                "session",
                t,
                t + 14.0 * 86_400.0
            ) - 0.5)
                .abs()
                < 1e-6
        );
        // Workspace half-life 180 days: full hit decays to one half.
        assert!(
            (score(
                &tokens(&["alpha"]),
                "alpha machine",
                "workspace",
                t,
                t + 180.0 * 86_400.0
            ) - 0.575)
                .abs()
                < 1e-6
        );
        // Whole-phrase bonus (+0.15) then cap at min(1.0, …).
        assert_eq!(
            score(
                &tokens(&["alpha", "beta"]),
                "alpha beta combo",
                "session",
                t,
                t
            ),
            1.0
        );
        // Cap applies after weight: 1.0 * 1.15 → 1.0.
        assert_eq!(
            score(&tokens(&["alpha"]), "alpha combo", "workspace", t, t),
            1.0
        );
    }

    #[test]
    fn tokenize_drops_stopwords_and_short_tokens() {
        let tokens = tokenize("The AND use worktree isolation");
        assert_eq!(
            tokens,
            vec!["worktree".to_string(), "isolation".to_string()]
        );
    }

    #[test]
    fn search_ranks_keyword_match_over_noise() {
        let (backend, _root) = make_backend("rank");
        backend
            .remember("Decision: use worktree isolation for all agent edits to protect main.")
            .unwrap();
        backend
            .remember("Grocery list: pasta sauce basil parmesan cheese dinner.")
            .unwrap();
        let hits = backend.search("worktree isolation agent edits", 5);
        assert!(!hits.is_empty());
        let top = &hits[0];
        assert!(
            top.snippet.to_lowercase().contains("worktree")
                || top.snippet.to_lowercase().contains("isolation"),
            "top hit should be the planted decision, got: {}",
            top.snippet
        );
        assert!(
            hits.iter()
                .all(|hit| !hit.snippet.to_lowercase().contains("pasta")),
            "noise memory must not outrank or appear beside the real hit"
        );
        // Scoring is real: the winning chunk scores at the cap.
        assert!(top.score > 0.0 && top.score <= 1.0);
    }

    #[test]
    fn recall_block_respects_budget_and_max_results() {
        let (backend, _root) = make_backend("budget");
        backend
            .remember("First fact about alpha widgets one.")
            .unwrap();
        backend
            .remember("Second fact about beta widgets two.")
            .unwrap();
        backend
            .remember("Third fact about gamma widgets three.")
            .unwrap();
        // max_results caps the bullets.
        let block = backend.recall_block_with("widgets fact", 2_400, 1).unwrap();
        assert_eq!(
            block.matches("\n- [").count(),
            1,
            "one bullet only: {block}"
        );
        // Tiny budget still returns the header (Swift counts the header as
        // used before the first line) but adds no bullets.
        let header = "# Retrieved project memory (not exhaustive)\nUse if relevant; call `memory_search` for more. Sources are tagged.";
        let tight = backend
            .recall_block_with("widgets fact", header.chars().count(), 6)
            .unwrap();
        assert_eq!(tight, header);
        // No hits → None (never faked).
        assert!(
            backend
                .recall_block_with("zzzqqq xyzzyx", 2_400, 6)
                .is_none()
        );
    }

    // ── storage rules ──

    #[test]
    fn storage_paths_follow_swift_layout() {
        let root = tempfile::tempdir().unwrap();
        let memroot = root.path().join("memroot");
        let storage = MemoryStorage::new(root.path(), Some(&memroot));
        let hash = MemoryStorage::workspace_hash(root.path());
        assert_eq!(
            storage.workspace_dir,
            root.path().join("memroot").join(&hash)
        );
        assert!(hash.contains('-'), "hash is <slug>-<8hex>: {hash}");
        assert_eq!(hash.rsplit('-').next().unwrap().len(), 8);
        assert_eq!(
            storage.workspace_memory_file(),
            storage.workspace_dir.join("MEMORY.md")
        );
        assert_eq!(
            storage.index_file(),
            storage.workspace_dir.join("index.jsonl")
        );
        assert_eq!(
            storage.dream_lock_file(),
            storage.workspace_dir.join(".dream-lock")
        );
    }

    #[test]
    fn ephemeral_workspace_skips_session_scoped_writes_but_global_persists() {
        let root = tempfile::tempdir().unwrap();
        // A workspace inside the system temp dir is ephemeral (Swift rule).
        let memroot = root.path().join("memroot");
        let storage = MemoryStorage::new(root.path(), Some(&memroot));
        assert!(
            storage.ephemeral,
            "tempdir workspace must be flagged ephemeral"
        );
        storage
            .append_memory(MemoryScope::Workspace, "workspace fact")
            .unwrap();
        assert!(!storage.workspace_memory_file().exists());
        assert!(storage.write_session_log("s", "# log").unwrap().is_none());
        assert!(storage.list_session_logs().is_empty());
        storage
            .append_memory(MemoryScope::Global, "global fact")
            .unwrap();
        let global = storage.read_memory(MemoryScope::Global).unwrap();
        assert!(global.contains("# Memory"));
        assert!(global.contains("global fact"));
        assert!(global.contains("Curated long-term notes for this machine."));
    }

    #[test]
    fn memory_file_format_matches_swift_append_blocks() {
        let root = tempfile::tempdir().unwrap();
        let storage = MemoryStorage::with_dirs(
            root.path().join("g"),
            root.path().join("w"),
            root.path(),
            false,
        );
        storage.ensure_dirs().unwrap();
        storage
            .append_memory(MemoryScope::Workspace, "first fact")
            .unwrap();
        storage
            .append_memory(MemoryScope::Workspace, "second fact")
            .unwrap();
        let text = fs::read_to_string(storage.workspace_memory_file()).unwrap();
        assert!(text.starts_with("# Memory\n\nCurated long-term notes for this project.\n"));
        assert!(text.contains("\n\n## 20"));
        assert!(text.contains("\n\nfirst fact\n"));
        assert!(text.contains("\n\nsecond fact\n"));
        let stamp_count = text.matches("\n\n## ").count();
        assert_eq!(stamp_count, 2, "one stamped block per append: {text}");
    }

    // ── tool round-trip (mission: write via `memory`, read via `memory_get`) ──

    /// A workspace outside the system temp dir so the ephemeral rule (a real
    /// Swift behavior) does not skip the MEMORY.md append. Lives under the
    /// cargo target dir and is cleaned up by the test.
    fn non_ephemeral_workspace(label: &str) -> PathBuf {
        let target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("memory-tool-test-{label}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&target).unwrap();
        target
    }

    #[test]
    fn tool_round_trip_write_search_get() {
        let workspace = non_ephemeral_workspace("roundtrip");
        let env = harness(&workspace);
        let runtime = &env.runtime;

        // Write through the `memory` tool.
        let write = tool_memory(
            runtime,
            &json!({"action": "remember", "text": "Always isolate agent edits in a git worktree to protect main."}),
        );
        assert!(!write.is_error, "{}", write.content);
        assert!(write.content.starts_with("Remembered in workspace memory"));
        assert!(write.extras.contains_key("memory_update"));
        assert!(write.content.contains("# System reminder — memory update"));

        // The memory file really exists under the engine root.
        let hash = MemoryStorage::workspace_hash(&workspace);
        let memory_file = env
            .runtime
            .store_dir
            .join("memory")
            .join(&hash)
            .join("MEMORY.md");
        assert!(memory_file.exists(), "{}", memory_file.display());

        // Search ranks the real hit over noise.
        let search =
            tool_memory_search(runtime, &json!({"query": "worktree isolation agent edits"}));
        assert!(!search.is_error, "{}", search.content);
        assert!(
            search
                .content
                .contains("# Memory search results for: worktree isolation agent edits")
        );
        assert!(search.content.contains("[workspace]"));
        let id = search
            .content
            .lines()
            .find_map(|line| line.split("id=").nth(1).map(|id| id.trim().to_string()))
            .expect("search output includes the chunk id");

        // Read the full chunk back via `memory_get`.
        let get = tool_memory_get(runtime, &json!({"chunk_id": id}));
        assert!(!get.is_error, "{}", get.content);
        assert!(get.content.contains("# Memory chunk"));
        assert!(
            get.content
                .contains("Always isolate agent edits in a git worktree")
        );
        assert!(get.content.contains("source: workspace"));

        // Missing chunk id → explicit error (never faked).
        let missing = tool_memory_get(runtime, &json!({"chunk_id": "does-not-exist"}));
        assert!(missing.is_error);
        assert_eq!(missing.content, "Unknown chunk_id: does-not-exist");

        let _ = fs::remove_dir_all(&workspace);
    }

    #[test]
    fn tool_round_trip_missing_query_and_bounded_results() {
        let workspace = non_ephemeral_workspace("bounded");
        let env = harness(&workspace);
        let runtime = &env.runtime;
        tool_memory(
            runtime,
            &json!({"action": "remember", "text": "Fact alpha bravo charlie delta echo foxtrot golf hotel india juliet."}),
        );
        // max_results is clamped to 1..=20 (Swift min(20, max(1, x))).
        let search = tool_memory_search(
            runtime,
            &json!({"query": "alpha bravo charlie", "max_results": 0}),
        );
        assert!(!search.is_error);
        assert_eq!(
            search.content.matches(". [").count(),
            1,
            "{}",
            search.content
        );
        let search = tool_memory_search(
            runtime,
            &json!({"query": "alpha bravo charlie", "max_results": 99}),
        );
        assert!(!search.is_error);
        assert_eq!(
            search.content.matches(". [").count(),
            1,
            "{}",
            search.content
        );
        // No-hit query reports honestly instead of inventing results.
        let none = tool_memory_search(runtime, &json!({"query": "zzzqqq plugh"}));
        assert!(!none.is_error);
        assert_eq!(none.content, "No memory hits for query: zzzqqq plugh");
        // Missing required argument.
        let missing = tool_memory_search(runtime, &json!({}));
        assert!(missing.is_error);
        assert_eq!(missing.content, "memory_search: Missing string 'query'");

        let _ = fs::remove_dir_all(&workspace);
    }

    // ── tool behaviors (ParityMemoryUpdateTests mirrors) ──

    #[test]
    fn tool_log_decision_writes_file_and_reminder() {
        let workspace = tempfile::tempdir().unwrap();
        let env = harness(workspace.path());
        let outcome = tool_memory(
            &env.runtime,
            &json!({
                "action": "log_decision",
                "decision": "Use extractive compact, not embeddings.",
                "rationale": "ZCode ships semantic recall disabled.",
                "avoid": "sqlite-vec",
            }),
        );
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.starts_with("Decision logged"));
        let extra = outcome.extras.get("memory_update").unwrap();
        assert!(extra.contains("Action: log_decision"));
        assert!(extra.contains("extractive compact"));
        assert!(extra.contains("sqlite-vec"));
        let text = fs::read_to_string(workspace.path().join("DECISIONS.md")).unwrap();
        assert!(text.contains("# Design Decisions"));
        assert!(text.contains("**Decision:** Use extractive compact, not embeddings."));
        assert!(text.contains("**Rationale:** ZCode ships semantic recall disabled."));
        assert!(text.contains("**Avoid:** sqlite-vec"));
        assert_eq!(outcome.mutated_paths, vec!["DECISIONS.md".to_string()]);
    }

    #[test]
    fn tool_write_handoff_writes_template() {
        let workspace = tempfile::tempdir().unwrap();
        let env = harness(workspace.path());
        let outcome = tool_memory(
            &env.runtime,
            &json!({
                "action": "write_handoff",
                "summary": "Shipped 9-section compact.",
                "nextSteps": "memory_update reminder.",
            }),
        );
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.starts_with("Session handoff written"));
        let extra = outcome.extras.get("memory_update").unwrap();
        assert!(extra.contains("Action: write_handoff"));
        let text = fs::read_to_string(workspace.path().join("SESSION_HANDOFF.md")).unwrap();
        assert!(text.contains("# Session Handoff — "));
        assert!(text.contains("## What Was Done\n\nShipped 9-section compact."));
        assert!(text.contains("## Current Build / Test State\n\nNot recorded."));
        assert!(text.contains("## Next Steps (in priority order)\n\nmemory_update reminder."));
        assert!(text.ends_with("*Read DECISIONS.md for architectural context on past choices.*"));
    }

    #[test]
    fn tool_read_actions_and_errors() {
        let workspace = tempfile::tempdir().unwrap();
        fs::write(
            workspace.path().join("DECISIONS.md"),
            "# Design Decisions\n\nplanted\n",
        )
        .unwrap();
        fs::write(
            workspace.path().join("MEMORY.md"),
            "PROJECT_MEMORY_MARKER_C2\n",
        )
        .unwrap();
        let env = harness(workspace.path());
        let runtime = &env.runtime;

        // read decisions (default).
        let read = tool_memory(runtime, &json!({"action": "read"}));
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("planted"));
        assert!(read.extras.is_empty());
        assert!(!read.content.contains("# System reminder"));

        // read file=memory (project MEMORY.md).
        let read_memory = tool_memory(runtime, &json!({"action": "read", "file": "memory"}));
        assert!(!read_memory.is_error, "{}", read_memory.content);
        assert!(read_memory.content.contains("PROJECT_MEMORY_MARKER_C2"));

        // read missing file → error.
        let missing = tool_memory(runtime, &json!({"action": "read", "file": "handoff"}));
        assert!(missing.is_error);
        assert!(missing.content.contains("Error: could not read"));

        // Missing required fields / unknown action / missing action.
        let no_decision = tool_memory(
            runtime,
            &json!({"action": "log_decision", "decision": "only"}),
        );
        assert!(no_decision.is_error);
        assert_eq!(
            no_decision.content,
            "Error: `decision` and `rationale` are both required for log_decision."
        );
        let no_summary = tool_memory(runtime, &json!({"action": "write_handoff"}));
        assert!(no_summary.is_error);
        assert_eq!(
            no_summary.content,
            "Error: `summary` is required for write_handoff."
        );
        let unknown = tool_memory(runtime, &json!({"action": "explode"}));
        assert!(unknown.is_error);
        assert_eq!(
            unknown.content,
            "Unknown action 'explode'. Use log_decision, write_handoff, read, or remember."
        );
        let no_action = tool_memory(runtime, &json!({}));
        assert!(no_action.is_error);
        // log_design_decision is normalized to log_decision (Swift alias).
        let alias = tool_memory(
            runtime,
            &json!({"action": "log_design_decision", "decision": "D", "rationale": "R"}),
        );
        assert!(!alias.is_error, "{}", alias.content);
    }

    #[test]
    fn tool_remember_missing_text_errors_without_reminder() {
        let workspace = tempfile::tempdir().unwrap();
        let env = harness(workspace.path());
        let outcome = tool_memory(&env.runtime, &json!({"action": "remember"}));
        assert!(outcome.is_error);
        assert_eq!(outcome.content, "Error: `text` is required for remember.");
        assert!(outcome.extras.is_empty());
    }

    // ── T8: `memory action=read` confines explicit paths like `read_file` ──

    #[test]
    fn memory_read_confines_explicit_paths_outside_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("DECISIONS.md"), "inside\n").unwrap();
        // A secret outside the workspace (and outside the project root):
        // `~/.ssh`-style targets must not be readable through the memory tool.
        let secret_root = tempfile::tempdir().unwrap();
        let secret = secret_root.path().join("id_ed25519");
        std::fs::write(&secret, "PRIVATE KEY MATERIAL\n").unwrap();

        let mut env = harness(workspace.path());
        env.runtime.permission = ExecutionMode::Approve;

        // Inside the workspace: explicit reads still work.
        let inside = tool_memory(
            &env.runtime,
            &json!({"action": "read", "path": "DECISIONS.md"}),
        );
        assert!(!inside.is_error, "{}", inside.content);
        assert!(inside.content.contains("inside"));

        // Outside the workspace: absolute path, traversal payload, and
        // the `~` expansion are all refused — same contract as `read_file`.
        for path in [
            secret.to_string_lossy().to_string(),
            format!("{}/../pwned", workspace.path().display()),
            "~/".to_string() + ".ssh/id_ed25519",
        ] {
            let denied = tool_memory(&env.runtime, &json!({"action": "read", "path": path}));
            assert!(denied.is_error, "read of {path} must be confined");
            assert!(
                denied.content.contains("path is outside the workspace"),
                "unexpected denial copy for {path}: {}",
                denied.content
            );
            assert!(
                !denied.content.contains("PRIVATE KEY MATERIAL"),
                "the secret must never appear in the result"
            );
        }

        // The default branch (`file=` names) is unaffected in non-full mode.
        let decisions = tool_memory(&env.runtime, &json!({"action": "read"}));
        assert!(!decisions.is_error, "{}", decisions.content);
        assert!(decisions.content.contains("inside"));

        // Full access keeps the read_file contract: reads are unconfined.
        env.runtime.permission = ExecutionMode::Full;
        let allowed = tool_memory(
            &env.runtime,
            &json!({"action": "read", "path": secret.to_string_lossy().to_string()}),
        );
        assert!(!allowed.is_error, "{}", allowed.content);
        assert!(allowed.content.contains("PRIVATE KEY MATERIAL"));
    }

    #[test]
    fn tool_remember_on_ephemeral_workspace_still_acks_but_writes_no_memory() {
        // Swift's own temp-dir tool tests behave this way: ephemeral
        // workspaces skip the MEMORY.md append, the ack + reminder still fire.
        let workspace = tempfile::tempdir().unwrap();
        let env = harness(workspace.path());
        let outcome = tool_memory(
            &env.runtime,
            &json!({"action": "remember", "text": "Always isolate agent edits in a git worktree."}),
        );
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome
                .content
                .starts_with("Remembered in workspace memory")
        );
        assert!(outcome.extras.contains_key("memory_update"));
        let hash = MemoryStorage::workspace_hash(workspace.path());
        let memory_file = env
            .runtime
            .store_dir
            .join("memory")
            .join(&hash)
            .join("MEMORY.md");
        assert!(
            !memory_file.exists(),
            "ephemeral workspace must not persist MEMORY.md"
        );
    }

    // ── MemoryUpdateReminder unit mirrors ──

    #[test]
    fn reminder_formats_and_clips() {
        assert_eq!(MemoryUpdateReminder::EXTRAS_KEY, "memory_update");
        assert!(MemoryUpdateReminder::HEADING.starts_with("# System reminder"));
        let long = "keep-this-fact ".repeat(80);
        let text = MemoryUpdateReminder::format("remember", &long);
        assert!(MemoryUpdateReminder::is_memory_update(&text));
        assert!(text.contains("Action: remember"));
        assert!(text.contains("keep-this-fact"));
        assert!(text.contains("stale"));
        assert!(text.contains('…'), "long body should clip");
        assert_eq!(MemoryUpdateReminder::clip("  hello  ", 400), "hello");
    }

    #[test]
    fn reminder_emits_only_for_write_actions() {
        for action in ["remember", "log_decision", "write_handoff"] {
            assert!(MemoryUpdateReminder::should_emit(action, false, "fact"));
        }
        assert!(!MemoryUpdateReminder::should_emit(
            "read", false, "anything"
        ));
        assert!(!MemoryUpdateReminder::should_emit("remember", true, "fact"));
        assert!(!MemoryUpdateReminder::should_emit("remember", false, "   "));
        assert!(!MemoryUpdateReminder::should_emit("unknown", false, "fact"));
    }

    #[test]
    fn reminder_result_attaches_extras_and_keeps_ack_prefix() {
        let result = MemoryUpdateReminder::result(
            "Remembered in workspace memory (fact…).",
            "remember",
            "prefer patches over rewrites",
            vec!["MEMORY.md".to_string()],
        );
        assert!(!result.is_error);
        assert_eq!(result.mutated_paths, vec!["MEMORY.md".to_string()]);
        assert!(result.content.starts_with("Remembered in workspace memory"));
        let extra = result.extras.get("memory_update").unwrap();
        assert!(MemoryUpdateReminder::is_memory_update(extra));
        assert!(result.content.contains(extra));
        assert!(extra.contains("prefer patches over rewrites"));
    }

    #[test]
    fn reminder_result_does_not_emit_on_read_action() {
        let result = MemoryUpdateReminder::result("file body", "read", "file body", Vec::new());
        assert!(result.extras.is_empty());
        assert_eq!(result.content, "file body");
    }

    // ── W10: memory silent-degradation edges ──

    #[tokio::test]
    async fn dream_consolidates_text_that_mentions_the_no_reply_sentinel() {
        let (backend, _root) = make_backend("no-reply");
        // A real decision line that merely *contains* the NO_REPLY token
        // (e.g. the user discussed the sentinel itself). The sentinel is
        // an exact return value of extractive_consolidate, not a marker
        // that may appear as a substring — a substring match dropped a
        // real consolidation.
        backend
            .write_session_log(
                "s",
                "- **user:** We decided to handle the NO_REPLY sentinel by exact match only.",
            )
            .unwrap();
        let cancel = CancellationToken::new();
        let ran = backend
            .dream_if_needed_with(1, 0.0, None, &cancel)
            .await
            .unwrap();
        assert!(
            ran.did_run,
            "a real decision must consolidate even when the text mentions NO_REPLY: {}",
            ran.dream_reason
        );
        let mem = backend
            .storage
            .read_memory(MemoryScope::Workspace)
            .unwrap_or_default();
        assert!(
            mem.contains("NO_REPLY"),
            "the consolidated decision must land in MEMORY.md: {}",
            mem.chars().take(300).collect::<String>()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dream_reports_failed_session_log_deletion_instead_of_silently_duping() {
        use std::os::unix::fs::PermissionsExt;
        let (backend, _root) = make_backend("delete-fail");
        backend
            .write_session_log(
                "s",
                "Decision: use worktrees for agent edits to protect main.",
            )
            .unwrap();
        let sessions_dir = backend.storage.sessions_dir();
        fs::set_permissions(&sessions_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let cancel = CancellationToken::new();
        let result = backend.dream_if_needed_with(1, 0.0, None, &cancel).await;
        // Restore the directory before any assertion can fail so the
        // tempdir cleanup is able to remove it either way.
        fs::set_permissions(&sessions_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let error = result.expect_err("a failed log deletion must surface, not silently duplicate the next dream");
        assert!(
            error.to_string().contains("session log"),
            "the error must name what could not be deleted: {error}"
        );
        // The consolidated memory DID append (append runs before deletion),
        // but the error is visible — that is the honest outcome.
        assert!(backend
            .storage
            .read_memory(MemoryScope::Workspace)
            .is_some());
    }

    #[test]
    fn remember_reports_index_persist_failures() {
        let (backend, _root) = make_backend("persist-fail");
        // Break exactly the index write: index.jsonl becomes a directory,
        // so tmp+rename cannot land. The MEMORY.md append succeeds first —
        // the failure that must surface is the dropped index persistence.
        fs::create_dir_all(backend.storage.index_file()).unwrap();
        let error = backend
            .remember("Decision: use worktrees for agent edits.")
            .expect_err("an index persist failure must not be silently dropped");
        assert!(
            error.to_string().contains("memory index"),
            "the error must say what failed to persist: {error}"
        );
        assert!(
            backend
                .storage
                .read_memory(MemoryScope::Workspace)
                .is_some(),
            "the primary MEMORY.md write did succeed; only the index persist failed"
        );
    }

    #[test]
    fn remember_with_rationale_surfaces_decisions_export_failure() {
        let workspace = tempfile::tempdir().unwrap();
        let env = harness(workspace.path());
        // `rationale` present but no `decision`: the DECISIONS.md export
        // cannot run — the ack used to claim clean success while the
        // export failure was silently swallowed.
        let outcome = tool_memory(
            &env.runtime,
            &json!({
                "action": "remember",
                "text": "Always isolate agent edits in a git worktree.",
                "rationale": "protects main"
            }),
        );
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("Remembered in workspace memory"));
        assert!(
            outcome.content.contains("DECISIONS.md"),
            "the ack must disclose the failed export: {}",
            outcome.content
        );

        // With a decision present both writes succeed — no warning.
        let clean = tool_memory(
            &env.runtime,
            &json!({
                "action": "remember",
                "text": "Prefer patches over rewrites.",
                "decision": "Prefer patches over rewrites.",
                "rationale": "smaller diffs"
            }),
        );
        assert!(!clean.is_error, "{}", clean.content);
        assert!(
            !clean.content.contains("DECISIONS.md"),
            "a clean export must not add a warning: {}",
            clean.content
        );
        assert!(workspace.path().join("DECISIONS.md").exists());
    }
    // ── LLM dream consolidator (DepthD3MemoryConsolidatorTests ports) ──

    fn make_llm_backend(name: &str) -> (MemoryBackend, tempfile::TempDir) {
        make_backend(name)
    }

    fn llm_consolidator<'a>(
        client: &'a reqwest::Client,
        backend: &'a vibe_protocol::BackendConfig,
        model: &'a str,
    ) -> DreamConsolidator<'a> {
        DreamConsolidator::Llm {
            client,
            backend,
            model,
        }
    }

    #[tokio::test]
    async fn injected_consolidator_marker_is_used_with_llm_tag() {
        let (backend, _root) = make_llm_backend("grok-llm-1");
        let marker = |_: &str| Ok("## Injected decision\n\nAlways isolate edits.".to_string());
        let consolidator = DreamConsolidator::Closure(&marker);
        let cancel = CancellationToken::new();
        backend
            .write_session_log(
                "session-1",
                "# Session\n- **user:** Should we use worktrees?\n- **assistant:** Decision: yes.",
            )
            .unwrap();
        let ran = backend
            .dream_if_needed_with(1, 0.0, Some(&consolidator), &cancel)
            .await
            .unwrap();
        assert!(ran.did_run, "{ran:?}");
        assert_eq!(ran.dream_reason, "consolidated_llm");
        let mem = backend
            .storage
            .read_memory(MemoryScope::Workspace)
            .unwrap_or_default();
        assert!(mem.contains("Injected decision"), "{mem}");
    }

    #[tokio::test]
    async fn no_reply_closure_falls_back_to_extractive_with_the_swift_tag() {
        let (backend, _root) = make_llm_backend("grok-llm-2");
        let no_reply = |_: &str| Ok("NO_REPLY".to_string());
        let consolidator = DreamConsolidator::Closure(&no_reply);
        let cancel = CancellationToken::new();
        backend
            .write_session_log(
                "session-1",
                "# Session\n- **user:** Anything durable?\n- **assistant:** Not really.",
            )
            .unwrap();
        let ran = backend
            .dream_if_needed_with(1, 0.0, Some(&consolidator), &cancel)
            .await
            .unwrap();
        // NO_REPLY → the extractive fallback runs (Swift
        // `llm_empty_extractive_fallback`); the extractive pass here finds
        // signal, so the dream still appends and reports the fallback tag.
        assert!(ran.did_run, "{ran:?}");
        assert_eq!(ran.dream_reason, "llm_empty_extractive_fallback");
        // The appended text is the EXTRACTIVE output, not the closure's.
        let mem = backend
            .storage
            .read_memory(MemoryScope::Workspace)
            .unwrap_or_default();
        assert!(!mem.contains("NO_REPLY"), "{mem}");
    }

    #[tokio::test]
    async fn throwing_closure_falls_back_to_extractive_with_the_swift_tag() {
        let (backend, _root) = make_llm_backend("grok-llm-3");
        let failing = |_: &str| Err("backend exploded".to_string());
        let consolidator = DreamConsolidator::Closure(&failing);
        let cancel = CancellationToken::new();
        backend
            .write_session_log(
                "session-1",
                "# Session\n- **user:** Anything durable?\n- **assistant:** Decision: record this.",
            )
            .unwrap();
        let ran = backend
            .dream_if_needed_with(1, 0.0, Some(&consolidator), &cancel)
            .await
            .unwrap();
        assert!(ran.did_run, "the extractive fallback must still run: {ran:?}");
        assert_eq!(ran.dream_reason, "llm_error_extractive_fallback");
        let mem = backend
            .storage
            .read_memory(MemoryScope::Workspace)
            .unwrap_or_default();
        assert!(!mem.is_empty(), "extractive fallback produced memory");
    }

    #[tokio::test]
    async fn empty_llm_result_falls_back_and_the_tag_is_reported_verbatim() {
        let (backend, _root) = make_llm_backend("grok-llm-4");
        let empty = |_: &str| Ok(String::new());
        let consolidator = DreamConsolidator::Closure(&empty);
        let cancel = CancellationToken::new();
        backend
            .write_session_log(
                "session-1",
                "# Session\n- **user:** Anything durable?\n- **assistant:** Decision: keep this.",
            )
            .unwrap();
        let ran = backend
            .dream_if_needed_with(1, 0.0, Some(&consolidator), &cancel)
            .await
            .unwrap();
        // The extractive fallback found signal → the run happens and the
        // fallback tag is reported verbatim (Swift `MemoryBackend.swift:279-286`).
        assert!(ran.did_run, "{ran:?}");
        assert_eq!(ran.dream_reason, "llm_empty_extractive_fallback");
    }

    #[tokio::test]
    async fn text_mentioning_the_sentinel_is_not_dropped_by_the_llm_path() {
        // Swift's substring rule applies INSIDE run_consolidate; a
        // consolidation that merely mentions NO_REPLY mid-document is real
        // signal and must be appended.
        let (backend, _root) = make_llm_backend("grok-llm-5");
        let mentions = |_: &str| {
            Ok("## Decision\n\nThe team agreed the dream reply NO_REPLY means no signal."
                .to_string())
        };
        let consolidator = DreamConsolidator::Closure(&mentions);
        let cancel = CancellationToken::new();
        backend
            .write_session_log(
                "session-1",
                "# Session\n- **user:** Sentinel policy?\n- **assistant:** Decision: documented.",
            )
            .unwrap();
        let ran = backend
            .dream_if_needed_with(1, 0.0, Some(&consolidator), &cancel)
            .await
            .unwrap();
        assert!(ran.did_run, "{ran:?}");
        assert_eq!(ran.dream_reason, "consolidated_llm");
    }

    #[test]
    fn llm_consolidator_system_prompt_is_verbatim() {
        assert_eq!(
            LLM_CONSOLIDATOR_SYSTEM_PROMPT,
            "You consolidate project agent session notes into durable MEMORY.\nOutput ONLY concise markdown: decisions, constraints, open todos, files that matter.\nNo preamble. No tool calls. If nothing durable, reply exactly: NO_REPLY"
        );
    }

}

#[cfg(test)]
mod llm_wire_tests {
    use super::*;
    use std::sync::{Arc, Mutex};



    /// A loopback mock that answers one chat completion and records the
    /// request bodies.
    struct WireMock {
        base_url: String,
        requests: Arc<Mutex<Vec<Value>>>,
        shutdown: tokio::sync::oneshot::Sender<()>,
        status: u16,
    }

    impl WireMock {
        async fn start(status: u16, content: &str) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let requests_clone = Arc::clone(&requests);
            let content = content.to_string();
            let (shutdown, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        _ = &mut shutdown_rx => break,
                        result = listener.accept() => result,
                    };
                    let Ok((mut socket, _)) = accepted else { break };
                    let mut buffer = Vec::new();
                    let mut temp = [0u8; 8192];
                    use tokio::io::AsyncReadExt;
                    loop {
                        match socket.read(&mut temp).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => {
                                buffer.extend_from_slice(&temp[..read]);
                                if buffer.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&buffer).to_string();
                    let body = text
                        .split("\r\n\r\n")
                        .nth(1)
                        .unwrap_or_default()
                        .to_string();
                    if let Ok(value) = serde_json::from_str::<Value>(&body) {
                        requests_clone.lock().unwrap().push(value);
                    }
                    let response_body = json!({
                        "choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                        response_body.len()
                    );
                    use tokio::io::AsyncWriteExt;
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });
            Self {
                base_url: format!("http://127.0.0.1:{port}/v1"),
                requests,
                shutdown,
                status,
            }
        }

        fn stop(self) {
            let _ = self.shutdown.send(());
        }
    }

    use std::io::Read as _;
    use serde_json::json;

    #[tokio::test]
    async fn llm_consolidate_sends_the_verbatim_prompt_and_falls_back_on_error() {
        // 1. Success path: verbatim system prompt, one user message, no
        // tools, temperature 0.2, max_tokens 600.
        let mock = WireMock::start(200, "## Decision\n\nUse worktrees.").await;
        let backend_config = vibe_protocol::BackendConfig {
            kind: vibe_protocol::BackendKind::Custom,
            base_url: Some(mock.base_url.clone()),
            api_key: None,
        };
        let client = reqwest::Client::new();
        let cancel = CancellationToken::new();
        let result = llm_consolidate(
            &client,
            &backend_config,
            "test-model",
            "existing memory\n\n# Sessions\n--- s.log ---\nsome session text",
            &cancel,
        )
        .await
        .expect("the mock answers");
        assert_eq!(result, "## Decision\n\nUse worktrees.");
        let requests = mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request["model"], "test-model");
        assert_eq!(request["temperature"], 0.2);
        assert_eq!(request["max_tokens"], 600);
        // No tools, ever (Swift `tools: []`): the wire omits the empty
        // list (skip-serializing), which is equivalent for the API.
        assert!(
            request["tools"].as_array().is_none_or(|tools| tools.is_empty()),
            "tools must be absent or empty: {}",
            request["tools"]
        );
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], LLM_CONSOLIDATOR_SYSTEM_PROMPT);
        assert_eq!(messages[1]["role"], "user");
        assert!(messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("some session text"));
        mock.stop();

        // 2. Error path: a 500 must fall back to extractive via
        // `llm_error_extractive_fallback`, never propagate into the turn.
        let mock = WireMock::start(500, "server exploded").await;
        let backend_config = vibe_protocol::BackendConfig {
            kind: vibe_protocol::BackendKind::Custom,
            base_url: Some(mock.base_url.clone()),
            api_key: None,
        };
        let error_result = llm_consolidate(
            &client,
            &backend_config,
            "test-model",
            "prompt",
            &cancel,
        )
        .await;
        assert!(error_result.is_err(), "the 500 surfaces as an Err to run_consolidate");
        mock.stop();
        drop(error_result);
    }
}
