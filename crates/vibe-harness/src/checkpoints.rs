//! Per-turn file checkpoints for the Rust harness.
//!
//! Checkpoints are written under VibeCode3's own store (never inside a user's
//! project): `<store>/engine/checkpoints/<project-hash>/<turn>.json`. Each one
//! records the pre-mutation content of every file a turn touches, so `/rewind`
//! and checkpoint restore can put the workspace back without trusting the model.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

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
    before: String,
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
    pub skipped_paths: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub conversation_before: Option<Vec<ChatMessage>>,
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
            parts.push(format!("skipped (binary/directory): {}", self.skipped_paths.join(", ")));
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
        parts.join(" · ")
    }
}

#[derive(Debug, Clone)]
pub struct CheckpointStore {
    directory: PathBuf,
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

impl CheckpointStore {
    pub fn new(store_dir: &Path, project_root: &Path) -> Self {
        let directory = store_dir
            .join("engine")
            .join("checkpoints")
            .join(project_key(&absolute_lexical(project_root)));
        let _ = fs::create_dir_all(&directory);
        Self { directory }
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
        if fs::write(&tmp, format!("{text}\n")).is_err() {
            return false;
        }
        fs::rename(&tmp, &file).is_ok()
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
    pub fn set_conversation_before(&self, turn_id: &str, messages: &[ChatMessage]) {
        let mut checkpoint = self.load_or_create(turn_id);
        if checkpoint.conversation_before.is_none() {
            checkpoint.conversation_before = Some(messages.to_vec());
            let _ = self.save(&checkpoint);
        }
    }

    /// Snapshot a file's pre-mutation state. Idempotent within a turn: the first
    /// snapshot wins, so a file edited twice in one turn restores to its true
    /// pre-turn content.
    pub fn capture_before(&self, turn_id: &str, path: &Path) -> bool {
        let abs = absolute_lexical(path);
        let canonical = fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
        let path_key = canonical.to_string_lossy().to_string();
        let mut checkpoint = self.load_or_create(turn_id);
        if checkpoint
            .files
            .iter()
            .any(|file| absolute_lexical(Path::new(&file.path)) == canonical)
        {
            return true;
        }

        let metadata = fs::symlink_metadata(&abs).ok();
        let exists = metadata.is_some();
        let is_directory = metadata.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let mut skipped = false;
        let mut before = String::new();
        if exists && !is_directory {
            match metadata.as_ref().map(|m| m.len()).unwrap_or(0) {
                size if size > MAX_SNAPSHOT_BYTES => skipped = true,
                _ => match fs::read(&abs) {
                    Ok(bytes) => match String::from_utf8(bytes) {
                        Ok(text) => before = text,
                        Err(_) => skipped = true,
                    },
                    Err(_) => skipped = true,
                },
            }
        }
        if is_directory {
            skipped = true;
        }
        checkpoint.files.push(StoredFile {
            path: path_key,
            existed: exists,
            is_directory,
            skipped,
            before,
        });
        self.save(&checkpoint)
    }

    pub fn restore(&self, turn_id: Option<&str>, rewind: bool) -> Result<RestoreReport, String> {
        let checkpoint_id = match turn_id {
            Some(id) => {
                // T6: a hostile `turnId` must never reach a file path —
                // refuse path-shaped ids before the store resolves them.
                if !Self::safe_turn_id(id) {
                    return Err(format!("Invalid checkpoint turn id '{id}'."));
                }
                if self.load(id).is_none() {
                    return Err(format!("No checkpoint found for turn {id}."));
                }
                id.to_string()
            }
            None => {
                let mut candidates = self.all_stored();
                candidates.sort_by(|a, b| b.created_at.cmp(&a.created_at));
                candidates
                    .into_iter()
                    .find(|entry| !entry.files.is_empty())
                    .map(|entry| entry.id)
                    .ok_or_else(|| "No file checkpoints exist for this project yet.".to_string())?
            }
        };
        let mut checkpoint = self
            .load(&checkpoint_id)
            .ok_or_else(|| "Checkpoint is unreadable.".to_string())?;
        if checkpoint.restored {
            return Err("That checkpoint has already been restored.".into());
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
        };
        for file in &checkpoint.files {
            let path = PathBuf::from(&file.path);
            if file.skipped || file.is_directory {
                report.skipped_paths.push(file.path.clone());
                continue;
            }
            if file.existed {
                if let Some(parent) = path.parent() {
                    if let Err(error) = fs::create_dir_all(parent) {
                        report.failed.push((file.path.clone(), error.to_string()));
                        continue;
                    }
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
        checkpoint.restored = true;
        self.save(&checkpoint);
        Ok(report)
    }

    fn all_stored(&self) -> Vec<StoredCheckpoint> {
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .filter_map(|path| fs::read_to_string(path).ok())
            .filter_map(|text| serde_json::from_str::<StoredCheckpoint>(&text).ok())
            .collect()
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
                        let changed = file.is_directory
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
                before: "pwned\n".to_string(),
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
}
