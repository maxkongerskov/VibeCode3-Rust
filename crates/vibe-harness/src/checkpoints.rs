//! Per-turn file checkpoints for the Rust harness.
//!
//! Checkpoints are written under VibeCode3's own store (never inside a user's
//! project): `<store>/engine/checkpoints/<project-hash>/<turn>.json`. Each one
//! records the pre-mutation content of every file a turn touches, so `/rewind`
//! and checkpoint restore can put the workspace back without trusting the model.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vibe_protocol::{CheckpointFileInfo, CheckpointInfo};

use crate::conversation::ChatMessage;

const MAX_SNAPSHOT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredFile {
    path: String,
    existed: bool,
    is_directory: bool,
    skipped: bool,
    /// Why the pre-state was not snapshotted (T13): "directory",
    /// "binary (not valid UTF-8)", "larger than 2 MiB", "unreadable: …".
    #[serde(default)]
    skip_reason: Option<String>,
    before: String,
    /// sha256 of `before` (T14): restore verifies it before writing the
    /// snapshot back over a user file.
    #[serde(default)]
    before_sha256: String,
    /// The path was a symbolic link at capture time (W10): restore
    /// recreates the link instead of writing content through it, so a
    /// symlink replaced by a regular file between capture and restore is
    /// restored as a link, not left as a stray file.
    #[serde(default)]
    was_symlink: bool,
    /// The link's target when `was_symlink` (W10).
    #[serde(default)]
    symlink_target: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredCheckpoint {
    id: String,
    created_at: String,
    #[serde(default)]
    restored: bool,
    #[serde(default)]
    files: Vec<StoredFile>,
    #[serde(default)]
    conversation_before: Option<Vec<ChatMessage>>,
}

#[derive(Debug, Clone)]
pub struct RestoreReport {
    pub turn_id: String,
    pub restored_paths: Vec<String>,
    pub deleted_paths: Vec<String>,
    /// Skipped snapshots as `(path, why)` — the real reason, not a blanket
    /// "binary/directory" label (T13).
    pub skipped_paths: Vec<(String, String)>,
    pub failed: Vec<(String, String)>,
    pub conversation_before: Option<Vec<ChatMessage>>,
    /// Non-fatal honesty notes (T13), surfaced through `message()`.
    pub notes: Vec<String>,
}

impl RestoreReport {
    pub fn message(&self) -> String {
        let mut parts = vec!["Restored checkpoint".to_string()];
        if !self.restored_paths.is_empty() {
            parts.push(format!("restored: {}", self.restored_paths.join(", ")));
        }
        if !self.deleted_paths.is_empty() {
            parts.push(format!("removed: {}", self.deleted_paths.join(", ")));
        }
        if !self.skipped_paths.is_empty() {
            parts.push(format!(
                "skipped: {}",
                self.skipped_paths
                    .iter()
                    .map(|(path, reason)| format!("{path} ({reason})"))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        if !self.failed.is_empty() {
            parts.push(format!(
                "failed: {}",
                self.failed
                    .iter()
                    .map(|(path, reason)| format!("{path} ({reason})"))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        for note in &self.notes {
            parts.push(format!("note: {note}"));
        }
        parts.join(" · ")
    }
}

/// The store's two locks held across a whole read-modify-write cycle (T14).
/// Dropping the guard releases the OS advisory lock, then the in-process
/// gate.
struct StoreGuard<'a> {
    _gate: MutexGuard<'a, ()>,
    os: MutexGuard<'a, Option<File>>,
}

impl Drop for StoreGuard<'_> {
    fn drop(&mut self) {
        if let Some(file) = self.os.as_ref() {
            let _ = file.unlock();
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckpointStore {
    directory: PathBuf,
    /// In-process read-modify-write gate (T14). Clones share it: subagent
    /// threads capture against the parent's store clone and turn id, and
    /// unlocked load→mutate→save cycles used to drop the loser's capture
    /// (last save wins).
    write_gate: Arc<Mutex<()>>,
    /// Open handle on `<store>/.lock` for the cross-process advisory lock
    /// (`File::lock`, i.e. flock / LockFileEx — auto-released on process
    /// death, so a crash can never leave it stale). `None` only when the
    /// lock file cannot be opened; every read-modify-write cycle then fails
    /// closed through `lock_store` instead of racing.
    os_lock: Arc<Mutex<Option<File>>>,
}

fn project_key(project_root: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(project_root.to_string_lossy().as_bytes());
    hex::encode(hasher.finalize())[..16].to_string()
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn absolute_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// sha256 of a snapshot's content (T14) — recorded at capture, verified at
/// restore. Also used by tests that craft checkpoint records.
pub fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

/// Recreate a captured symbolic link (W10): whatever now sits at `path`
/// (a replaced regular file, a different link) is removed first, then the
/// recorded target is linked again.
#[cfg(unix)]
fn restore_symlink(path: &Path, target: Option<&str>) -> std::io::Result<()> {
    use std::os::unix::fs::symlink;
    let Some(target) = target else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the snapshot does not record the link target",
        ));
    };
    match fs::symlink_metadata(path) {
        Ok(_) => fs::remove_file(path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    symlink(target, path)
}

#[cfg(not(unix))]
fn restore_symlink(path: &Path, _target: Option<&str>) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "symlink restore is not supported on this platform",
    ))
}


impl CheckpointStore {
    pub fn new(store_dir: &Path, project_root: &Path) -> Self {
        let directory = store_dir
            .join("engine")
            .join("checkpoints")
            .join(project_key(&absolute_lexical(project_root)));
        let _ = fs::create_dir_all(&directory);
        let os_lock = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(directory.join(".lock"))
            .ok();
        Self {
            directory,
            write_gate: Arc::new(Mutex::new(())),
            os_lock: Arc::new(Mutex::new(os_lock)),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// True when `turn_id` is a safe single path component: non-empty,
    /// limited to `[A-Za-z0-9-]`, and no `..` — so it can never traverse
    /// out of the store directory when embedded in a file name. The
    /// engine generates UUID turn ids; anything arriving from a host seam
    /// (`checkpoint.restore` passes the renderer's `turnId` verbatim) must
    /// be re-validated here rather than trusted (T6).
    fn safe_turn_id(turn_id: &str) -> bool {
        !turn_id.is_empty()
            && !turn_id.contains("..")
            && turn_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
    }

    fn file_for(&self, turn_id: &str) -> Option<PathBuf> {
        if !Self::safe_turn_id(turn_id) {
            return None;
        }
        Some(self.directory.join(format!("{turn_id}.json")))
    }

    fn load(&self, turn_id: &str) -> Option<StoredCheckpoint> {
        let text = fs::read_to_string(self.file_for(turn_id)?).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Serialize a whole read-modify-write cycle (T14): the in-process gate
    /// first, then the OS advisory lock, so neither a subagent thread nor a
    /// second process can interleave a load→mutate→save sequence.
    fn lock_store(&self) -> Option<StoreGuard<'_>> {
        let gate = self.write_gate.lock().ok()?;
        let os = self.os_lock.lock().ok()?;
        let locked = os
            .as_ref()
            .map(|file| file.lock().is_ok())
            .unwrap_or(false);
        if !locked {
            return None;
        }
        Some(StoreGuard { _gate: gate, os })
    }

    fn save(&self, checkpoint: &StoredCheckpoint) -> bool {
        let Some(file) = self.file_for(&checkpoint.id) else {
            return false;
        };
        if fs::create_dir_all(&self.directory).is_err() {
            return false;
        }
        let Ok(text) = serde_json::to_string_pretty(checkpoint) else {
            return false;
        };
        let tmp = file.with_extension("json.tmp");
        // T14: write + fsync the temporary before the rename so a crash can
        // never publish a torn checkpoint behind the atomic rename.
        let flushed = File::create(&tmp).and_then(|mut handle| {
            handle
                .write_all(format!("{text}\n").as_bytes())
                .and_then(|()| handle.sync_all())
        });
        if flushed.is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
        if fs::rename(&tmp, &file).is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
        // Durability of the rename itself (the directory entry), best-effort.
        let _ = File::open(&self.directory).and_then(|dir| dir.sync_all());
        true
    }

    fn load_or_create(&self, turn_id: &str) -> StoredCheckpoint {
        self.load(turn_id).unwrap_or_else(|| StoredCheckpoint {
            id: turn_id.to_string(),
            created_at: now_iso(),
            restored: false,
            files: Vec::new(),
            conversation_before: None,
        })
    }

    /// Persist the exact engine history that preceded a turn (used by rewind).
    /// Returns whether the snapshot persisted — callers must surface a false
    /// return (W2); a rewind to a turn without its snapshot fails atomically
    /// at restore time instead of skipping the conversation silently.
    pub fn set_conversation_before(&self, turn_id: &str, messages: &[ChatMessage]) -> bool {
        // T14: same lock discipline as `capture_before`.
        let Some(_locks) = self.lock_store() else {
            return false;
        };
        let mut checkpoint = self.load_or_create(turn_id);
        if checkpoint.conversation_before.is_none() {
            checkpoint.conversation_before = Some(messages.to_vec());
            return self.save(&checkpoint);
        }
        true
    }

    /// Snapshot a file's pre-mutation state. Idempotent within a turn: the first
    /// snapshot wins, so a file edited twice in one turn restores to its true
    /// pre-turn content. Returns whether the snapshot persisted — a false
    /// return must refuse the mutation at the call site (T13, Swift parity:
    /// "Checkpoint persistence failed before mutation … No changes were made.").
    pub fn capture_before(&self, turn_id: &str, path: &Path) -> bool {
        self.capture_before_inner(turn_id, path, 0)
    }

    fn capture_before_inner(&self, turn_id: &str, path: &Path, depth: usize) -> bool {
        const MAX_SYMLINK_DEPTH: usize = 3;
        if depth > MAX_SYMLINK_DEPTH {
            return false;
        }
        let abs = absolute_lexical(path);
        let is_symlink_path = fs::symlink_metadata(&abs)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        // W10: a symbolic link's TARGET content is part of the pre-state —
        // what the user sees through the link. Capture it first (deduped by
        // its own path) so restore can put the target back, then record the
        // link identity itself under the link's lexical path.
        if is_symlink_path {
            if let Ok(target) = fs::read_link(&abs) {
                let target_abs = if target.is_absolute() {
                    target
                } else {
                    abs.parent()
                        .map(|parent| parent.join(&target))
                        .unwrap_or(target)
                };
                if !self.capture_before_inner(turn_id, &target_abs, depth + 1) {
                    return false;
                }
            }
        }
        let canonical = fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
        let path_key = if is_symlink_path {
            abs.to_string_lossy().to_string()
        } else {
            canonical.to_string_lossy().to_string()
        };
        // T14: hold the store locks across the whole load→mutate→save cycle
        // so two captures against the same turn (parent and subagent
        // threads share the store clone and turn id) cannot interleave and
        // drop the loser's pre-state.
        let Some(_locks) = self.lock_store() else {
            return false;
        };
        let mut checkpoint = self.load_or_create(turn_id);
        // W10: dedupe is scoped by entry kind — a symlink capture dedupes
        // on its lexical path, a regular-file capture on the canonical
        // target path. A shared check would let the target entry satisfy
        // the link capture (or vice versa) and silently drop one of them.
        let already_captured = checkpoint.files.iter().any(|file| {
            if is_symlink_path {
                file.was_symlink && absolute_lexical(Path::new(&file.path)) == abs
            } else {
                !file.was_symlink && absolute_lexical(Path::new(&file.path)) == canonical
            }
        });
        if already_captured {
            return true;
        }

        let metadata = fs::symlink_metadata(&abs).ok();
        let exists = metadata.is_some();
        let is_directory = metadata.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        // W10: a symbolic link is snapshotted as a link — its own path is
        // the identity that matters, and restore recreates the link
        // instead of writing content through it (which would leave a
        // replaced symlink's regular file in place while the report
        // claimed the canonical path was restored).
        let is_symlink = metadata.as_ref().is_some_and(|m| m.file_type().is_symlink());
        let mut skipped = false;
        let mut skip_reason = None;
        let mut before = String::new();
        if is_directory {
            skipped = true;
            skip_reason = Some("directory".to_string());
        } else if is_symlink {
            // No content read: the link target is the whole pre-state.
        } else if exists {
            match metadata.as_ref().map(|m| m.len()).unwrap_or(0) {
                size if size > MAX_SNAPSHOT_BYTES => {
                    skipped = true;
                    skip_reason = Some("larger than 2 MiB".to_string());
                }
                _ => match fs::read(&abs) {
                    Ok(bytes) => match String::from_utf8(bytes) {
                        Ok(text) => before = text,
                        Err(_) => {
                            skipped = true;
                            skip_reason = Some("binary (not valid UTF-8)".to_string());
                        }
                    },
                    Err(error) => {
                        skipped = true;
                        skip_reason = Some(format!("unreadable: {error}"));
                    }
                },
            }
        }
        let symlink_target = if is_symlink {
            fs::read_link(&abs)
                .ok()
                .map(|target| target.to_string_lossy().to_string())
        } else {
            None
        };
        checkpoint.files.push(StoredFile {
            path: path_key,
            existed: exists,
            is_directory,
            skipped,
            skip_reason,
            before: before.clone(),
            before_sha256: sha256_hex(&before),
            was_symlink: is_symlink,
            symlink_target,
        });
        self.save(&checkpoint)
    }

    pub fn restore(&self, turn_id: Option<&str>, rewind: bool) -> Result<RestoreReport, String> {
        // T14: the whole cycle — pick, verify, apply, mark consumed — runs
        // under the store locks so a concurrent capture cannot interleave.
        let Some(_locks) = self.lock_store() else {
            return Err("The checkpoint store is locked or unavailable.".to_string());
        };
        let (checkpoint_id, mut checkpoint) = match turn_id {
            Some(id) => {
                // T6: a hostile `turnId` must never reach a file path —
                // refuse path-shaped ids before the store resolves them.
                if !Self::safe_turn_id(id) {
                    return Err(format!("Invalid checkpoint turn id '{id}'."));
                }
                let Some(file) = self.file_for(id) else {
                    return Err(format!("Invalid checkpoint turn id '{id}'."));
                };
                // T14: distinguish a missing checkpoint from a corrupt one
                // instead of reporting both as "not found".
                if !file.exists() {
                    return Err(format!("No checkpoint found for turn {id}."));
                }
                let text = fs::read_to_string(&file)
                    .map_err(|error| format!("Checkpoint for turn {id} is unreadable: {error}"))?;
                let checkpoint = serde_json::from_str::<StoredCheckpoint>(&text)
                    .map_err(|error| format!("Checkpoint for turn {id} is unreadable: {error}"))?;
                (id.to_string(), checkpoint)
            }
            None => {
                let (mut candidates, corrupt) = self.scan_stored();
                // T14: surface unparsable checkpoint files instead of
                // silently restoring an arbitrary older one — there is no
                // honest way to know which checkpoint is the latest when a
                // store file will not parse.
                if let Some((name, error)) = corrupt.first() {
                    return Err(format!(
                        "The latest checkpoint cannot be determined: {name} is unreadable ({error}). Restore a specific turn id, or remove the corrupt file."
                    ));
                }
                candidates.sort_by(|a, b| b.created_at.cmp(&a.created_at));
                let checkpoint = candidates
                    .into_iter()
                    .find(|entry| !entry.files.is_empty())
                    .ok_or_else(|| "No file checkpoints exist for this project yet.".to_string())?;
                (checkpoint.id.clone(), checkpoint)
            }
        };
        if checkpoint.restored {
            return Err("That checkpoint has already been restored.".into());
        }
        // W2: a rewind is atomic — without a conversation snapshot the
        // restore cannot also rewind, so it must fail whole BEFORE any file
        // is touched (restoring the files while silently skipping the
        // conversation would report success for a half-applied rewind).
        if rewind && checkpoint.conversation_before.is_none() {
            return Err(format!(
                "Cannot rewind to turn {checkpoint_id}: no conversation snapshot was saved for that turn. No files were changed."
            ));
        }
        let mut report = RestoreReport {
            turn_id: checkpoint_id.clone(),
            restored_paths: Vec::new(),
            deleted_paths: Vec::new(),
            skipped_paths: Vec::new(),
            failed: Vec::new(),
            conversation_before: if rewind {
                checkpoint.conversation_before.clone()
            } else {
                None
            },
            notes: Vec::new(),
        };
        for file in &checkpoint.files {
            let path = PathBuf::from(&file.path);
            if file.skipped || file.is_directory {
                let reason = file
                    .skip_reason
                    .clone()
                    .unwrap_or_else(|| "reason not recorded".to_string());
                report.skipped_paths.push((file.path.clone(), reason));
                continue;
            }
            // T14: verify the stored snapshot against its checksum before
            // writing it over a file. A snapshot with no recorded hash
            // cannot be verified at all and is refused the same way.
            let digest = sha256_hex(&file.before);
            let integrity = if file.before_sha256.is_empty() {
                Err("snapshot carries no integrity hash")
            } else if file.before_sha256 != digest {
                Err("snapshot failed its integrity check")
            } else {
                Ok(())
            };
            if let Err(reason) = integrity {
                report.failed.push((file.path.clone(), reason.to_string()));
                continue;
            }
            if file.existed {
                if let Some(parent) = path.parent() {
                    if let Err(error) = fs::create_dir_all(parent) {
                        report.failed.push((file.path.clone(), error.to_string()));
                        continue;
                    }
                }
                // W10: a symlinked path is restored as a link (its own
                // pre-state), never by writing content through it — that
                // would leave a replaced symlink's regular file in place
                // while the report claimed the link was restored.
                if file.was_symlink {
                    match restore_symlink(&path, file.symlink_target.as_deref()) {
                        Ok(_) => report.restored_paths.push(file.path.clone()),
                        Err(error) => {
                            report.failed.push((file.path.clone(), error.to_string()))
                        }
                    }
                    continue;
                }
                match fs::write(&path, &file.before) {
                    Ok(_) => report.restored_paths.push(file.path.clone()),
                    Err(error) => report.failed.push((file.path.clone(), error.to_string())),
                }
            } else {
                match fs::remove_file(&path) {
                    Ok(_) => report.deleted_paths.push(file.path.clone()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        report.deleted_paths.push(file.path.clone())
                    }
                    Err(error) => report.failed.push((file.path.clone(), error.to_string())),
                }
            }
        }
        // T13: burn the checkpoint only on a fully successful restore — a
        // partial restore stays retryable instead of trapping the only
        // pre-turn copy behind a consumed flag. The flag save's result is
        // persisted honestly: when it fails the checkpoint stays restorable
        // and the report says so.
        if report.failed.is_empty() {
            checkpoint.restored = true;
            if !self.save(&checkpoint) {
                report.notes.push(
                    "the checkpoint could not be marked as restored; restoring it again remains possible".to_string(),
                );
            }
        }
        Ok(report)
    }

    fn all_stored(&self) -> Vec<StoredCheckpoint> {
        self.scan_stored().0
    }

    /// All parseable checkpoints plus the unparsable `.json` files found
    /// alongside them (T14) — a torn or corrupt checkpoint must surface,
    /// not silently vanish from latest-checkpoint selection.
    fn scan_stored(&self) -> (Vec<StoredCheckpoint>, Vec<(String, String)>) {
        let mut stored = Vec::new();
        let mut corrupt = Vec::new();
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return (stored, corrupt);
        };
        for entry in entries.filter_map(|entry| entry.ok()) {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            match fs::read_to_string(&path)
                .map_err(|error| error.to_string())
                .and_then(|text| {
                    serde_json::from_str::<StoredCheckpoint>(&text)
                        .map_err(|error| error.to_string())
                }) {
                Ok(checkpoint) => stored.push(checkpoint),
                Err(error) => corrupt.push((name, error)),
            }
        }
        (stored, corrupt)
    }

    /// Newest-first list for `checkpoint.list`, including current on-disk
    /// content for diff previews.
    pub fn list(&self) -> Vec<CheckpointInfo> {
        let mut stored = self.all_stored();
        stored.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        stored
            .into_iter()
            .map(|checkpoint| {
                let files: Vec<CheckpointFileInfo> = checkpoint
                    .files
                    .iter()
                    .map(|file| {
                        let path = PathBuf::from(&file.path);
                        let current_exists = path.exists();
                        let after = if !current_exists || file.is_directory || file.skipped {
                            String::new()
                        } else {
                            fs::read_to_string(&path).unwrap_or_default()
                        };
                        // T13: a skipped snapshot is a missing pre-state —
                        // the preview must not claim `changed: false` for
                        // a file it could not read (the row already
                        // carries `skipped: true` for the real reason).
                        let changed = file.skipped
                            || file.is_directory
                            || (file.existed != current_exists || file.before != after);
                        CheckpointFileInfo {
                            path: file.path.clone(),
                            existed: file.existed,
                            is_directory: file.is_directory,
                            skipped: file.skipped,
                            changed,
                            before: file.before.clone(),
                            after,
                        }
                    })
                    .collect();
                CheckpointInfo {
                    id: checkpoint.id,
                    created_at: checkpoint.created_at,
                    restored: checkpoint.restored,
                    files,
                }
            })
            .collect()
    }

    /// True when the checkpoint exists (used by tests / diagnostics).
    pub fn exists(&self, turn_id: &str) -> bool {
        self.file_for(turn_id)
            .as_deref()
            .is_some_and(Path::exists)
    }
}

/// Compute a deterministic short id for tests and local helper maps.
pub fn short_hash(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut map = BTreeMap::new();
    for (index, byte) in digest.iter().take(6).enumerate() {
        map.insert(index, *byte);
    }
    hex::encode(digest)[..12].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_and_restores_files_including_deletions() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let existing = project.join("existing.txt");
        fs::write(&existing, "before\n").unwrap();
        let created = project.join("new.txt");
        let checkpoints = CheckpointStore::new(&store, &project);
        checkpoints.capture_before("turn-1", &existing);
        checkpoints.capture_before("turn-1", &created);
        // second capture of the same path is ignored
        fs::write(&existing, "changed\n").unwrap();
        checkpoints.capture_before("turn-1", &existing);
        fs::write(&created, "new content\n").unwrap();

        let listed = checkpoints.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].files.len(), 2);
        let existing_info = listed[0]
            .files
            .iter()
            .find(|file| file.path.ends_with("existing.txt"))
            .unwrap();
        assert!(existing_info.changed);
        assert_eq!(existing_info.before, "before\n");
        assert_eq!(existing_info.after, "changed\n");

        let report = checkpoints.restore(Some("turn-1"), false).unwrap();
        assert_eq!(fs::read_to_string(&existing).unwrap(), "before\n");
        assert!(!created.exists());
        assert!(report.deleted_paths.iter().any(|path| path.ends_with("new.txt")));
        assert!(checkpoints.list()[0].restored);
    }

    // ── T6: unvalidated `turnId` at the host seam must not reach a path ──

    #[test]
    fn traversal_turn_ids_are_refused_before_any_path_use() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);

        // A traversal payload pointing at a real StoredCheckpoint-shaped
        // file outside the store (the crafted-checkpoint attack). The
        // store's directory sits three levels under `<store>`, so
        // `../../../outside.json` resolves out of it.
        fs::create_dir_all(&store).unwrap();
        let outside = store.join("outside.json");
        let crafted = StoredCheckpoint {
            id: "../../../outside".to_string(),
            created_at: now_iso(),
            restored: false,
            files: vec![StoredFile {
                path: project.join("pwned.txt").to_string_lossy().to_string(),
                existed: true,
                is_directory: false,
                skipped: false,
                was_symlink: false,
                symlink_target: None,
                skip_reason: None,
                before: "pwned\n".to_string(),
                before_sha256: sha256_hex("pwned\n"),
            }],
            conversation_before: None,
        };
        fs::write(&outside, serde_json::to_string(&crafted).unwrap()).unwrap();
        // Sanity: the traversal id would resolve to this file without the
        // guard.
        let naive = checkpoints
            .directory()
            .join("../../../outside.json");
        assert!(
            naive.exists(),
            "test setup: the traversal payload must naively resolve to the crafted file"
        );

        // The store refuses to load, list, restore, save or even answer
        // `exists` for a path-shaped id.
        assert!(!checkpoints.exists("../../../outside"));
        let error = checkpoints
            .restore(Some("../../../outside"), false)
            .unwrap_err();
        assert_eq!(error, "Invalid checkpoint turn id '../../../outside'.");
        // Nothing was applied: the target file was never touched.
        assert!(!project.join("pwned.txt").exists());
        // A crafted checkpoint whose own `id` field is a traversal payload
        // cannot be persisted either (save refuses the unsafe id).
        assert!(!checkpoints.save(&crafted));

        // Empty and separator-bearing ids are refused too.
        for bad in ["", "..", "a/b", "a\\b", "t.x", "t n"] {
            assert!(
                checkpoints.restore(Some(bad), false).is_err(),
                "id {bad:?} must be refused"
            );
            assert!(!checkpoints.exists(bad), "id {bad:?} must not resolve");
        }

        // Safe ids (UUIDs and the test-style `turn-1`) still work.
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        assert!(checkpoints.restore(Some(uuid), false).is_err()); // not found, but validated
        assert_eq!(
            checkpoints.restore(Some(uuid), false).unwrap_err(),
            format!("No checkpoint found for turn {uuid}.")
        );
        checkpoints.capture_before("turn-1", &project.join("existing.txt"));
        assert!(checkpoints.exists("turn-1"));
    }

    // ── T13: restore honesty — real skip reasons, retryable partial restores ──

    #[test]
    fn restore_reports_the_real_reason_each_snapshot_was_skipped() {
        // The old summary labeled every skip "binary/directory", so a
        // 3 MiB *text* file was reported as binary (audit T13).
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let big = project.join("big.txt");
        fs::write(&big, "a".repeat(3 * 1024 * 1024)).unwrap();
        let binary = project.join("blob.bin");
        fs::write(&binary, [0u8, 159, 146, 150]).unwrap(); // invalid UTF-8
        let directory = project.join("nested");
        fs::create_dir_all(&directory).unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);
        assert!(checkpoints.capture_before("turn-1", &big));
        assert!(checkpoints.capture_before("turn-1", &binary));
        assert!(checkpoints.capture_before("turn-1", &directory));

        let report = checkpoints.restore(Some("turn-1"), false).unwrap();
        let message = report.message();
        assert!(
            message.contains("larger than 2 MiB"),
            "the oversize text file must be reported by its real reason: {message}"
        );
        assert!(
            message.contains("binary (not valid UTF-8)"),
            "the binary file must be reported as binary: {message}"
        );
        assert!(
            message.contains("directory"),
            "the directory must be reported as a directory: {message}"
        );
        assert!(
            !message.contains("binary/directory"),
            "no blanket mislabel may remain: {message}"
        );
    }

    #[test]
    fn list_reports_skipped_snapshots_as_changed() {
        // A skipped file's pre-state is unknown; `changed: false` claimed
        // the diff preview knew it didn't change (audit T13).
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let big = project.join("big.txt");
        fs::write(&big, "a".repeat(3 * 1024 * 1024)).unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);
        assert!(checkpoints.capture_before("turn-1", &big));

        let listed = checkpoints.list();
        assert_eq!(listed.len(), 1);
        let info = listed[0].files.first().unwrap();
        assert!(info.skipped);
        assert!(
            info.changed,
            "a skipped snapshot is a missing pre-state — the preview must not claim unchanged"
        );
    }

    #[test]
    fn a_partial_restore_stays_retryable_and_does_not_burn_the_checkpoint() {
        // `restored = true` used to be set unconditionally, so a partial
        // failure trapped the only pre-turn copy behind a consumed flag
        // (audit T13).
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let a = project.join("a.txt");
        let b = project.join("b.txt");
        fs::write(&a, "a-before\n").unwrap();
        fs::write(&b, "b-before\n").unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);
        assert!(checkpoints.capture_before("turn-1", &a));
        assert!(checkpoints.capture_before("turn-1", &b));
        fs::write(&a, "a-after\n").unwrap();
        fs::write(&b, "b-after\n").unwrap();
        // Make restoring a.txt impossible: replace it with a directory.
        fs::remove_file(&a).unwrap();
        fs::create_dir(&a).unwrap();

        let report = checkpoints.restore(Some("turn-1"), false).unwrap();
        assert!(!report.failed.is_empty(), "the blocked file must fail");
        assert_eq!(fs::read_to_string(&b).unwrap(), "b-before\n");
        assert!(
            !checkpoints.list()[0].restored,
            "a partial restore must leave the checkpoint retryable"
        );

        // Once the blockage is gone the retry succeeds — pre-fix this hit
        // "That checkpoint has already been restored."
        fs::remove_dir(&a).unwrap();
        let report = checkpoints.restore(Some("turn-1"), false).unwrap();
        assert!(report.failed.is_empty(), "{}", report.message());
        assert_eq!(fs::read_to_string(&a).unwrap(), "a-before\n");
        assert!(checkpoints.list()[0].restored);
    }

    #[cfg(unix)]
    #[test]
    fn restore_recreates_a_replaced_symlink_as_a_link() {
        // W10: a symlink captured before a turn must come back as a link.
        // Pre-fix the snapshot stored the target's content under the
        // target's canonical path, so a symlink replaced by a regular
        // file between capture and restore stayed a regular file while
        // the report claimed the (canonical) path was restored.
        let temp = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(&temp.path().join("store"), temp.path());
        let target = temp.path().join("target.txt");
        fs::write(&target, "real content").unwrap();
        let link = temp.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(store.capture_before("t-sym", &link));

        // Replace the link with a regular file.
        fs::remove_file(&link).unwrap();
        fs::write(&link, "replaced regular").unwrap();

        let report = store.restore(Some("t-sym"), false).unwrap();
        assert!(
            report.restored_paths.iter().any(|p| p.ends_with("link.txt")),
            "{}",
            report.message()
        );
        let meta = fs::symlink_metadata(&link).unwrap();
        assert!(meta.file_type().is_symlink(), "the link must be restored as a link");
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(fs::read_to_string(&target).unwrap(), "real content");
    }

    #[cfg(unix)]
    #[test]
    fn restore_recreates_an_unchanged_symlink_as_a_link() {
        // Even when the symlink survived the turn intact, restore must
        // recreate the link (removing and relinking), never write the
        // target's content through the link path.
        let temp = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(&temp.path().join("store"), temp.path());
        let target = temp.path().join("target.txt");
        fs::write(&target, "before").unwrap();
        let link = temp.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(store.capture_before("t-sym", &link));
        // The turn edits the TARGET through the link.
        fs::write(&target, "after").unwrap();

        let report = store.restore(Some("t-sym"), false).unwrap();
        assert!(report.restored_paths.iter().any(|p| p.ends_with("link.txt")));
        let meta = fs::symlink_metadata(&link).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "before");
    }

    #[test]
    fn restore_refuses_to_write_a_snapshot_that_fails_its_integrity_check() {
        // Nothing verified the stored content (audit T14): a corrupted
        // snapshot used to be written over the user's file verbatim.
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let file = project.join("file.txt");
        fs::write(&file, "before\n").unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);
        assert!(checkpoints.capture_before("turn-1", &file));
        // Corrupt the stored snapshot: change the recorded pre-state without
        // updating its checksum.
        let stored = checkpoints.directory().join("turn-1.json");
        let text = fs::read_to_string(&stored).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["files"][0]["before"], "before\n");
        value["files"][0]["before"] = serde_json::Value::String("tampered\n".into());
        fs::write(&stored, serde_json::to_string_pretty(&value).unwrap()).unwrap();
        fs::write(&file, "on-disk\n").unwrap();

        let report = checkpoints.restore(Some("turn-1"), false).unwrap();
        assert!(
            !report.failed.is_empty(),
            "a corrupt snapshot must be reported as failed: {}",
            report.message()
        );
        assert!(
            report.failed.iter().any(|(_, reason)| reason.contains("integrity")),
            "the failure must say why: {:?}",
            report.failed
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "on-disk\n",
            "the unverified snapshot must not be written over the file"
        );
        // The refused restore does not burn the checkpoint either.
        assert!(!checkpoints.list()[0].restored);
    }

    #[test]
    fn restore_refuses_a_snapshot_without_integrity_data() {
        // A snapshot with no recorded hash (legacy or hand-crafted) cannot
        // be verified, so it must not be applied (audit T14).
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let file = project.join("file.txt");
        fs::write(&file, "on-disk\n").unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);
        fs::write(
            checkpoints.directory().join("turn-1.json"),
            serde_json::json!({
                "id": "turn-1",
                "created_at": now_iso(),
                "restored": false,
                "files": [{
                    "path": file.to_string_lossy(),
                    "existed": true,
                    "is_directory": false,
                    "skipped": false,
                    "before": "crafted\n"
                }],
                "conversation_before": null
            })
            .to_string(),
        )
        .unwrap();

        let report = checkpoints.restore(Some("turn-1"), false).unwrap();
        assert!(
            !report.failed.is_empty(),
            "an unverifiable snapshot must be refused: {}",
            report.message()
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "on-disk\n",
            "the unverifiable snapshot must not be written over the file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_restored_flag_save_is_reported_not_swallowed() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let file = project.join("file.txt");
        fs::write(&file, "before\n").unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);
        assert!(checkpoints.capture_before("turn-1", &file));
        fs::write(&file, "after\n").unwrap();
        // The store directory becomes unwritable: the restore itself works
        // (the project file is writable) but the consumed-flag save cannot.
        fs::set_permissions(&checkpoints.directory(), fs::Permissions::from_mode(0o500))
            .unwrap();

        let report = checkpoints.restore(Some("turn-1"), false).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "before\n");
        assert!(
            report
                .message()
                .contains("could not be marked as restored"),
            "the failed flag save must be surfaced in the report: {}",
            report.message()
        );
        fs::set_permissions(&checkpoints.directory(), fs::Permissions::from_mode(0o700))
            .unwrap();
        // The flag never persisted: the checkpoint is still restorable.
        assert!(!checkpoints.list()[0].restored);
    }

    // ── T14: interleaved read-modify-write cycles and torn store files ──

    #[test]
    fn concurrent_captures_against_one_turn_all_survive() {
        // Subagent threads share the parent's store clone AND turn id;
        // unlocked load→mutate→save cycles dropped the loser's capture
        // (last save wins, audit T14). Every capture must land.
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);
        let captures = 12;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(captures));
        let project = std::sync::Arc::new(project);
        std::thread::scope(|scope| {
            for index in 0..captures {
                let store = checkpoints.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                let project = std::sync::Arc::clone(&project);
                scope.spawn(move || {
                    let path = project.join(format!("file-{index}.txt"));
                    fs::write(&path, format!("pre-{index}\n")).unwrap();
                    barrier.wait();
                    assert!(store.capture_before("turn-1", &path));
                });
            }
        });
        let listed = checkpoints.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].files.len(),
            captures,
            "every concurrent capture must be persisted"
        );
    }

    #[test]
    fn captures_wait_for_the_cross_process_store_lock() {
        // The store's read-modify-write cycles hold the OS advisory lock
        // on `<store>/.lock`, so another holder mid-cycle cannot interleave
        // (audit T14). Here a second "process" holds the lock directly.
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);
        let file = project.join("file.txt");
        fs::write(&file, "pre\n").unwrap();

        let holder = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(checkpoints.directory().join(".lock"))
            .unwrap();
        holder.lock().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
        let store_clone = checkpoints.clone();
        std::thread::spawn(move || {
            let _ = done_tx.send(store_clone.capture_before("turn-1", &file));
        });
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(250))
                .is_err(),
            "capture must block while another holder owns the store lock"
        );
        holder.unlock().unwrap();
        drop(holder);
        let captured = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("capture must finish after the lock is released");
        assert!(captured);
        assert_eq!(checkpoints.list()[0].files.len(), 1);
    }

    #[test]
    fn an_unreadable_checkpoint_is_surfaced_not_silently_skipped() {
        // `all_stored` used to filter-map unparseable JSON away, so a
        // torn/corrupt checkpoint silently vanished from selection and
        // restore-by-id reported it as "not found" (audit T14).
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let file = project.join("file.txt");
        fs::write(&file, "pre\n").unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);
        assert!(checkpoints.capture_before("turn-1", &file));

        fs::write(checkpoints.directory().join("turn-2.json"), "{ not json").unwrap();

        // Restoring by id reports the corruption instead of "not found".
        let error = checkpoints.restore(Some("turn-2"), false).unwrap_err();
        assert!(
            error.contains("unreadable"),
            "a corrupt checkpoint must be reported as unreadable, not missing: {error}"
        );

        // Latest-checkpoint selection refuses to guess which one is newest.
        let error = checkpoints.restore(None, false).unwrap_err();
        assert!(
            error.contains("turn-2.json") && error.contains("unreadable"),
            "the corrupt file must be named: {error}"
        );
    }

    // ── W2: rewind is atomic ──

    #[test]
    fn rewind_refuses_when_no_conversation_snapshot_was_saved() {
        // A checkpoint can carry files without a conversation snapshot
        // (its save was best-effort). Rewinding must then fail the WHOLE
        // restore before any file is touched — not restore the files and
        // silently skip the conversation (audit W2).
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let file = project.join("file.txt");
        fs::write(&file, "before\n").unwrap();
        let checkpoints = CheckpointStore::new(&store, &project);
        assert!(checkpoints.capture_before("turn-1", &file));
        fs::write(&file, "after\n").unwrap();

        let error = checkpoints.restore(Some("turn-1"), true).unwrap_err();
        assert!(
            error.contains("conversation"),
            "the error must say the conversation snapshot is missing: {error}"
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "after\n",
            "no file may be restored when the rewind is refused"
        );
        // Files-only restore still works (no conversation claim).
        let report = checkpoints.restore(Some("turn-1"), false).unwrap();
        assert!(report.conversation_before.is_none());
        assert_eq!(fs::read_to_string(&file).unwrap(), "before\n");
    }
}
