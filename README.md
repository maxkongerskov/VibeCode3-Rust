# VibeCode3-Rust

A Tauri v2 desktop shell over **VibeCode3's assistant-first UI** and a native **Rust port of the
VibeCode2 harness + AgentCore**. Everything runs in one native process — **no Electron main
process, no Swift sidecar, no NDJSON pipe**.

> The folder is `VibeCode3-Rust`; the app product name is `VibeCode3` (version `0.1.0`).
> VibeCode2 remains untouched at `5e05bcf` as the reference implementation.

## Architecture — modular monolith

```text
React renderer (src/renderer, src/modules)
  └─ window.vibe Tauri bridge (src/renderer/src/tauri-bridge.ts)
       └─ one validated Tauri command: vibe_invoke(method, args)
            ├─ src-tauri: engine session pool · workspace/store IPC · model probe · dialogs/events
            │             · wry/WKWebView browser host · remote control (gateways + ACP bridge)
            ├─ crates/vibe-harness: in-process agent loop, tools, permissions, approvals,
            │                        checkpoints, skills, prompt, OpenAI-compatible streaming
            ├─ crates/vibe-workspace: JSON workspace store, git worktrees, project files/docs,
            │                         commands/agents/plugins/skills/export/attachments
            └─ crates/vibe-protocol: generated protocol/v0 types (TS + Rust from one schema)
```

One process, one state owner per concern, clear crate boundaries. The modules are compiled into
the app binary; there is no service split or external runtime to install.

### State ownership

| Layer | Owns |
|---|---|
| Renderer | Presentation, transcript folding, composer/modes UI, optimistic state, settings surfaces |
| `src-tauri` | Tauri window, IPC dispatch, engine pool per chat key, cloud opt-in checks, model probing, API-key injection, native dialogs, event emission, WKWebView browser host, remote gateways + ACP bridge + MCP task runner |
| `vibe-harness` | `HarnessSession`: active turn, conversation history, tool execution, permission policy, approvals/questions/patch review, checkpoints, skills, prompt assembly, streaming client |
| `vibe-workspace` | Workspace JSON store (`projects/sessions/modes/settings/permissions/engine/blocked/browse/automations/API keys`), git worktree operations, project helpers |
| `vibe-protocol` | Generated protocol/v0 wire types shared by the TS renderer and Rust engine |

### Data location

Default store: `~/Library/Application Support/VibeCode3`. Set `VIBECODE3_STORE_DIR` to an isolated
directory for tests/smokes. Existing VibeCode2 live stores are never opened by default.
API keys live only in `<store>/api-keys.json` (mode `0600`), are injected by Rust, and never enter
renderer snapshots.

## What works today (verified)

- **Tauri app boots** with the full assistant-first UI, dark/light tokens, fonts, sidebar, chat.
- **Real vertical slice** (packaged `.app`): new chat → model probe → send message → streaming
  HTTP → Rust harness tool call (`write_file`) → file mutation + transcript cards + saved
  conversation/history (`docs/evidence/vertical-slice-v2.png`).
- **In-process harness loop**: OpenAI-compatible streaming SSE + non-streaming fallback, tool-call
  delta assembly, reasoning deltas, usage, history trimming at user boundaries, cancellation,
  provider wire-quirk resolution (token-limit field, reasoning replay, finish-reason strictness,
  stream usage, per-session prompt-cache keys).
- **Prepare-ahead background compaction** (`ea63be8`): the Swift sidecar's
  schedule/finish/apply-in-background compaction, ported — a summary is pre-generated in a
  background task between turns and applied at the next trigger without stalling the turn;
  manual `context.compact` and proactive trigger-crossing compaction both work, with the
  extractive fallback when the model is unavailable.
- **Aider-style edit cascade** (`edit_file`): exact line-tuple → uniform leading-whitespace
  re-indent → `...` elision with back-off, ambiguity counting, `replace_all`, partial_ok,
  and Swift's byte-identical failure diagnostics (nearest-chunk "Did you mean…").
- **Hook dispatcher**: SessionStart/UserPromptSubmit/PreToolUse/PostToolUse/Stop hooks from
  `<store>/engine/hooks.json` + `deny_tools.txt`, matcher semantics, 5s timeout fail-open,
  PreToolUse deny/ask decisions with `updatedInput` rewriting.
