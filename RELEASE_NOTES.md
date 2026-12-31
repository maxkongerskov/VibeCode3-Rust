# VibeCode3-Rust — Release Notes (0.0.1, first complete port)

**Date:** 2026-12-31 · **Tree:** `09bd30c` (branch `port/docs`) · **App:** VibeCode3 0.0.1
(ad-hoc signed, Apple Silicon macOS)

## What VibeCode3-Rust is

VibeCode2's assistant-first desktop app — same UI, same tool catalog, same permission model,
same store formats, same wire protocol — rebuilt as **one native Tauri process**. The Swift
AgentCore sidecar and the Electron main process are replaced by an in-process Rust harness
(`vibe-harness`), a Rust workspace store (`vibe-workspace`), and a generated protocol layer
(`vibe-protocol`). No sidecar, no NDJSON pipe, no Swift runtime, no Node main process.

- Installed size: **25 MB** `.app` (VibeCode2: 270 MB) · DMG **8.9 MB** (VibeCode2: 131 MB).
- Same default store layout under `~/Library/Application Support/VibeCode3`; VibeCode2's live
  store is never opened.
- Receipts re-verified at release: `cargo test --workspace` **579 passed / 0 failed**;
  `npm run test:js` **396 passed / 37 files**; typecheck + protocol drift clean;
  `cargo tauri build` + `npm run verify` PASS (native Mach-O, no sidecar, no `libswift`,
  Developer-ID signed — not notarized).
- Every capability claim is mapped to evidence in [`docs/evidence/INDEX.md`](./docs/evidence/INDEX.md);
  three scoped truth-audits were performed before this release and their findings are carried
  below and in [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md) §11.

## What's included

**Engine (full AgentCore port)**
- OpenAI-compatible streaming SSE + non-streaming fallback; tool-call delta assembly; reasoning
  deltas and aliases; usage accounting; cancellation; provider wire-quirk resolution (token-limit
  field, reasoning replay, finish-reason strictness, stream usage, per-session prompt-cache keys).
- **52 built-in tools** — the full AgentCore catalog: file/shell/git tools, the Aider-style
  `edit_file` cascade (byte-identical failure diagnostics), `apply_patch`, `execute_code`,
  `project_diagnostics`, the `xcode_build` / `xcode_project_editor` pair (macOS), `task`
  subagents (explore/plan/general-purpose, background jobs), the memory trio, network fetchers
  (`web_search`, `fetch_url`, `apple_docs`, `fetch_rss`), `find_symbol` (CodeIndex),
  `tool_search` (deferred tier), cron tools, plan-mode tools, `read_session_context`,
  `send_message`, `monitor_jobs`, `restore_checkpoint`, task/job tools, the four `browser_*`
  tools, plugin executable tools, LSP post-edit diagnostics.
- **Compaction, all three paths**: manual `context.compact`, proactive trigger-crossing, and
  prepare-ahead background compaction (pre-generated summaries applied without stalling turns);
  deterministic extractive fallback.
- **Recovery**: per-turn JSONL journal with SHA-256 safe points; crash reconciliation; scoped
  `turn.resume` (fail-closed on any post-safe-point effect).
- **Checkpoints**: pre-mutation snapshots, list with diffs, restore, conversation rewind.
- **Hooks**: SessionStart/UserPromptSubmit/PreToolUse/PostToolUse/Stop with deny/ask decisions,
  `updatedInput` rewriting, `deny_tools.txt`, 5 s fail-open timeout.
- **MCP**: stdio + Streamable HTTP + legacy SSE clients, namespaced `server__tool` dispatch,
  64 KiB prompt budget, OAuth (PKCE + token store + refresh), cross-turn session pools,
  long-running task runner with progress events, and the Settings health probe.
- **Browser**: WKWebView host driver (wry) — hidden per-chat window, exact-host navigation
  allow-list, local-address refusal, per-mutation approval rows, TOCTOU revalidation.
- **Computer use**: in-process cua_driver policy gate — per-app allow/deny, `_meta` forwarding,
  audit JSONL, repeat-failure guard, packed `cua-driver` skill.

