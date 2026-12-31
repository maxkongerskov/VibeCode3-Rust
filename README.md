# VibeCode3-Rust

A Tauri v2 desktop shell over **VibeCode3's assistant-first UI** and a native **Rust port of the
VibeCode2 harness + AgentCore**. Everything runs in one native process — **no Electron main
process, no Swift sidecar, no NDJSON pipe**.

> The folder is `VibeCode3-Rust`; the app product name is `VibeCode3` (version `0.0.1`).
> VibeCode2 remains untouched at `5e05bcf` as the reference implementation.

## Architecture — modular monolith

```text
React renderer (src/renderer, src/modules)
  └─ window.vibe Tauri bridge (src/renderer/src/tauri-bridge.ts)
       └─ one validated Tauri command: vibe_invoke(method, args)
            ├─ src-tauri: engine session pool · workspace/store IPC · model probe · dialogs/events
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
| `src-tauri` | Tauri window, IPC dispatch, engine pool per chat key, cloud opt-in checks, model probing, API-key injection, native dialogs, event emission |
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
  conversation/history (`docs/evidence/tauri-rust-vertical-slice.png`).
- **In-process harness loop**: OpenAI-compatible streaming SSE + non-streaming fallback, tool-call
  delta assembly, reasoning deltas, usage, history trimming at user boundaries, cancellation, and
  prepare-ahead background compaction (the summary is pre-generated at 60% of the trigger and
  swapped in while its prefix fingerprint still matches).
- **Aider-style edit cascade** (`edit_file`): exact line-tuple → uniform leading-whitespace
  re-indent → `...` elision with back-off, ambiguity counting, `replace_all`, partial_ok,
  and Swift's byte-identical failure diagnostics (nearest-chunk "Did you mean…").
- **Hook dispatcher**: SessionStart/UserPromptSubmit/PreToolUse/PostToolUse/Stop hooks from
  `<store>/engine/hooks.json` + `deny_tools.txt`, matcher semantics, 5s timeout fail-open,
  PreToolUse deny/ask decisions with `updatedInput` rewriting (all Swift quirks preserved).
- **MCP clients**: stdio JSON-RPC + Streamable HTTP + legacy SSE transports, per-turn pool,
  `server__tool` namespaced schemas and dispatch, 65,536-byte output budget with head+tail
  elision, per-tool timeouts (30/120s), server validation (≤50, name rules), and the
  Settings → MCP health probe (`workspace:mcp:probe`) that spawns a stdio server through the
  harness client, runs initialize + tools/list and reports its tools, bounded to 6 s.
- **52 built-in tools**: the full AgentCore catalog — core file/shell/git tools, the edit
  cascade, `task` (subagents with explore/plan/general-purpose toolsets), the memory trio
  (hybrid recall with Swift's exact scoring, extractive dream consolidation), network
  fetchers (`web_search` with DDG fallback, `fetch_url`, `apple_docs`, `fetch_rss`),
  `find_symbol` (CodeIndex text scan), `tool_search` (deferred tier with session-scoped
  unlock), `cron_create/list/update/delete` (persistent schedule store),
  `enter_plan_mode`/`exit_plan_mode`, `read_session_context`, `send_message` (mailbox),
  `monitor_jobs`, `restore_checkpoint`, `get_task_output`/`wait_tasks`/`kill_task`/
  `list_background_jobs`, `browser_navigate`/`browser_snapshot`/`browser_click`/
  `browser_type` (with the WKWebView host driver wired via wry), the macOS-gated Xcode pair
  (`xcode_build`, `xcode_project_editor`), plus plugin executable tools and LSP post-edit
  diagnostics. `revise_plan` is deferred (unlocked by `tool_search`); browser verbs are
  offered only in a project whose browsing switch is on.
- **Permissions and safety**: `plan`/`ask`/`approve`/`auto`/`full` + legacy modes; deny/ask
  rules; workspace write confinement; Ask-mode approval + patch-review events; Always/Never
  grants; fail-closed cancellation; macOS Seatbelt write fence for `run_shell` when sandboxed;
  repeated-failure guard.
- **Checkpoints**: pre-mutation file snapshots per turn, list with current diff data, restore,
  optional conversation rewind event.
- **Workspace store + IPC**: projects, sessions, conversations (with portable engine history),
  modes, settings, permission rules, engine settings, blocked/browse logs, API keys, automations
  storage, search, export/copy markdown, docs, files, `@` context expansion, attachments,
  commands, agents, plugins, project skills, TypeScript diagnostics, git worktrees with ignored
  dependency linking (`node_modules`, `.venv`, `venv`), review/merge/revert/discard.
- **Worktree workspace truth**: harness prompt receives worktree/main-checkout paths and linked
  dependencies; read-only reads in the main checkout are allowed; writes stay confined.
- **Skills**: progressive index + `load_skill`; discovers project and user roots
  (`.vibecoder`, `.grok`, `.claude`, `.cursor`, `.opencode`, `.agents`, `.config/opencode`);
  project skills win; model-invocation toggles persist in `SKILL.md`.
- **Local-first policy**: cloud providers are opt-in and fail closed in both probe and engine
  start/commands; backend URLs are validated (loopback/LAN by default, provider hosts for opt-in
  clouds).

### Verification receipts (2026-12-31)

```bash
npm run check          # protocol drift + TS typecheck + cargo test --workspace
npm run web:build      # Vite renderer bundle
cargo tauri build      # release binary, VibeCode3.app and DMG
npm run verify         # native bundle assertions: no sidecar / no libswift
```

- `cargo test --workspace`: **552 passing, 0 failed** (recomputed 2026-12-31 for the v0.1.0
  release gate: 424 harness unit tests incl. provider wire, journal, compaction, hooks, edit
  cascade, MCP + OAuth, browser, cua, memory, subagents, skill gate, the cron suite, the
  plan-mode pair and the Xcode pair; 64 harness integration tests with real TCP/stdio mocks
  (14 session, 12 interruption, 5 subagents, 2 cua, 4 compaction, 8 invariants, 15 safety —
  incl. the sandboxed Seatbelt fence — plus 4 opt-in **live-model** tests that skip without a
  local server); 16 workspace unit + 1 env-gated qualification store-seed helper; 47 src-tauri
  shell tests incl. the MCP probe). Both custom-main smoke binaries pass in the same run: the
  real-WKWebView browser smoke and the engine-shell pool/rewind test.
- `npm run test:js`: **384 passing in 36 files** — VibeCode2's module suite (transcript,
  modes, permissions, composer, session/workspace, engine-bridge pure surface, projects,
  protocol, design-system) ported to vitest; the node-only `mcp-probe` module test was
  removed once the probe became a real Rust handler with its own src-tauri tests;
  23 sidecar/Electron-main/benchmark-only test files excluded honestly (see the port
  commit for the one-line reasons). Of the 384, 98 exercise Node-only twins of live
  Rust paths — counted honestly in [docs/evidence/audit-js.md](./docs/evidence/audit-js.md).
- `npm run typecheck`: clean.
- `npm run verify`: PASS — 3 files in `VibeCode3.app` (native Mach-O binary, `Info.plist`,
  `icon.icns`), **no sidecar/Swift artifacts**, no `libswift` linkage.
- Real packaged app screenshots + raw mock-provider request summary:
  `docs/evidence/tauri-rust-vertical-slice.png` (live turn),
  `docs/evidence/tauri-rust-restored-chat.png` (relaunch restore from the Rust store),
  `docs/evidence/vertical-slice-requests.json`.
- **Live-model qualification (2026-12-31, real Ollama)**: the packaged app drove a real
  local model end-to-end — probe with enriched context windows, streaming text turn,
  multi-step tool-call turn (`write_file` → `read_file` → file on disk), persisted history
  restored after relaunch, clean ⌘. cancel — plus opt-in live engine tests
  (`crates/vibe-harness/tests/live_qualification.rs`, env-gated) covering the same and
  proactive compaction against a small context window. Receipts, wire captures and
  screenshots: `docs/evidence/qualification/`. Two launch-blockers the run uncovered
  (startup panic; every IPC call rejecting with "state not managed") are fixed on the
  branch — see the qualification receipts.

> Note: the verification screenshot shows the isolated test store; Full Disk Access is not
> granted to the ad-hoc-signed dev build, so the FDA banner is expected in the test window.

## Not yet ported (honest current limits)

These return explicit errors/defaults in this build — they never pretend to work:

- **Engine**: the LLM memory consolidator (`consolidate` runs extractive-only; custom
  markdown agents fall back to general-purpose) and the `hello` wire command (dead in an
  in-process harness; falls through to the explicit unknown-type error).
- **Workspace/UI**: synchronous `putSessionSync` (async fallback is used), PDF text extraction
  when `pdftotext` is absent (doc/rtf/html via macOS `textutil` works), code signing /
  notarization / updater. MCP task IPC (`mcp:task:*`) and the Settings MCP health probe
  (`workspace:mcp:probe`) are both ported (task runner with polling/TTL/progress events; probe
  over the harness stdio client).
- **Protocol dead surface** (never emitted, noted in `protocol/v0/protocol.json`): the
  `build.passed/failed/skipped`, `stalled`, `iteration.cap_hit`, `tool.updated`, `hunk.recorded`
  events, the `max_turn_requests` turn outcome, and the `hello` wire command — the renderer keeps
  handlers for the events; the harness cannot produce them.
- **Tests**: the JS module suite is ported (384 tests, 36 files); still not covered: the
  Electron-main IPC tests (that layer is intentionally absent), sidecar-roundtrip
  (no sidecar exists), and the live/benchmark suites. The Seatbelt write fence now has
  sandboxed integration tests (`crates/vibe-harness/tests/safety.rs`: fence-out,
  fence-in, missing-`sandbox-exec` fail-closed, `[seatbelt: session]` marker). 98 of the
  384 JS tests exercise Node-only twins of live Rust paths —
  see [docs/evidence/audit-js.md](./docs/evidence/audit-js.md).

See [docs/evidence/audit-prep.md](./docs/evidence/audit-prep.md) for the full claims
audit: 54 capability claims mapped to evidence, with quality labels and prioritized
fixes. See [docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md) for boundaries, invariants
and the parity roadmap.

## Commands

```bash
npm install
npm run check            # protocol + typecheck + Rust tests
npm run web:build        # renderer bundle only
npm run dev              # cargo tauri dev (Rust + Vite dev server)
npm run build            # signed-locally (ad-hoc) .app + .dmg
npm run verify           # assert bundle is native Tauri with no sidecar
npm run protocol:gen     # regenerate TS + Rust protocol types from protocol/v0/protocol.json
```

Requires Rust toolchain from `rust-toolchain.toml` (`1.99.1`), Node 22+, and Xcode command line
tools (Tauri/WKWebView on macOS).
