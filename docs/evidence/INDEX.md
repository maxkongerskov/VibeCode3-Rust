# Evidence index — VibeCode3-Rust

Maps every capability claim in [README.md](../../README.md) to its evidence artifact, the commit the
evidence was captured at, and the capture date. Conventions: every markdown receipt in this folder
carries a provenance header stamp; every screenshot, wire log and request summary carries a
companion `<file>.meta.json` stamp (commit · capture date · test/tool counts at that revision ·
packaged-binary sha256).

**Index revision:** commit `09bd30cd60754d9b43b61d51c4be624a4e81d2cb` (2026-12-31, HEAD of
`port/docs`, clean tree) · packaged binary sha256
`bc6c2a7858a710d437e2f4e53ca9be7241eabdb4a342ef2f0e877773ef30f77a` (`cargo tauri build`;
`npm run verify` PASS — native Mach-O, no sidecar/Swift artifacts, no `libswift` linkage;
`VibeCode3.app` **23 MB**, DMG **8.1 MB**) · **52 built-in tools** catalogued, **47 offered on a
default-project wire** · `cargo test --workspace` **552 passed / 0 failed** (18 suites, plus the two
custom-main smokes PASS) · `npm run test:js` **384 passed** (36 files) · `npm run typecheck` and
`npm run protocol:check` clean. No benchmark artifacts exist (see section G).

## A. Vertical-slice receipts (v2 — captured at `3909988`, same 52-tool catalog)

| Artifact | Proves | Commit | Date |
|---|---|---|---|
| `vertical-slice-v2.png` | Packaged app end-to-end: ⌘K palette → new chat in the seeded `evidence-slice` project → mock-model probe → pasted prompt → streaming SSE turn → Rust-harness `write_file` tool call (arguments assembled from 3 wire delta chunks) → `slice.txt` created on disk (26 bytes, hex-verified) → file-change card with diff/undo, checkpoint hunk recorded, assistant reply, context meter fed by the usage chunk (640 prompt tokens) | `3909988` | 2026-12-31 |
| `vertical-slice-requests-v2.json` | The wire summary: 2 `POST /v1/chat/completions` requests — roles `[system, user]` then `[system, user, assistant, tool]` — model `mock-model`, **47 tools offered per request**, with the full tool-name list | `3909988` | 2026-12-31 |
| `vertical-slice-wire-v2.jsonl` | The raw wire log: full verbatim request bodies, including all 47 tool schemas and the probe traffic (`GET /v1/models`) | `3909988` | 2026-12-31 |
| `restore-v2.png` | Relaunch restore: SIGTERM kill after the slice turn → same binary + same isolated store → the chat reappears ("· evidence-slice · 1 turn") with the full transcript, the `Created slice.txt +1` file-change card and its Show-changes/Undo (checkpoint) controls | `3909988` | 2026-12-31 |

Wire tool-count arithmetic (unchanged at HEAD): **52-catalog − 4 `browser_*` (browsing switch off)
− 1 deferred `revise_plan` (unlocked only via `tool_search`) = 47 on the wire**, including the
`xcode_build`/`xcode_project_editor` pair. The store side of the same turn (portable engine
history: user → assistant tool-call → `Wrote 26 bytes to slice.txt` tool result → assistant reply)
is recorded in the isolated store's `conversations/` and quoted in the v2 receipt metadata.

> Screenshot honesty note: the screenshots and wire logs above were captured at `3909988`; HEAD
> has since landed the safety/invariants/compaction tests, the audit findings and the audit fixes
> (`9b846e2`…`09bd30c`), which changed permission classification and store serialization, not
> the tool catalog or wire shapes (tool catalog verified 52 at both revisions).

## B. README "What works today" claims → evidence (re-verified at HEAD `09bd30c`)

