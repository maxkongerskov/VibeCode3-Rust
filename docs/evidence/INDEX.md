# Evidence index — VibeCode3-Rust

Maps every capability claim in [README.md](../../README.md) to its evidence artifact, the commit the
evidence was captured at, and the capture date. Conventions: every markdown receipt in this folder
carries a provenance header stamp; every screenshot, wire log and request summary carries a
companion `<file>.meta.json` stamp (commit · capture date · test/tool counts at that revision ·
packaged-binary sha256).

**Index revision:** commit `3909988a99d93c862482c32c074c08c82e4d7180` (2026-12-31, branch
`port/evidence`, clean tree) · packaged binary sha256
`9cd41df8ab06795e1290daf0a0d9badb5ebcb16424fe2c9a77d866d17674983e` (`cargo tauri build`;
`npm run verify` PASS — native Mach-O, no sidecar/Swift artifacts) · **52 built-in tools**
catalogued, **47 offered on a default-project wire** · `cargo test --workspace` **513 passed /
0 failed** (15 suites) · `npm run test:js` **385 passed** (37 files) · `npm run typecheck` clean.

## A. Re-captured this pass (v2 receipts — current)

| Artifact | Proves | Commit | Date |
|---|---|---|---|
| `vertical-slice-v2.png` | Packaged app end-to-end: ⌘K palette → new chat in the seeded `evidence-slice` project → mock-model probe → pasted prompt → streaming SSE turn → Rust-harness `write_file` tool call (arguments assembled from 3 wire delta chunks) → `slice.txt` created on disk (26 bytes, hex-verified) → file-change card with diff/undo, checkpoint hunk recorded, assistant reply, context meter fed by the usage chunk (640 prompt tokens) | `3909988` | 2026-12-31 |
| `vertical-slice-requests-v2.json` | The wire summary: 2 `POST /v1/chat/completions` requests — roles `[system, user]` then `[system, user, assistant, tool]` — model `mock-model`, **47 tools offered per request**, with the full tool-name list | `3909988` | 2026-12-31 |
| `vertical-slice-wire-v2.jsonl` | The raw wire log: full verbatim request bodies, including all 47 tool schemas and the probe traffic (`GET /v1/models`) | `3909988` | 2026-12-31 |
| `restore-v2.png` | Relaunch restore: SIGTERM kill after the slice turn → same binary + same isolated store → the chat reappears ("· evidence-slice · 1 turn") with the full transcript, the `Created slice.txt +1` file-change card and its Show-changes/Undo (checkpoint) controls | `3909988` | 2026-12-31 |

Wire tool-count arithmetic at this revision: **52-catalog − 4 `browser_*` (browsing switch off) −
1 deferred `revise_plan` (unlocked only via `tool_search`) = 47 on the wire**, including the
`xcode_build`/`xcode_project_editor` pair. The store side of the same turn (portable engine
history: user → assistant tool-call → `Wrote 26 bytes to slice.txt` tool result → assistant reply)
is recorded in the isolated store's `conversations/` and quoted in the v2 receipt metadata.

## B. README "What works today" claims → evidence