**Safety**
- `plan`/`ask`/`approve`/`auto`/`full` + legacy modes; deny/ask rules in every mode; workspace
  write confinement; patch-review sheet; Always/Never grants; fail-closed cancellation.
- SafeBash shell classification with wrapper peeling (`env rm -rf src` is dangerous — the
  regression the harness audit found and this release fixes).
- macOS Seatbelt write fence for sandboxed `run_shell` — workspace + temp writable; the store's
  control plane (hooks.json, api-keys.json, MCP credentials, cua audit) is deny-read/deny-write
  (fixed this release).
- Approve mode flags **all** namespaced MCP tools as external actions (fixed this release).
- Local-first, default-deny backend policy; cloud providers opt-in and fail-closed.

**Shell & workspace**
- Engine pool (6 sessions, LRU eviction, busy never evicted), model probe with local catalog
  enrichment, API-key injection (never from the renderer).
- Workspace store: projects, sessions, conversations, modes, settings, permissions, engine
  prefs, blocked/browse logs, automations; atomic writes + a mutation lock (fixed this release);
  worktree branch records accepted for `vibecode3/` **and** legacy `vibecode2/` (the critical
  audit fix — worktree chats were unsavable before).
- Git worktrees with dependency linking, review/merge/revert/discard.
- Remote control (off by default, fail-closed): loopback HTTP API, Telegram/Discord/Slack
  gateways, and the ACP bridge (load/prompt/cancel/stream/**fork**/replay) with an atomic
  idempotency + replay journal (fixed this release).
- Automation scheduler runs at startup; skills (project/user roots, tool gate, persistent
  toggles); document extraction via `textutil`/`pdftotext`; attachments; export with redaction.

**Qualification**
- Live end-to-end receipt against a real local Ollama model: probe, streaming turn, multi-step
  tool-call turn, relaunch restore, clean cancel (`docs/evidence/qualification/`).

## What's not included (honest gaps)

Each of these returns an explicit error or documented default — nothing pretends to work:

- **LLM memory consolidator** — dream/consolidation runs extractive-only.
- **Custom markdown agents** for the `task` tool — `.vibecoder/agents/*.md` are listed by the UI,
  but unknown subagent types fall back to `general-purpose`.
- **XcodeMCPBridge dynamic tools** — the direct `xcode_build`/`xcode_project_editor` pair is
  ported; the MCP bridge layer is not.
- **Browser subresource fence** — no wry API for WebKit content rule lists: navigations are
  fenced exactly like the Swift sidecar, but an allow-listed page's own fetch/XHR/WebSocket
  traffic is not.
- **Synchronous `putSessionSync`** — Tauri IPC is async-only; the flushSync path uses the async
  `putSession`.
- **PDF text extraction without `pdftotext`** — doc/rtf/html work via macOS `textutil`.
- **Code signing, notarization, updater** — the build is ad-hoc signed.
- **Cross-platform** — verified on Apple Silicon macOS only (WKWebView, sandbox-exec, textutil).
- **Protocol dead surface** (retained for wire compatibility, never emitted): `build.*`,
  `stalled`, `iteration.cap_hit`, `tool.updated`, `hunk.recorded`, `max_turn_requests`, and the
  `hello` command.
- **JS test suite caveat** — 98 of the 396 vitest tests exercise Node-only twin modules the
  shipped webview never loads (kept as the reference mirror; 286 prove shipped renderer code).

## Known issues (from the audits)

Full inventories with line-cited chains and fix lists: `docs/evidence/audit-harness.md`,
`docs/evidence/audit-shell.md`, `docs/evidence/audit-js.md`; summary in
`docs/ARCHITECTURE.md` §11. Highest-priority open items:

- **T3** — a PreToolUse hook's `updatedInput` is applied *after* authorization; the grant/
  approval/transcript can describe a command that never ran (Swift re-authorizes the rewritten
  input). Workspace path confinement still re-checks the rewritten path.
