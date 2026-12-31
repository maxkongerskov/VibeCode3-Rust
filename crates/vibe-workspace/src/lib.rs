//! VibeCode3 workspace persistence and git worktree operations.

pub mod project;
pub mod automations;
pub mod store;
pub mod worktree;

pub use store::{
    browse_key, export_file_name, now_ms, parse_conversation, parse_project_record,
    parse_session_record, parse_settings, project_id_for, AppSettings, ConversationFile,
    ProjectRecord, QueuedMessage, SessionRecord, WorkspaceModes, WorkspaceStore, WorktreeRef,
};
pub use worktree::{
    create_worktree, discard_worktree, inspect_project, is_inside, merge_worktree,
    prepare_worktree_dependencies, review_worktree, revert_worktree_file, worktree_branch,
    worktree_dir, worktree_slug, ProjectInspection, WorktreeActionResult, WorktreeFileChange,
    WorktreeHandle, WorktreeReview,
};
pub use automations::{automation_due, sanitize_automations};