- **MCP clients**: stdio JSON-RPC + Streamable HTTP + legacy SSE transports, per-turn pool,
  `server__tool` namespaced schemas and dispatch, 65,536-byte output budget with head+tail
  elision, per-tool timeouts (30/120s), server validation (≤50, name rules), MCP OAuth
  (PKCE, token store, callback server, 401 refresh), cross-turn session-shared pools, and the
  Settings → MCP health probe (`workspace:mcp:probe`), plus **long-running MCP tasks**
  (`mcp:task:start/cancel/list/clear` IPC with polling/TTL/progress events, `707e960`).
- **52 built-in tools** (full AgentCore catalog at this revision): core file/shell/git tools,
  the edit cascade, `task` (subagents with explore/plan/general-purpose toolsets), the memory trio
  (recall, extractive dream, and the opt-in LLM consolidator — `dreamLlm` in Settings, verbatim
  Swift prompt, extractive fail-open on any model error),
  (hybrid recall with Swift's exact scoring, extractive dream consolidation), the xcode pair
  (`xcode_build` six sub-actions, `xcode_project_editor` — macOS platform-gated, `a10e008`),
  network fetchers (`web_search` with DDG fallback, `fetch_url`, `apple_docs`, `fetch_rss`),
  `find_symbol` (CodeIndex text scan), `tool_search` (deferred tier with session-scoped
  unlock), `cron_create/list/update/delete` (persistent schedule store),
  `enter_plan_mode`/`exit_plan_mode`, `read_session_context`, `send_message` (mailbox),
  `monitor_jobs`, `restore_checkpoint`, `get_task_output`/`wait_tasks`/`kill_task`/
  `list_background_jobs`, `browser_navigate`/`browser_snapshot`/`browser_click`/
  `browser_type` with the **WKWebView host driver wired via wry** (`WryBrowserDriver`,
  `src-tauri/src/browser.rs` — hidden per-chat `WebviewWindow`, exact-host navigation
  allow-list, per-mutation approval rows, TOCTOU revalidation), plus plugin executable
  tools and LSP post-edit diagnostics. `revise_plan` is deferred (unlocked by `tool_search`);
  browser verbs are offered only in a project whose browsing switch is on.
- **Permissions and safety**: `plan`/`ask`/`approve`/`auto`/`full` + legacy modes; deny/ask
  rules; workspace write confinement; Ask-mode approval + patch-review events; Always/Never
  grants; fail-closed cancellation; macOS Seatbelt write fence for `run_shell` when sandboxed
  (writable roots = workspace + temp only; the store's control plane — hooks.json, API keys,
  MCP credentials, cua-audit — is deny-read/deny-write to sandboxed shells, per audit fix
  `09bd30c`); SafeBash wrapper peeling restored (audit fix `09bd30c`: `env rm -rf src` is
  classified dangerous in Plan/Approve, matching Swift); repeated-failure guard.
- **Checkpoints**: pre-mutation file snapshots per turn, list with current diff data, restore,
  optional conversation rewind event.
- **Workspace store + IPC**: projects, sessions, conversations (with portable engine history),
  modes, settings, permission rules, engine settings, blocked/browse logs, API keys, automations
  storage, search, export/copy markdown, docs, files, `@` context expansion, attachments,
  commands, agents, plugins, project skills, TypeScript diagnostics, git worktrees with ignored
  dependency linking (`node_modules`, `.venv`, `venv`) and review/merge/revert/discard.
  Worktree branch records round-trip through the store for both `vibecode3/` and legacy
  `vibecode2/` prefixes (audit fix `50f5c36` — worktree chats were unsavable before it), and
  store mutations serialize through a lock.
- **Worktree workspace truth**: harness prompt receives worktree/main-checkout paths and linked
  dependencies; read-only reads in the main checkout are allowed; writes stay confined.
- **Skills**: progressive index + `load_skill`; discovers project and user roots
  (`.vibecoder`, `.grok`, `.claude`, `.cursor`, `.opencode`, `.agents`, `.config/opencode`);
  project skills win; model-invocation toggles persist in `SKILL.md`; in-session tool allowlist
  gate after `load_skill`.
- **Remote control** (`b147157`, off by default, fail-closed): loopback HTTP API (bearer token),
  Telegram/Discord/Slack gateways with idempotent prompt admission, durable replay journal
  (atomic writes per audit fix `50f5c36`), and the **ACP bridge** — Agent-Client-Protocol-style
  `session/load|prompt|cancel|stream|fork|replay|list|close` over the loopback API, including
  **conversation fork at a message boundary** (`ea63be8`).
- **Automation scheduler**: the due-tick loop runs in the Tauri runtime at startup
  (`7e25288`); `workspace:automation:due` fires run-now events.
- **Local-first policy**: cloud providers are opt-in and fail closed in both probe and engine
  start/commands; backend URLs are validated (loopback/LAN by default, provider hosts for opt-in
  clouds).

### Verification receipts (2026-12-31, HEAD `09bd30c`)

```bash
npm run check          # protocol drift + TS typecheck + cargo test --workspace + npm run test:js
npm run web:build      # Vite renderer bundle
cargo tauri build      # release binary, VibeCode3.app and DMG
npm run verify         # native bundle assertions: no sidecar / no libswift
```

All numbers below were re-computed fresh on the v0.1.0 release tree (2026-12-31).

- `cargo test --workspace`: **682 passing, 0 failed** — 485 harness unit tests (provider
  wire, journal incl. poisoning, checkpoints incl. path-shape guards, compaction incl.
  prepare-ahead, hooks incl. wrapper peeling + re-authorization, edit cascade, MCP + OAuth,
  browser, cua, memory incl. the LLM dream consolidator + wire mock, steering incl.
  steer-time reasoning replay, subagents, skill gate, cron suite, plan-mode pair, xcode pair) +
  80 harness integration tests (14 interruption incl. the steer-replay proof, plus session,
  safety, invariants, subagents, compaction, cua, memory edges, and 4 opt-in **live-model**
  tests that skip without a local server) + 30 workspace (29 unit + 1 env-gated store-seed
  helper) + 77 src-tauri shell tests (models incl. runtime-vs-trained context resolution,
  remote/ACP, MCP probe, workspace, browser policy, updater, startup probe) + the 10-test
  `vibe-bench` suite. The two custom-main smokes also PASS outside cargo's count:
  **real-WKWebView** browser smoke and **real-Wry** engine shell smoke (pool
  eviction + rewind).
  Known flake: `acp_bridge_enforces_auth_and_returns_the_active_chat_reply` hit its
  server-startup poll timeout once in three full runs under parallel load; it passes in
  isolation (5/5) and in two of three full runs. See RELEASE_NOTES.md.
- `npm run test:js`: **398 passing in 37 files** — VibeCode2's module suite (transcript,
  modes, permissions, composer, session/workspace, protocol, design-system) ported to vitest,
  plus the 12 publish-update manifest contract tests. Honest caveat from the JS audit
  (`docs/evidence/audit-js.md`): **100 of the 398 (25.1%) are
  dead-path tests** that exercise Node-only twin modules (`@modules/projects`,
  `@modules/engine-bridge`) the shipped webview never loads; 286 prove shipped renderer code.
  23 sidecar/Electron-main/benchmark-only test files were excluded at the port commit, each
  with a one-line reason.