- **T5** — browser subresource fence (above): an allow-listed page can exfiltrate via in-page
  requests; no visit evidence is produced for them.
- **T6** — the host-seam `checkpoint.restore` takes an unvalidated `turnId` (path-traversal to
  arbitrary file write/delete is reachable from a compromised renderer); the checkpoint store is
  not session-scoped.
- **T7** — computer-use rules match app-name variants only, not bundle ids; a bundle-id Deny
  rule silently falls to the default (allow) and is audited as an allow.
- **T8** — `memory action=read` bypasses the read confinement `read_file` enforces.
- **T9/W1** — crash-recovery journal appends are fire-and-forget; the Swift evidence layer
  (content digests, pid-liveness, effects-match) is not ported.
- **T13/T14** — checkpoint capture failures are ignored at call sites (Swift refuses the
  mutation); skipped files show as `changed: false`; no content hashes/fsync/locking.
- **Shell audit open items** — export path not confined; corrupt settings reset then get
  overwritten; api-keys chmod happens after rename; gateway cursors memory-only (duplicate
  dispatch after restart); `run_git` has no timeout; worktree revert can delete through
  dependency symlinks.
- **Flaky test** — `acp_bridge_enforces_auth_and_returns_the_active_chat_reply` hits its
  server-startup poll timeout under full-workspace parallel load (observed once in three runs;
  passes 5/5 in isolation).

Fixed in this release (with regression tests): T1, T2, T4 (harness audit) and F1 (critical),
F2, F4 (shell audit).

## Upgrade path from VibeCode2

1. **Nothing is migrated or touched.** VibeCode2 keeps its store
   (`~/Library/Application Support/VibeCode2`); VibeCode3 uses
   `~/Library/Application Support/VibeCode3`. The two apps can run side by side — ports and
   stores do not collide.
2. **Fresh start is the intended path.** Create projects in VibeCode3 as usual; worktrees are
   created on `vibecode3/<session>` branches.
3. **Imported records are honored where they meet.** The store accepts legacy `vibecode2/`
   worktree branch records (so copied-over `sessions.json`/`conversations/` load), but there is
   no scripted import flow: `projects.json` paths, API keys and engine settings must be
   re-entered through the Settings UI (API keys live in `<store>/api-keys.json`, mode 0600).
   Backends are local-first: loopback/LAN URLs work out of the box; cloud providers require
   explicit opt-in per backend.
4. **Skills/commands/plugins reuse as-is** — the discovery roots (`.vibecoder`, `.grok`,
   `.claude`, `.cursor`, `.opencode`, `.agents`, `.config/opencode`) and file formats are the
   same; anything already in a project directory is picked up without changes.
5. **Remote control stays off until configured** — re-enable via Settings if you used the
   Telegram/Discord/Slack gateways or the loopback API; tokens are regenerated, not copied.
6. **Keep VibeCode2 installed** while qualifying this port; its live store is never opened by
   VibeCode3, and the reference implementation remains pinned at `5e05bcf`.

## Verification receipts (re-run on the v0.1.0 release tree, 2026-12-31)

```text
cargo test --workspace   579 passed, 0 failed  (429 harness unit + 68 integration +
                                              17 workspace + 55 src-tauri + 10 vibe-bench;
                                              browser_webview + engine_shell custom-main
                                              smokes PASS outside the count)
npm run test:js          396 passed, 37 files  (98 dead-path tests flagged by the JS audit)
npm run typecheck        clean
npm run protocol:check   no drift
cargo tauri build        VibeCode3.app (25 MB) + VibeCode3_0.1.0_aarch64.dmg (8.9 MB) +
                         VibeCode3.app.tar.gz + .sig (minisign updater artifact)
npm run verify           PASS — native Mach-O; no sidecar/Swift artifacts; no libswift
codesign                 Developer ID Application, TeamIdentifier 6LZ2DS9JPD, timestamped;
                         strict verify PASS; spctl: "Unnotarized Developer ID" (known gap)
binary sha256            da2182e802868a3b3768aca86feb7820ff1b908c097fdbb3511158f1d21851d9
```