| # | Claim | Evidence | Verdict at HEAD |
|---|---|---|---|
| 1 | Tauri app boots with the full assistant-first UI | `vertical-slice-v2.png` + the 384-test JS module suite (286 of which prove shipped renderer code — see section F.3) | Current |
| 2 | Real vertical slice in the packaged `.app` | `vertical-slice-v2.png` + `vertical-slice-requests-v2.json` + `vertical-slice-wire-v2.jsonl` (section A) | Current (captured at `3909988`) |
| 3 | In-process harness loop: streaming SSE, tool-call delta assembly, reasoning deltas, usage, boundary trimming, cancellation | `crates/vibe-harness/tests/session.rs` (14 integration tests over a real TCP SSE mock), `interruption.rs` (12 recovery scenarios), `invariants.rs` (8: fallback, reasoning aliases, usage, checkpoints, rewind, skills, compaction, eviction); delta assembly/reasoning/usage additionally proven live on the v2 wire | Current |
| 4 | Prepare-ahead background compaction + ACP conversation fork | `crates/vibe-harness/tests/compaction.rs` (4 tests: pregenerate-at-60%, swap-in-at-trigger, grown-past-budget, below-threshold) + `ea63be8`; ACP fork: `remote.rs` unit `acp_session_fork_at_message_boundary_shares_prefix_and_stays_independent` | Current (landed `ea63be8`) |
| 5 | Aider-style edit cascade | `editblock.rs` 44 unit tests + `edit_file_tool_end_to_end_write_strict_failure_and_creation` (integration) | Current |
| 6 | Hook dispatcher (5 events, matchers, 5 s fail-open, deny/ask + `updatedInput`, `deny_tools.txt`, SafeBash wrapper peeling) | `hooks.rs` 29 unit tests; wrapper-peeling payloads after `09bd30c`; `permissions.rs` wrapper tests | Current (T1 fixed) |
| 7 | MCP clients (stdio + Streamable HTTP + legacy SSE, pool, 64 KiB budget, timeouts, validation, OAuth, session pools, tasks, probe) | `mcp.rs` + `output_budget.rs` + `mcp_oauth.rs` suites; `mcp_pool_is_shared_across_turns_via_session_holder` (integration); src-tauri units: MCP probe, OAuth metadata discovery, task runner (`707e960`) | Current |
| 8 | 52 built-in tools (full AgentCore catalog incl. the xcode pair) | `tool_catalog()` in `tools.rs` — 52 entries recounted programmatically at HEAD; xcode units (28 test fns, `a10e008`); wire receipt: 47 offered (section A) | Current (was STALE at "50" until this pass) |
| 9 | Permissions and safety (modes, rules, confinement, Always/Never grants, fail-closed cancel, Seatbelt fence with store lockdown, repeated-failure guard) | `permissions.rs` suite + `tests/safety.rs` (15 integration: seatbelt fence, grants, patch flow, deny rules, loop guard); seatbelt store-lockdown tests after `09bd30c` (hooks.json/api-keys write+read attempts denied) | Current (T1/T2 fixed; open items in F.1) |
| 10 | Checkpoints (pre-mutation snapshots, restore, rewind) | `checkpoints.rs` suite + `restore_checkpoint_tool_restores_latest…` (integration); live in the v2 slice. Open honesty gaps T13/T14 (section F.1) | Current, gaps carried |
| 11 | Workspace store + IPC (incl. worktree branch round-trip for `vibecode3/` + legacy `vibecode2/`, mutation lock) | `store.rs` 16 units + the `50f5c36` regressions (both prefixes round-trip); 47 src-tauri units | Current (F1 fixed) |
| 12 | Worktree workspace truth (prompt paths, read-only main-checkout reads, confined writes) | `worktree_session_gets_main_checkout_context_and_read_only_audit_access` (integration) | Current |
| 13 | Skills (progressive index, `load_skill`, project-wins, toggles persist, tool gate) | `skills.rs` + `skillgate.rs` suites; `load_skill` on the v2 wire schema | Current |
| 14 | Remote control (loopback API, gateways, ACP bridge + fork; atomic journal; off-by-default fail-closed) | `remote.rs` 15 units (mock endpoints): auth, idempotency, restart recovery, fork, streaming, gateway filtering; atomic-write fix `50f5c36`. Known flake: ACP startup poll under parallel load (F.1) | Current |
| 15 | Automation scheduler runs at startup | `automations.rs` 4 units (due math); scheduler spawn `7e25288` (was STALE as "not ported" until audit F12) | Current |
| 16 | Local-first policy (cloud opt-in, fail-closed probe/engine, URL validation) | `validates_local_and_cloud_endpoints` (`backend.rs`), `status_redacts_tokens_and_fails_closed_by_default` + `gateways_and_server_stay_off_until_explicitly_enabled` (`remote.rs`); v2 run seeded backend `custom` → loopback accepted | Current |
| 17 | Persisted history + relaunch restore | `restore-v2.png` + the store receipt quoted in section A | Current |
| 18 | Live-model qualification (real Ollama end-to-end, 7/7 checks) | `qualification/ollama.md` + `ollama-app-requests.jsonl` + 6 screenshots (each stamped) | Current (`fa12003`) |