| # | Claim | Evidence | Commit | Date |
|---|---|---|---|---|
| 1 | Tauri app boots with the full assistant-first UI | `vertical-slice-v2.png` (booted packaged app over a seeded store: sidebar, recents, composer, modes, context meter) + the 385-test JS module suite (transcript, modes, composer, session/workspace, design-system) | `3909988` | 2026-12-31 |
| 2 | Real vertical slice in the packaged `.app` | `vertical-slice-v2.png` + `vertical-slice-requests-v2.json` + `vertical-slice-wire-v2.jsonl` (section A) | `3909988` | 2026-12-31 |
| 3 | In-process harness loop: streaming SSE, tool-call delta assembly, reasoning deltas, usage, boundary trimming, cancellation | `crates/vibe-harness/tests/session.rs` (14 integration tests over a real TCP SSE mock), `crates/vibe-harness/tests/interruption.rs` (12 interruption/recovery scenarios), SSE-parser unit tests in `backend.rs`; delta assembly, reasoning and usage additionally proven live on the v2 wire (3-chunk tool arguments, `reasoning_content` delta, usage chunk). Honest gap carried forward: the non-streaming JSON fallback has no direct test (audit-prep row 4) | `3909988` | 2026-12-31 |
| 4 | Aider-style edit cascade | `crates/vibe-harness/src/editblock.rs` unit suite + `edit_file_tool_end_to_end_write_strict_failure_and_creation` (integration) | `3909988` | 2026-12-31 |
| 5 | Hook dispatcher (5 events, matchers, 5 s fail-open, deny/ask + `updatedInput`, `deny_tools.txt`) | `crates/vibe-harness/src/hooks.rs` test suite | `3909988` | 2026-12-31 |
| 6 | MCP clients (stdio + Streamable HTTP + legacy SSE, pool, 64 KiB budget, timeouts, validation) | `crates/vibe-harness/src/mcp.rs` + `output_budget.rs` suites; `mcp_pool_is_shared_across_turns_via_session_holder` (integration) | `3909988` | 2026-12-31 |
| 7 | Built-in tools — README says "50" | **STALE at HEAD: catalog = 52** — `tool_catalog()` in `crates/vibe-harness/src/tools.rs` gained `xcode_build` + `xcode_project_editor` (`a10e008`) after the README truth-up (`54ab971`). Wire receipt: 47 offered on a default project (see section A) | `3909988` | 2026-12-31 |
| 8 | Permissions and safety (plan/ask/approve/auto/full, deny/ask rules, workspace confinement, Always/Never, fail-closed cancel, Seatbelt fence, repeated-failure guard) | `crates/vibe-harness/src/permissions.rs` suite + integration: `ask_mode_waits_for_approval_and_can_cancel_fail_closed`, `plan_denies_mutations_but_allows_inspection`, `write_outside_workspace_is_denied_even_when_approved`; the v2 slice ran in default `approve` mode with the workspace-relative `write_file` auto-allowed. Honest gaps carried forward (audit-prep risks): Seatbelt write fence still has no sandboxed test; Always/Never grants and the repeated-failure guard are untested paths | `3909988` | 2026-12-31 |
| 9 | Checkpoints (pre-mutation snapshots, restore, rewind) | `crates/vibe-harness/src/checkpoints.rs` suite + `restore_checkpoint_tool_restores_latest…` (integration); live in the v2 slice (`hunk_id` in the tool result; Undo/Show-changes card in both screenshots). Untested paths carried forward: list-with-diff payload, rewind event | `3909988` | 2026-12-31 |
| 10 | Workspace store + IPC (projects, sessions, conversations, modes, settings, permissions, engine, blocked/browse, API keys, automations, search/export/docs/files/commands/agents/plugins, attachments, TypeScript diagnostics, git worktrees) | `crates/vibe-workspace/src/store.rs` round-trip + sanitizer tests; the 41-test `src-tauri` suite (models/remote/workspace/browser) | `3909988` | 2026-12-31 |
| 11 | Worktree workspace truth (prompt paths, read-only main-checkout reads, confined writes) | `worktree_session_gets_main_checkout_context_and_read_only_audit_access` (integration) | `3909988` | 2026-12-31 |
| 12 | Skills (progressive index, `load_skill`, project-wins, toggles persist) | `crates/vibe-harness/src/skills.rs` + `skillgate.rs` suites; `load_skill` present on the v2 wire schema | `3909988` | 2026-12-31 |
| 13 | Local-first policy (cloud opt-in, fail-closed probe/engine, URL validation) | `validates_local_and_cloud_endpoints` (`backend.rs`), `status_redacts_tokens_and_fails_closed_by_default` + `gateways_and_server_stay_off_until_explicitly_enabled` (`src-tauri/src/remote.rs`); the v2 run seeded backend `custom` → loopback URL accepted by the store sanitizer and probed | `3909988` | 2026-12-31 |
| 14 | Persisted history + relaunch restore (README receipts block) | `restore-v2.png` + the store receipt quoted in section A (8 transcript blocks, 4 portable engine messages) | `3909988` | 2026-12-31 |
| 15 | Live-model qualification (real Ollama end-to-end, 7/7 checks) | `qualification/ollama.md` + `ollama-app-requests.jsonl` + 6 screenshots (each stamped) | `fa12003` | 2026-12-31 |

## C. README verification receipts → recomputed at HEAD (2026-12-31)

| Receipt | README says | Recomputed at `3909988` | Verdict |
|---|---|---|---|
| `cargo test --workspace` | 442 passing | **513 passed / 0 failed** — 15 suites: 422 harness unit + 14 session + 12 interruption + 5 subagents + 2 cua + 4 live-qualification (env-gated, skip-fast) + 12 workspace + 1 store-seed helper + 41 src-tauri; `browser_webview` real-WKWebView smoke stays env-gated (0 tests without the gate) | **STALE** — understated; the suite grew through the xcode (`a10e008`), interruption (`9b76c9e`), mcp-tasks (`707e960`) and qualification (`fa12003`) merges |
| `npm run test:js` | 385 passing in 37 files | 385 passed (37 files) | ACCURATE |
| `npm run typecheck` | clean | clean | ACCURATE |
| `cargo tauri build` + `npm run verify` | PASS, native bundle, no sidecar/libswift | PASS — binary sha256 `9cd41df8ab06795e1290daf0a0d9badb5ebcb16424fe2c9a77d866d17674983e`, 3 files in the bundle, no Swift artifacts | ACCURATE (fresh receipt) |
| Packaged-app screenshots + wire receipts | v1 artifacts (`tauri-rust-vertical-slice.png`, `tauri-rust-restored-chat.png`, `vertical-slice-requests.json`) | v1 set is from the 18-tool initial revision (`0ad1afc`) — superseded; the v2 set (section A) is captured at HEAD | **REFRESHED** |