- `npm run typecheck`: clean. `npm run protocol:check`: current (no drift).
- `cargo tauri build` + `npm run verify`: PASS — `VibeCode3.app` is **25 MB** (single Mach-O
  binary + `Info.plist` + `icon.icns`; no Frameworks directory), DMG **8.9 MB**, binary
  sha256 `da2182e802868a3b3768aca86feb7820ff1b908c097fdbb3511158f1d21851d9`,
  **no sidecar/Swift artifacts, no `libswift` linkage**, and the bundle is **Developer-ID
  signed** (TeamIdentifier `6LZ2DS9JPD`, timestamped; not notarized — `spctl` reports
  "Unnotarized Developer ID" until Apple notarization credentials are supplied). For
  comparison, VibeCode2's
  `.app` measures **270 MB** (Electron Framework 250 MB + 18 MB resources incl. the 15 MB
  Swift sidecar) with a **131 MB** DMG (`du`, same machine, same day).
- Vertical-slice wire + screenshot receipts (captured at `3909988`, same 52-tool catalog):
  `docs/evidence/vertical-slice-v2.png` (live turn), `docs/evidence/restore-v2.png` (relaunch
  restore from the Rust store), `docs/evidence/vertical-slice-requests-v2.json` +
  `vertical-slice-wire-v2.jsonl` (47 tools offered on a default-project wire:
  52 − 4 browser (switch off) − 1 deferred `revise_plan`).
