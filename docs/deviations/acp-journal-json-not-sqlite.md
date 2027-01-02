# ACP journal is an atomic JSON file, not SQLite

Swift/VibeCode2 backed the remote-control prompt-idempotency/replay journal
with SQLite. VibeCode3 keeps the exact `AcpEvents` semantics (durable cursors,
128-event / 1 MiB replay pages, 2000-event pruning, idempotent admission) but
stores them in an atomically-written `acp-events.json`, keeping the workspace
free of native dependencies. Internal state, never part of the wire contract.

## Citations

- rust: src-tauri/src/remote.rs : `acp-events.json`
- spec: docs/ARCHITECTURE.md : `atomically-written JSON file (no native deps)`