## C. README verification receipts → recomputed at HEAD (`09bd30c`, 2026-12-31)

| Receipt | README says | Recomputed at HEAD | Verdict |
|---|---|---|---|
| `cargo test --workspace` | 552 passing (424 unit + 64 harness integration + 17 workspace + 47 src-tauri) | **552 passed / 0 failed** — 424 harness unit + compaction 4 + cua 2 + interruption 12 + invariants 8 + live-qualification 4 (env-gated) + safety 15 + session 14 + subagents 5 + workspace 16 + store-seed 1 + src-tauri 47; custom-main smokes `browser_webview` (real WKWebView) and `engine_shell` (real Wry, eviction+rewind) both PASS outside cargo's count. Observed flake: `acp_bridge_enforces_auth_and_returns_the_active_chat_reply` failed once in three full runs under parallel load; 5/5 in isolation (see F.1) | ACCURATE (fresh receipt) |
| `npm run test:js` | 384 passing in 36 files | 384 passed (36 files) — with the §F.3 caveat: 98/384 are dead-path tests of Node-only twin modules | ACCURATE (fresh receipt) |
| `npm run typecheck` / `npm run protocol:check` | clean / current | clean / current | ACCURATE |
| `cargo tauri build` + `npm run verify` | PASS, native bundle, 23 MB `.app`, 8.1 MB DMG, no sidecar/libswift | PASS — binary sha256 `bc6c2a78…`, 3 files in the bundle, no Swift artifacts | ACCURATE (fresh receipt) |
| VibeCode2 size comparison (270 MB `.app` / 131 MB DMG) | as stated | `du`: VibeCode2 `dist/VibeCode2.app` 270 MB (Electron Framework 250 MB, resources 18 MB incl. 15 MB sidecar), DMG 131 MB — same machine, same day | ACCURATE (fresh receipt) |

## D. "Not yet ported" claims → spot-verified at HEAD (`09bd30c`)

| Claim | Verdict at HEAD |
|---|---|
| LLM memory consolidator (extractive-only) | ACCURATE — `memory.rs` `run_consolidate` documents and enforces the extractive-only path |
| Custom markdown agents for `task` (fall back to general-purpose) | ACCURATE — `subagents.rs` parse fallback; `.vibecoder/agents/*.md` listed by workspace UI only |
| XcodeMCPBridge dynamic tools (direct pair ported, bridge dropped by decision) | ACCURATE — `tools.rs` availability doc |
| `hello` wire command dead; protocol dead surface documented | ACCURATE — `protocol.json` notes; dispatcher falls through to unknown-type error |
| Synchronous `putSessionSync` (async fallback used) | ACCURATE — `tauri-bridge.ts` comment; async `putSession` path |
| PDF without `pdftotext`; code signing/notarization/updater | ACCURATE — `project.rs` extraction; absent from build config |
| Browser subresource fence + iframe early-load | ACCURATE as *limitations* — module docs + harness audit T5, shell audit F14 |
| ~~xcode pair absent~~ / ~~MCP task IPC~~ / ~~scheduler tick~~ / ~~remote gateways~~ / ~~prepare-ahead compaction~~ | **STALE in the old README — all implemented**: xcode `a10e008`, tasks `707e960`, scheduler `7e25288`, remote `b147157`, compaction `ea63be8`; removed from the gap list this pass |
| LM Studio / Unsloth live qualification | HONESTLY NOT RUN — `qualification/lmstudio.md`, `qualification/unsloth.md` (connection refused at capture time; unchanged since) |

## E. Historical receipts (stamped, kept for the record)