- **Live-model qualification (2026-12-31, real Ollama)**: the packaged app drove a real
  local model end-to-end — probe with enriched context windows, streaming text turn,
  multi-step tool-call turn (`write_file` → `read_file` → file on disk), persisted history
  restored after relaunch, clean ⌘. cancel — plus opt-in live engine tests
  (`crates/vibe-harness/tests/live_qualification.rs`, env-gated) covering the same and
  proactive compaction against a small context window. Receipts, wire captures and
  screenshots: `docs/evidence/qualification/`. LM Studio / Unsloth Studio receipts are
  honest connection-refused NOT-RUN records.
- **Scoped truth-audits** (2026-12-31): harness (`docs/evidence/audit-harness.md` — 16
  truth-failures, 11 would-mislead, 6 cosmetic; T1/T2/T4 fixed at HEAD), workspace + shell
  (`docs/evidence/audit-shell.md` — 16 findings; the critical F1 and highs F2/F4 fixed at
  HEAD), JS test suite (`docs/evidence/audit-js.md` — the 25.5% tautology finding above).
  Every audit artifact is indexed in `docs/evidence/INDEX.md`.

> Note: the verification screenshots show the isolated test store; Full Disk Access is not
> granted to the ad-hoc-signed dev build, so the FDA banner is expected in the test window.

## VibeCode3-Rust vs VibeCode2

Same product contract (assistant-first UI, truth loop, tool catalog, permission modes,
store file formats, protocol/v0 schema — byte-identical, generated from one JSON). Different
body:

| | VibeCode2 (reference, `5e05bcf`) | VibeCode3-Rust (this repo) |
|---|---|---|
| Process topology | Electron main + renderer + **Swift sidecar** (`vibecode2-headless`) over an NDJSON pipe | **One native Tauri process**; harness compiled in |
| Agent runtime | Swift AgentCore (sidecar, out-of-process) | Rust `vibe-harness` crate, in-process |
| WebView | Chromium (Electron Framework, 250 MB installed) | WKWebView via wry (ships with macOS, 0 bytes added) |
| Installed size | `.app` 270 MB | `.app` **25 MB** |
| Download | DMG 131 MB | DMG **8.9 MB** |
| Harness tests | sidecar round-trips over the pipe (separate suite) | **in-process**: same test drives the engine loop + store directly; real-TCP SSE mocks, real-WKWebView/Wry smokes |
| Recovery evidence | TurnJournal JSONL + evidence rows (content digests, pid-liveness, effects-match, input digest) | TurnJournal JSONL + sha256 safe points (core resume rules ported+tested; the evidence rows are not — audit W1) |
| Store compatibility | native | reads/writes the same files; worktree records accept both `vibecode2/` and `vibecode3/` branch prefixes |

**What was gained:** one process instead of three; ~12× smaller installed app and ~16× smaller
download; no process supervision/pipe protocol; in-process tests (fail-closed paths tested at
the tier that ships); the full AgentCore tool catalog ported (52 tools, including the xcode
pair); prepare-ahead compaction; a real browser host driver inside the same process; remote
gateways + ACP bridge in-process; atomic store/journal writes with a mutation lock; and the
audit trail — three scoped truth-audits with receipts, with the critical findings fixed.

**What was lost:** the audits found **no dropped capability** on VibeCode2's shipped surface —
every tool, mode, event and store file either ports or is explicitly listed below as not-yet.
The Electron main + sidecar test suites themselves are gone by design (no such processes
exist); their JS twins that remained in `src/modules` are documented as reference-only.

**Honest tradeoffs:**

- **WKWebView, not Chromium.** No wry API exists for WebKit content rule lists, so the Swift
  sidecar's browser **subresource fence did not port**: an allow-listed page's own JS can
  fetch/XHR/WebSocket to hosts on no list (navigations are fenced exactly like Swift; in-page
  requests are not — harness audit T5, still open).
- **Async-only IPC.** Tauri commands are async, so the old synchronous `putSessionSync` is
  deliberately absent; the renderer's flushSync path falls back to the async `putSession`
  (behaviorally equivalent, one event-loop turn later).
- **macOS-first.** Electron is cross-platform out of the box; this build is verified on
  Apple Silicon macOS only (WKWebView, sandbox-exec, textutil).