## D. README "Not yet ported" claims → spot-verified at HEAD (2026-12-31)

| Claim | Verdict at `3909988` |
|---|---|
| xcode pair "absent from the catalog" | **STALE — implemented**: `xcode_build` + `xcode_project_editor` are catalogued (`tools.rs`, macOS platform-gated) and were offered on the v2 wire |
| MCP task IPC "explicit error" | **STALE — implemented**: `mcp:task:start/cancel/list/clear` handlers + `mcp:task:update` events landed in `707e960` (`src-tauri/src/workspace.rs`) |
| `hello` wire command dead; protocol dead surface (`build.*`, `stalled`, `iteration.cap_hit`, `tool.updated`, `hunk.recorded`) documented | ACCURATE (protocol.json carries the note; dispatcher falls through to the explicit unknown-type error) |
| `workspace:mcp:probe` stub; synchronous `putSessionSync` absent; PDF without `pdftotext`; code signing/notarization/updater; prepare-ahead compaction; LLM memory consolidator | ACCURATE per audit-prep §2 — unchanged since `cf69487` |
| LM Studio / Unsloth Studio live qualification | HONESTLY NOT RUN — `qualification/lmstudio.md`, `qualification/unsloth.md` (connection refused at capture time; nothing has changed since) |

## E. Historical receipts (stamped, kept for the record)

| Artifact | Captured at | Capture date | Status |
|---|---|---|---|
| `tauri-rust-vertical-slice.png` + `vertical-slice-requests.json` | `0ad1afc` — 18-tool catalog | 2026-12-31 | SUPERSEDED by the v2 set (section A); kept as the historical record flagged STALE by audit-prep §0 |
| `tauri-rust-restored-chat.png` | `0ad1afc` | 2026-12-31 | SUPERSEDED by `restore-v2.png` |
| `audit-prep.md` | `cf69487` — 437 tests, 50 tools, binary sha256 `91028e4c…` | 2026-12-31 | Baseline audit; P0 actioned in `54ab971`; receipt artifacts refreshed at HEAD by this index |
| `qualification/ollama.md` (+ wire log, 6 screenshots) | `fa12003` — 50 tools, binary sha not recorded | 2026-12-31 | Current for the live-model claims |
| `qualification/lmstudio.md`, `qualification/unsloth.md` | `fa12003` | 2026-12-31 | Current as honest NOT-RUN receipts |

## F. Scoped truth-audit — `crates/vibe-harness` (current)

| Artifact | Scope | Date | Verdict |
|---|---|---|---|
| `audit-harness.md` | Astra-style scoped audit of the harness crate: engine, tools, permissions, recovery (journal), compaction, MCP pool + output budget, subagents, checkpoints, hooks, interaction, memory, skills, browser, CUA — each finding diffed against the Swift originals and re-verified by a second reader | 2026-12-31 | **16 truth-failures · 11 would-mislead · 6 cosmetic**, plus the recomputed clean list. Top three: plan-mode/Approve shell heuristic bypass (SafeBash wrapper-peeling regression, `env rm -rf src` passes as read-only); seatbelt writable roots include the store's `engine/` control plane (hooks.json executed unsandboxed, api-keys/OAuth tokens readable); `updatedInput` applied after authorization with no re-check (Swift re-authorizes). Modules passing clean: compaction core, journal `resumable()` scope/row rules, output budget, subagent privilege model, `McpSessionHolder`, PortableHistory, plugin-tool confinement, browser allow-list geometry, CUA gate chokepoint |

## How the v2 receipts were captured (2026-12-31, `3909988`)

1. Clean tree at `3909988`; `cargo tauri build` → `VibeCode3.app` (+ DMG); `npm run verify` PASS;
   binary sha256 recorded above.
2. Isolated store via `VIBECODE3_STORE_DIR` seeded in the store's wrapper format (`{"version":1,…}`):
   one project (`evidence-slice`, fixture folder with a README) and settings pointing the backend at
   a loopback mock OpenAI server (`http://127.0.0.1:8899/v1`, model `mock-model`) that logs every
   request verbatim and streams scripted SSE (tool-call turn, then final text turn with usage).
3. The packaged app was launched against that store on a private virtual display and driven through
   its own GUI (⌘K palette → New chat → clipboard paste → Return); no test hooks, no direct IPC —
   the requests in the wire log are what the shipped app sent.
4. Screenshot via `screencapture -l <window-id>` of the app window (1280×820 @2×) after the turn,
   then SIGTERM → relaunch → second screenshot for the restore receipt.
5. The mock's request log was summarized into `vertical-slice-requests-v2.json` and copied verbatim
   to `vertical-slice-wire-v2.jsonl`; every claim in sections A–C traces to those bytes.