| Artifact | Captured at | Capture date | Status |
|---|---|---|---|
| `tauri-rust-vertical-slice.png` + `vertical-slice-requests.json` | `0ad1afc` — 18-tool catalog | 2026-12-31 | SUPERSEDED by the v2 set (section A); kept as the historical record flagged STALE by audit-prep §0 |
| `tauri-rust-restored-chat.png` | `0ad1afc` | 2026-12-31 | SUPERSEDED by `restore-v2.png` |
| `audit-prep.md` | `cf69487` — 437 tests, 50 tools, binary sha256 `91028e4c…` | 2026-12-31 | Baseline claims inventory; its P0 was actioned in `54ab971`; several of its rows were themselves superseded by the three scoped audits (F.1–F.3) |
| `qualification/ollama.md` (+ wire log, 6 screenshots) | `fa12003` | 2026-12-31 | Current for the live-model claims |
| `qualification/lmstudio.md`, `qualification/unsloth.md` | `fa12003` | 2026-12-31 | Current as honest NOT-RUN receipts |

## F. Scoped truth-audits (2026-12-31) — all current

| Artifact | Scope | Verdict | Fix status at HEAD |
|---|---|---|---|
| `audit-harness.md` | `crates/vibe-harness`: engine, tools, permissions, recovery, compaction, MCP, subagents, checkpoints, hooks, interaction, memory, skills, browser, CUA — every finding diffed against the Swift originals | **16 truth-failures · 11 would-mislead · 6 cosmetic**. Top three at capture: Plan/Approve bypass via shell wrapper commands (T1); seatbelt writable store control plane (T2); `updatedInput` applied post-authorization (T3) | **T1, T2, T4 fixed** in `09bd30c` (SafeBash wrapper peeling, seatbelt store lockdown, MCP risk scope). **Open: T3, T5–T16, W1–W11** — itemized in ARCHITECTURE §11 with fix lists in the audit |
| `audit-shell.md` | `vibe-workspace` + `src-tauri`: store, worktrees, remote/ACP, shell IPC, models probe, browser host, MCP task wiring, scheduler. Baseline recount 550 tests at `6773f66` | **16 findings: 1 critical · 2 high · 6 medium · 7 low**. Critical: worktree sessions unsavable (`vibecode3/` vs `vibecode2/` prefix contradiction — live-reproduced) | **F1 (critical), F2, F4 fixed** in `50f5c36` (branch prefix acceptance + regressions, ACP journal atomic writes, store mutation lock). **Open: F3, F5–F11, F13–F16** — itemized in ARCHITECTURE §11 |
| `audit-js.md` | The 384-test vitest suite: import-graph analysis of what the shipped webview actually loads | **98/384 tests (25.5%) are dead-path** (Node-only twins: `models` 31, `projects` 24+, `engine-bridge` 12…); **4 validator contradictions** between the tested JS twin and the shipped Rust path; 6 stale test-file headers; protocol layer clean | **Open** — recommended disposition documented (port the contradictions into Rust tests, quarantine the twins with honest headers); README carries the caveat in every test receipt |

## G. Benchmarks

No benchmark artifacts exist in this folder (no perf runs were captured during the port — the
"benchmarks if present" item is honestly absent). Performance receipts that do exist: the v2 wire
log (real request latencies in the raw JSONL) and the qualification screenshots (context meters
with live token counts).

## How the v2 receipts were captured (2026-12-31, `3909988`)

1. Clean tree at `3909988`; `cargo tauri build` → `VibeCode3.app` (+ DMG); `npm run verify` PASS;
   binary sha256 recorded in the v2 metadata stamps.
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

## How the HEAD receipts were recomputed (2026-12-31, `09bd30c`)

Clean tree at `09bd30c`; `cargo tauri build` (37.8 s) → `VibeCode3.app` + DMG;
`npm run verify` PASS; `shasum -a 256` of the bundle binary recorded in the header;
`du -sh` of app/DMG and of the VibeCode2 reference `dist/` on the same machine;
`cargo test --workspace` run three times (552/0, 552/0 with one run at 551/1 — the ACP flake —
retried in isolation 5/5); `npm run test:js`, `npm run typecheck`, `npm run protocol:check` fresh;
tool catalog recounted programmatically from `tool_catalog()`.