- **Recovery evidence layer is thinner** than the Swift journal (no per-file content receipts
  in tool-result rows yet; harness audit W1) — resumable() core rules are ported and tested,
  the evidence rows are not.

## Not yet ported (honest current limits)

These return explicit errors/defaults in this build — they never pretend to work (each verified
against the code at HEAD):

- **Engine**: custom markdown agents for the `task` tool
  (`.vibecoder/agents/*.md` are listed by the workspace UI but unknown subagent types fall
  back to `general-purpose`), and the `hello` wire
  command (dead in an in-process harness; falls through to the explicit unknown-type error).
  The XcodeMCPBridge dynamic tools were **dropped by decision** (2027-01-02) — the direct
  `xcode_build`/`xcode_project_editor` pair is ported and always offered.
- **Workspace/UI**: synchronous `putSessionSync` (async fallback is used), PDF text extraction
  when `pdftotext` is absent (`brew install poppler` closes it; doc/rtf/html via macOS `textutil` works), code signing /
  notarization / update hosting — signing and the updater are now scaffolded (Developer ID
  signing via `VIBECODE3_SIGN_IDENTITY`, tauri-plugin-updater with minisign verification, DMG
  polish, `latest-mac.json` publish script; see [docs/PACKAGING.md](./docs/PACKAGING.md));
  notarization credentials and the update hosting location are still external inputs.
- **Protocol dead surface** (never emitted, noted in `protocol/v0/protocol.json`): the
  `build.passed/failed/skipped`, `stalled`, `iteration.cap_hit`, `tool.updated`, `hunk.recorded`
  events, the `max_turn_requests` turn outcome, and the `hello` wire command — the renderer keeps
  handlers for the events; the harness cannot produce them.
- **Browser driver degradations** (module-documented): no subresource fence (T5 above);
  an iframe's load event can complete the navigation wait early, so `browser_snapshot` can
  read a partial page (bounded by the 250 ms settle); browser policy is snapshotted at turn
  start, so a Settings change lands on the next turn, not mid-turn.
- **Tests**: the JS module suite carries the 98 dead-path tests described above (kept as the
  reference-implementation mirror, flagged for quarantine); the Electron-main and
  sidecar-roundtrip suites are intentionally absent (those processes don't exist); the
  tauri-bridge seam itself (196 lines) has no direct test (JS fake-bridge suites pin the
  contracts on either side of it). The performance/benchmark story is covered natively by
  `vibe-bench` ([docs/benchmarks/performance.md](./docs/benchmarks/performance.md)); the
  Seatbelt fence integration path is driven by sandboxed tests in
  `crates/vibe-harness/tests/safety.rs`.
- **Open audit findings**: the audits' 30 open items from 2026-12-31 are closed and
  independently verified (`docs/evidence/wave12-verification.md`: 28 closed on first pass, the
  2 partials — W8's driver-journaled refusals and W10's symlink restore — closed on top). The
  only genuinely open items are T5 (browser subresource fence — upstream-blocked, documented),
  W1 (the Swift journal's evidence layer — scheduled for the feature wave), and three accepted
  residuals (F6 per-record granularity, F11's process-bound scheduler, W9's doc-only no-cua
  guard) — all line-cited in `docs/ARCHITECTURE.md` §11.

See [docs/evidence/INDEX.md](./docs/evidence/INDEX.md) for the claim-to-evidence map, and
[docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md) for boundaries, invariants, capability status,
known limitations and the decision log. The packaging/signing/updater receipt lives at
[docs/evidence/packaging.md](./docs/evidence/packaging.md) (Developer ID signing verified;
notarization + a live hosted update swap honestly NOT RUN).

## Commands

```bash
npm install
npm run check            # protocol + typecheck + Rust tests + JS tests
npm run bench            # performance suite (loopback-mocked, no real model)
npm run web:build        # renderer bundle only
npm run dev              # cargo tauri dev (Rust + Vite dev server)
npm run build            # .app + .dmg (+ signed updater artifact with a minisign key)
npm run verify           # assert bundle is native Tauri with no sidecar
npm run publish:update   # build + write dist/latest-mac.json update manifest (docs/PACKAGING.md)
npm run protocol:gen     # regenerate TS + Rust protocol types from protocol/v0/protocol.json
```

Requires Rust toolchain from `rust-toolchain.toml` (`1.99.1`), Node 22+, and Xcode command line
tools (Tauri/WKWebView on macOS).
