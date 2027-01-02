# Deviations ledger

One file per **deliberate behavioral difference** between VibeCode3-Rust and its
porting sources (VibeCoder's Swift AgentCore / sidecar, VibeCode2's TS main and
renderer). Pattern borrowed from OpenCode `packages/cli-rs/docs` parity style
(adoption queue item 6, §13).

**The invariant this directory enforces:** any behavior that differs from the
Swift/TS original is either a file in this ledger or a bug. Product decisions
that are not behavioral differences (packaging, hosting, release mechanics)
stay in `docs/ARCHITECTURE.md` §12 — this ledger is for differences you can
observe in the engine's behavior.

## Format

Every entry file:

- **Title** — one-line statement of the difference.
- **Body** — what the source does, what we do instead, and why. Short.
- **Citations** — machine-checked lines, one per claim site:

  ```
  - rust: <repo-relative path> : `<anchor text that must appear in the file>`
  - ts:   <repo-relative path> : `<anchor>`
  - swift: <path relative to the VibeCoder checkout> : `<anchor>`
  - spec:  <repo-relative doc path> : `<anchor>`
  ```

Swift cites resolve against `$VIBECODER_HOME` (default `~/Vibecoder`) and are
skipped with a notice when that checkout is absent (e.g. GitHub CI); rust/ts/
spec cites must always pass.

## The canary

`npm run check:deviations` (wired into `npm run check` and CI) reads this
directory and fails when a citation goes stale — target file deleted, anchor
renamed away. If it fails on your change, either restore the behavior the
entry describes or rewrite the entry *and* re-justify it in §12. A silently
false ledger is worse than none.

## Index

| File | Difference (one line) | Status |
|---|---|---|
| `no-reply-exact-match.md` | NO_REPLY sentinel matched exactly, not by substring | Documented (W10) |
| `steer-reasoning-replay.md` | Steers replay the turn's reasoning; Swift default replayed none | Documented (§12.16) |
| `memory-chunk-stable-ids.md` | Memory chunk ids derive from content, not fresh UUIDs | Documented |
| `store-worktree-prefixes.md` | Store accepts `vibecode3/` + legacy `vibecode2/` branches | Documented (F1) |
| `xcode-mcpbridge-dropped.md` | Xcode MCP bridge never ported; direct pair always offered | Decision §12.17 |
| `oauth-browser-open-split.md` | OAuth never opens a browser; begin/complete split | Documented |
| `oauth-token-store-path.md` | MCP tokens under session store dir, not `~/.vibecoder` | Documented |
| `find-symbol-text-index-only.md` | `find_symbol` is always `backend: text-index` | Documented (§13 LSP open) |
| `editblock-swift-trap-fixes.md` | Swift's replace_all/strip traps fixed, not ported | Documented |
| `mcp-tasks-port-adaptations.md` | mcp_tasks time/kill/poll/auth adaptations | Documented |
| `remote-gateway-urls-configurable.md` | Gateway API bases env-overridable, TS hardcoded | Documented |
| `acp-journal-json-not-sqlite.md` | ACP journal is atomic JSON, not SQLite | Documented (§12.11) |
| `put-session-sync-absent.md` | `putSessionSync` absent; async fallback only | Documented |
| `cua-gate-in-process.md` | CUA proxy is an in-process gate, not re-exec | Documented |
| `chat-mode-unported.md` | Chat mode (Swift rawMode) unported by decision; gate term unreachable | Decision §12.19 |
| `omlx-default-port.md` | oMLX default port 8000; Swift's 8080 was stale upstream | Documented (user hit it live) |