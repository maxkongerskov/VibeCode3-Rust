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
  delta assembly, reasoning deltas, usage, history trimming at user boundaries, cancellation.
- **Aider-style edit cascade** (`edit_file`): exact line-tuple → uniform leading-whitespace
  re-indent → `...` elision with back-off, ambiguity counting, `replace_all`, partial_ok,
  and Swift's byte-identical failure diagnostics (nearest-chunk "Did you mean…").
- **Hook dispatcher**: SessionStart/UserPromptSubmit/PreToolUse/PostToolUse/Stop hooks from
  `<store>/engine/hooks.json` + `deny_tools.txt`, matcher semantics, 5s timeout fail-open,
  PreToolUse deny/ask decisions with `updatedInput` rewriting (all Swift quirks preserved).
- **MCP clients**: stdio JSON-RPC + Streamable HTTP + legacy SSE transports, per-turn pool,
  `server__tool` namespaced schemas and dispatch, 65,536-byte output budget with head+tail
  elision, per-tool timeouts (30/120s), server validation (≤50, name rules).
- **30 built-in tools**: the 26 above plus `task` (subagents with explore/plan/general-
  purpose toolsets, foreground + background) and `memory`/`memory_search`/`memory_get`
  (hybrid recall with Swift's exact scoring, extractive dream consolidation).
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

- `cargo test --workspace`: **442 passing, 0 failed** (verified 2026-12-31 after live-model
  qualification; includes 305+ harness unit tests incl. provider wire, journal, compaction,
  hooks, edit cascade, MCP + OAuth, browser, cua, memory, subagents, skill gate, the cron
  suite + plan-mode pair, 19 harness integration tests with real TCP/stdio mocks, 4 opt-in
  **live-model** tests that skip without a local server, workspace + src-tauri suites, and
  an env-gated qualification store-seed helper).
- `npm run test:js`: **385 passing in 37 files** — VibeCode2's module suite (transcript,
  modes, permissions, composer, session/workspace, engine-bridge pure surface, projects,
  protocol, design-system) ported to vitest; 23 sidecar/Electron-main/benchmark-only test
  files excluded honestly (see the port commit for the one-line reasons).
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

- **Engine**: the tool long tail (~11 tools: `web_search`/`fetch_url`/`apple_docs`/
  `fetch_rss`, `find_symbol`/CodeIndex, `tool_search` + deferred tier,
  `monitor_jobs`, `send_message`, `read_session_context`, xcode pair), plugin executable
  tools, LSP diagnostics, ACP fork-replay journal, prepare-ahead compaction, the browser
  WKWebView host driver (tools/policy are ported and tested; the driver is the Tauri
  shell's to inject), and the LLM memory consolidator (`consolidate` runs extractive-only;
  custom markdown agents fall back to general-purpose). Ported already: the cron suite
  (`cron_create`/`cron_list`/`cron_update`/`cron_delete` over the persistent
  `<store>/scheduledTasks` JSON store) and the plan-mode pair
  (`enter_plan_mode`/`exit_plan_mode` with the optional host approval reviewer).
- **Workspace/UI**: MCP task IPC (the TS `mcp-tasks` feature has no harness counterpart —
  evidence recorded in-code), synchronous `putSessionSync` (async fallback is used), PDF
  text extraction when `pdftotext` is absent (doc/rtf/html via macOS `textutil` works),
  code signing / notarization / updater. Ported already: remote gateways
  (Telegram/Discord/Slack + loopback API + ACP bridge), model-probe enrichment
  (LM Studio native v0/v1, Ollama tags/ps/show, vLLM hint), folder attachment picking,
  MCP OAuth IPC with full PKCE browser flow, browser settings + cua-driver policy + audit.
- **Tests**: the JS module suite is ported (385 tests); still not covered: the Electron-main
  IPC tests (that layer is intentionally absent), sidecar-roundtrip (no sidecar exists), and
  the live/benchmark suites.

See [docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md) for boundaries, invariants and the parity
roadmap.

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
