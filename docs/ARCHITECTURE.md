# VibeCode3-Rust — Architecture (modular monolith)

Status: **feature-complete port through the audit fixes; capability parity with VibeCode2's
shipped surface, with known limitations inventoried below.** This document is the authority for
module boundaries and invariants. Receipts were re-verified on the v0.1.0 release tree
(2026-12-31): `cargo test --workspace` 579 passed / 0 failed · `npm run test:js` 396 passed /
37 files · typecheck + protocol drift checks clean · `cargo tauri build` + `npm run verify`
PASS (25 MB `.app`, 8.9 MB DMG, Developer-ID signed, no sidecar/Swift artifacts, no `libswift`).

## 1. Principle

> The human owns intent, taste and trust. The harness owns workspace readiness, tools, evidence
> and recovery. The model owns technical judgment and execution.

VibeCode3-Rust keeps VibeCode2's assistant-first contract and truth loop, but replaces the
Electron main + Swift sidecar topology with **one native Tauri process**:

- React renderer stays a pure presentation layer.
- The agent harness is compiled into the Rust binary (`vibe-harness`).
- Workspace persistence and git worktree management are Rust (`vibe-workspace`).
- Wire types are generated once from `protocol/v0/protocol.json` into TS and Rust.
- **No sidecar, no NDJSON pipe, no Swift runtime, no Node main process in the bundle.**

Why a modular monolith: one state owner per concern, one atomic in-process boundary, no process
supervision/lifecycle complexity, shared schema, and the honesty of a single artifact. Modules keep
explicit public boundaries so the system can still be tested and reasoned about independently.

## 2. Crate / module map

```text
src/renderer, src/modules (TS/React)
        │  window.vibe  (src/renderer/src/tauri-bridge.ts)
        ▼
src-tauri  (Tauri v2 shell, single process)
  ├─ lib.rs        window/bootstrap, one `vibe_invoke` dispatcher, automation scheduler,
  │                MCP task runner wiring + `mcp:task:update` events
  ├─ state.rs      AppState: WorkspaceStore + EnginePool + McpTaskRunner + reqwest Client
  ├─ engine.rs     engine pool, session lifecycle, protocol event emission
  ├─ workspace.rs  workspace/store/worktree/project IPC + `workspace:mcp:probe`
  ├─ models.rs     /v1/models probe + local model catalog enrichment
  ├─ browser.rs    WryBrowserDriver — WKWebView host (hidden per-chat WebviewWindow):
  │                navigation allow-list, snapshot/click/type JS, per-mutation approvals
  ├─ updater.rs    tauri-plugin-updater: check/install commands + status views
  └─ remote.rs     remote control layer (off by default): loopback HTTP API (bearer),
                   Telegram/Discord/Slack gateways, ACP bridge (session load/prompt/
                   cancel/stream/fork/replay), idempotency + replay journal (atomic writes)
        │
        ├─ crates/vibe-harness   (pure Rust; no Tauri dependency)
        │    engine.rs        HarnessSession, turn loop, events, policy gate
        │    backend.rs       URL policy, OpenAI-compatible streaming client
        │    compatibility.rs provider wire-quirk resolution + prompt-cache keys
        │    thinking.rs      thinking/effort detection and wire encoding
        │    conversation.rs  portable ChatMessage JSON codec
        │    prompt.rs        harness rules, profile, workspace/memory/rules
        │    tools.rs         built-ins (52) + permission kinds + availability tiers
        │    editblock.rs     Aider-style SEARCH/REPLACE cascade (verbatim port)
        │    execute_code.rs  sandboxed python/js script runner
        │    git_tools.rs     git_status/git_diff/git_commit/create_pull_request
        │    project_diagnostics.rs  tsc/py_compile/swift build diagnostics
        │    xcode.rs         xcode_build (6 actions) + xcode_project_editor (pbxproj)
        │    websearch.rs     web_search + apple_docs (brave/serpapi/ddg)
        │    webfetch.rs      fetch_url + fetch_rss (SSRF guard, 2MB/10K caps)
        │    session_context.rs  read_session_context (cross-session retrieval)
        │    mailbox.rs       send_message → parent→child agent inbox (write-only)
        │    jobmonitor.rs    monitor_jobs (read-only in-app job listing)
        │    jobhistory.rs    durable job history under .vibecoder/jobs (restart repair)
        │    jobs.rs          background shell + subagent job manager
        │    subagents.rs     task tool + bounded child agent loops (depth gate 1)
        │    memory.rs        memory trio backend: hybrid recall, extractive dream
        │    codeindex.rs     SymbolIndex text scan + find_symbol (CodeNav text backend)
        │    cron.rs          cron suite over <store>/scheduledTasks (one JSON per task)
        │    planmode.rs      enter/exit_plan_mode + host plan-approval reviewer
        │    skillgate.rs     in-session tool allowlist after load_skill
        │    skills.rs        discovery, frontmatter, index, load_skill, packed cua-driver skill
        │    plugin_tools.rs  plugin_<bundle>_<tool> executable tools (JSON-over-stdio)
        │    diagnostic_lsp.rs  post-edit LSP diagnostics (spawn, diff before/after)
        │    pr_policy.rs     gh-first PR status policy
        │    permissions.rs   modes, rules, confinement, risk heuristics, SafeBash peeling
        │    interaction.rs   approvals/questions/patch review oneshot desk
        │    checkpoints.rs   per-turn file snapshots + restore (+ conversation rewind)
        │    compaction.rs    boundary model, safe cuts, model/extractive summaries,
        │                    prepare-ahead background compaction state machine
        │    hooks.rs         5-event hook dispatcher, PreToolUse decisions, updatedInput
        │    journal.rs       TurnJournal JSONL + sha256 safe points + resume rules
        │    cua.rs           cua-driver MCP policy gate: per-app allow/deny, audit JSONL,
        │                    repeat-failure guard, SecretRedactor (CuaProxy port)
        │    mcp.rs           MCP stdio/HTTP/SSE clients + pool; cua gate hook on tools/call
        │    mcp_oauth.rs     MCP OAuth (PKCE, token store) + cross-turn session pool holder
        │    mcp_tasks.rs     long-running MCP task runner (tasks/get/result/cancel polling)
        │    browser.rs       browser_* tools + browsing policy (driver seam, fails closed)
        │    output_budget.rs bounded head+tail output elision (64 KiB prompt budget)
        ├─ crates/vibe-workspace  (store + git worktree + project helpers)
        │    store.rs        JSON store (atomic temp+rename writes, mutation lock,
        │    │               vibecode2/ + vibecode3/ worktree branch acceptance)
        │    worktree.rs     worktree create/review/merge/revert/discard, dependency linking
        │    project.rs      docs/files/attachments/commands/agents/plugins/skills/search/
        │    │               export (redaction)/diagnostics; textutil+pdftotext extraction
        │    automations.rs  automations store + due-math
        └─ crates/vibe-protocol   (generated protocol/v0 types)
```

Dependency direction: `vibe-protocol` has no project deps; `vibe-harness` depends on
`vibe-protocol`; `vibe-workspace` depends on both (it uses backend URL validation and protocol
records); `vibecode3` (src-tauri) depends on all three. Frontend imports modules only through
`@modules/<name>`; renderer never touches Rust internals except through `window.vibe`.

## 3. IPC boundary

`window.vibe` keeps the Electron preload's structural contract (`src/preload/api.d.ts`) so the
copied renderer/modules need no business-logic rewrite. The Tauri bridge maps every call to:

```ts
invoke('vibe_invoke', { method: '<channel name>', args: [ ... ] })
```

Rust validates every payload again. The single dispatcher routes `engine:*` to `engine.rs` and
everything else to `workspace.rs`. Two commands deliberately bypass the dispatcher —
`check_for_updates` and `install_update` (`updater.rs`) — because the updater owns its own
status shape and must answer even when the workspace state is unavailable. Events are broadcast
with Tauri's event system:

| Event | Payload |
|---|---|
| `engine:event` | `{ chatKey, message: EventMessage }` (protocol/v0 shape, camelCase `type` tag) |
| `engine:exit` | `{ chatKey, code, signal, reason }` (idle-session LRU eviction) |
| `updater:progress` | `{ downloadedBytes, contentLength }` while an update download streams |
| `workspace:automation:due` | `{ automation, runId, sessionId }` (run-now + scheduler tick) |
| `mcp:task:update` | task progress records from the long-running MCP task runner |
| `workspace:remote:message` / `:cancel` / `:select` / `:new` / `:close` / `:decision` | remote gateways/loopback API → renderer routing |

The renderer event subscriptions mirror the old preload (`onEvent`, `onExit`, etc.) and return
unsubscribe functions. Tauri IPC is async-only; the old synchronous `putSessionSync` is
deliberately absent (the renderer's flushSync falls back to the async `putSession`).

## 4. Engine session lifecycle

One `HarnessSession` per chat key (maximum 6 live, LRU eviction of idle sessions; busy sessions are
never evicted). `engine:start`:

1. Validates input (`sessionId`, absolute existing `projectRoot`, model id, backend URL, cloud
   opt-in).
2. If `mainCheckout` differs from `projectRoot`, links gitignored dependencies into the worktree
   and repairs previously broken worktrees.
3. Injects the main-owned API key for the backend kind (never accepted from the renderer).
4. Builds `HarnessSession` with history, rules, engine settings, permission mode and sandbox flag.
5. Replaces any existing session for the same chat key.

`engine:command` covers protocol/v0 commands. `user.message` returns `turn.accepted` with a new
`turnId` and spawns the turn task; events are emitted in order, ending with `session.history` and
`turn.finished` after active-turn state is cleared. `cancel`, `approval.decision`,
`question.answer`, `patch.decision`, `permissions.set`, `mode.set`, `model.set`,
`capabilities.inspect`, `settings.update`, `checkpoint.list`, `checkpoint.restore` and `close`
work. Commands that are not ported return explicit errors (see README).

### Compaction

Active context is the slice from the last `[Compacted: ...]` system message onward; the full
transcript (including inactive prefix) stays persisted for history/rewind. `compact_history`
picks a cut that never orphans tool results, summarizes the prefix with the session's own model
(tool-free, temperature 0.2, bounded transcript render) and fails open to a deterministic
extractive summary. An optional focus line is preserved inside the boundary text. Manual
`context.compact` runs between turns; the loop compacts proactively when the token estimate
crosses the per-window trigger before a request; and **prepare-ahead background compaction**
(`ea63be8`, Swift `scheduleBackgroundCompactionIfNeeded`/`finishBackgroundCompaction`/
`applyBackgroundCompactionIfDue`) pre-generates the summary in a background task after a turn and
applies it at the next trigger without blocking the model request. Token discipline is
double-checked: every conversation-rewrite path resets the prepared token estimate.

### Recovery

`TurnJournal` writes a JSONL journal per turn under
`<store>/recovery-<sha256(sessionId)>/turns/<turnId>.jsonl` plus a safe-point snapshot with a
SHA-256 receipt. `session.start` reconciles journals whose owning pid is dead (appending an
explicit `turn.interrupted` boundary) and offers `resumableTurnId` only when the requested turn
is the latest journal, the turn.start scope hash matches (session id, workspace, backend,
model, permission, effort, rules, settings), the snapshot digest matches its receipt, the last
event is the safe point followed only by `turn.interrupted`, and the session runs sandboxed.
Any effect after the safe point (tool dispatch, approval, steer, resume.block, checkpoint
restore, compaction) permanently blocks resume — human inspection required. `turn.resume`
consumes the old point (`turn.resumed` marker) and continues the saved conversation without
replaying the user message.

### Background jobs

`BackgroundJobs` owns shell jobs (`run_shell {background:true}`, spawned under the same
sandbox profile) and subagent registrations. Snapshots expose live output while running;
completion publishes a `background.job.completed` wake event plus a pending-completion queue.
`get_task_output` / `wait_tasks` (wait_all/wait_any) / `kill_task` / `list_background_jobs`
are first-class tools; `jobs.list` / `jobs.kill` are session IPC. Terminal jobs persist to the
project's `.vibecoder/jobs/` (durable history with dead-process repair, `jobhistory.rs`).

### Turn loop

```text
user.message
  → checkpoint snapshot boundary (pre-turn conversation stored)
  → emit turn.started + message.user
  → loop:
      emit iteration.started + step.started
      assemble system prompt (rules, mode, sandbox fence, worktree truth, project rules,
                              memory, skills index)
      fit history to request budget at user boundaries (persisted history untouched)
      stream /chat/completions (text/reasoning deltas, usage, tool-call deltas)
      emit message.assistant
      if no tool calls: emit step.finished → turn.finished(stop|length)
      for each tool call:
        policy gate (plan/ask/approve/auto/full + rules + confinement)
        optional approval row / patch-review sheet (fail-closed on cancel)
        emit tool.started → execute → tool.finished + tool.result
        append tool message; repeated identical failure is refused
        tool_search hits: merge revealed deferred tools into the session unlock set
      drain pending steers into the live conversation
  → commit conversation (success only), emit session.history
  → emit turn.finished (or turn.error + turn.finished on failure/cancel)
```

Cancellation settles every pending approval/question/patch fail-closed; mutating tools snapshot
pre-state before writing so a cancelled/failed turn can be reviewed/restored.

### Streaming transport

`backend.rs` implements `/chat/completions` with SSE parsing (including `[DONE]`, usage-only
chunks, reasoning aliases, tool-call argument deltas) and a non-streaming JSON fallback. Cancellation
is `select!`-driven around connect, headers/body and each stream chunk. Base URLs follow the same
default-deny policy as VibeCode2:

- Local kinds: loopback / LAN / `.local` / `.lan` / `.internal` hosts normalized to `/v1`.
- Named cloud kinds: opt-in required at IPC and only their provider host is accepted.
- Anonymous public hosts are refused for `custom`.

Provider quirks (token-limit field name, reasoning replay, finish-reason strictness, stream
usage, per-session prompt-cache keys) are resolved per provider/model in `compatibility.rs`,
with the model's explicit overrides winning.

## 5. Safety & permission invariants

- **Plan** is read-only: mutations and non-inspection shell commands are denied at dispatch.
  Shell classification peels wrapper commands first (`env`/`nohup`/`nice`/`timeout`/`xargs`/
  `stdbuf`/`watch` — Swift `SafeBash.wrapperPrimaries`, restored by audit fix `09bd30c`), so
  `env rm -rf src` is dangerous in Plan and Approve; any dangerous segment forces non-RO.
- **Ask** asks before every tool except `ask_user`; file changes additionally go through the
  patch-review sheet (`patch.requested`/`patch.decision`) before writing.
- **Approve** runs routine tools; risky heuristics (credentials/secrets, privilege escalation,
  destructive commands, delete, external tools, **all namespaced MCP tools** — audit fix
  `09bd30c` restored Swift's "every MCP tool asks" rule) ask first.
- **Auto** does not ask while the OS sandbox is on; risky actions ask when it is off.
- **Full** explicitly bypasses asks; no workspace write fence. Still honors explicit deny rules.
- Explicit deny rules apply in every mode; explicit ask rules apply except Full.
- Mutating tools are confined to the open worktree/workspace (unless Full). Reads may use the
  main checkout when the session runs in a linked worktree (read-only audit guidance).
- `run_shell` on macOS with sandbox on wraps `/bin/zsh -c` in `/usr/bin/sandbox-exec` with a
  write fence limited to workspace/temp (audit fix `09bd30c`: the store and its `engine/`
  control plane are **not** writable — Swift parity; `hooks.json`, `api-keys.json`,
  `mcp_credentials.json` and `cua-audit.jsonl` are additionally deny-read) and a read-deny
  for untrusted config names; missing `sandbox-exec` fails closed. Output reports real
  `[seatbelt: session|off]` and `[exit N]` plus `shellExitCode`; timeout/cancel kill the child.
- API keys never enter renderer snapshots; cloud revocation is checked on probe, start, model
  switch and inference commands against the active chat's backend kind.
- Tools that are not ported are absent from the tool catalog and capabilities report. Settings
  updates containing hooks policy fail with an explicit error instead of being stored
  while inert.
- **Browser**: browser settings are validated and stored like the Swift sidecar (host allow-list,
  max 60, normalized); the four `browser_*` tools are catalogued and offered only while the
  project's browsing switch is on. The harness `BrowserDriver` seam fails every call closed with
  the explicit no-driver error until a host is injected; the Tauri shell injects
  `WryBrowserDriver` (`src-tauri/src/browser.rs`) — hidden per-chat `WebviewWindow`, the Swift's
  exact snapshot/click/type JS, the navigation allow-list gate on every wry navigation,
  per-mutation approval rows through the session's interaction desk, and
  generation/element-signature TOCTOU revalidation. **Known degradations** (documented in the
  module, carried here per the audits): no subresource fence (no wry API for WebKit content
  rule lists — an allow-listed page's in-page fetch/XHR/WebSocket is not confined, harness
  audit T5), and an iframe's load event can complete the navigation wait early (partial-page
  snapshots, bounded by the 250 ms settle). Policy is snapshotted at turn start (the sidecar
  re-read a `SessionBrowserDriver` policy per call), so a Settings change lands on the next
  turn, not mid-turn. Nothing fakes a navigation, snapshot or mutation result.
- **Computer use (cua_driver MCP server)**: the Swift sidecar wrapped the `cua_driver` stdio
  server in a re-exec'd policy proxy (`CuaProxy --cua-proxy`); the harness runs the same
  interception in-process on the pool's `tools/call` path (`cua.rs` + `mcp.rs`). Every
  `cua_driver__apps`/`__computer`/`__browser` (and unknown cua tool) call is checked against
  the session's `computerUse` settings — `defaultAppAccess` plus first-match per-app rules on
  normalized name variants — and allowed calls are forwarded with the Codex-style
  `_meta` confirmation metadata. Local denials surface as tool errors quoting the reason and
  the Settings path. Every decision appends a redacted JSONL record to
  `<store>/engine/cua-audit.jsonl`. An immediate identical retry of a failed call is refused
  with the last error. PID selection fails closed; a missing policy config reproduces the
  Swift's missing-env default (allow, no rules, audit off). Sessions with an enabled
  `cua_driver` server also discover the packed `cua-driver` skill and get the harness prompt's
  "use ONLY the `cua_driver__*` tools" line. Known limitation (harness audit T7): rules match
  app-name variants only, not bundle ids — a bundle-id Deny rule silently falls to the
  default; the UI copy overpromises.
- **Tool availability tiers** (AgentCore `ToolAvailability`): every builtin ships in the tool
  schemas except *deferred* tools, which stay hidden until the model finds them via
  `tool_search`. A successful search merges the revealed names onto the session's unlock set
  — later iterations and turns in that session include the schemas; other sessions never see
  the unlock. `revise_plan` is the deferred builtin today (AgentCore parity). `find_symbol`
  answers from the ported CodeIndex (`codeindex.rs`, a substring scan — the harness has no
  language server, so results always carry `backend: text-index` plus the honesty line).
  Swift's third tier `.platformGated` has no Rust counterpart; its only users were the
  XcodeMCPBridge dynamic tools (not ported — the direct `xcode_build`/`xcode_project_editor`
  pair is).

## 6. Workspace store and worktrees

The store keeps VibeCode2's file names and JSON shapes (`projects.json`, `sessions.json`,
`modes.json`, `settings.json`, `permissions.json`, `engine.json`, `blocked.json`,
`automations.json`, `api-keys.json`, `conversations/`, `browse/`, `worktrees/`). Reads sanitize
and degrade safely; a corrupted (or unreadable) `settings.json` fails closed — it is moved aside as
`settings.json.corrupt-<ts>` (nothing a later write destroys) and surfaces as a `settingsError`
in `workspace:load` instead of silently resetting to defaults. Writes are atomic temp+rename,
and `api-keys.json` is written with the private discipline: the temp file is born 0600 and the
chmod is checked, so the keys are never world-readable at any instant. Store mutations serialize
through an `Arc<Mutex<()>>` lock (audit fix `50f5c36`). The Rust sanitizers mirror the TS
validation surface (ids, absolute paths, enum values, API key stripping, engine history
length/format).

Worktrees are created under `<store>/worktrees/<projectId>/<sessionId>` on branch
`vibecode3/<session>`; the store accepts both `vibecode3/` (this harness) and legacy
`vibecode2/` records (audit fix `50f5c36` — the prefix rename at `380d3ed` had made every
worktree session record unsavable). Git commands are argv-only (no shell interpolation) with
terminal prompts disabled. Reviews use a disposable index copy and exclude top-level `.vibecoder`
metadata from status/review/merge. Creation links gitignored dependency directories from the
main checkout — the three top-level names (`node_modules`, `.venv`, `venv`) plus a bounded
scan for nested ones (`packages/*/node_modules`, a sub-directory `.venv`) — and appends each
link to the worktree's local `info/exclude` so symlinks never pollute diffs.
`workspace:worktree:revert-file` refuses paths under those links, so a revert can never
resolve through a symlink and delete shared files in the main checkout. Session move and
delete keep the same contract as the renderer: a chat's worktree is discarded before the
record is dropped, and the operation refuses — with the reason — when the checkout cannot be
removed; a checkout is never orphaned with no record pointing at it.

## 7. Data model / persistence

- `engineMessages`: portable ChatMessage JSON compatible with AgentCore/Swift encoding (UUID id,
  role, content, reasoningContent, toolCalls, toolCallID, timestamp as seconds since 2001-01-01,
  images) with normalization for wire-shaped older histories and pairing validation.
- Checkpoints: `<store>/engine/checkpoints/<project-hash>/<turnId>.json` store pre-mutation file
  content (UTF-8, ≤2 MB; binary/directories marked skipped) and the pre-turn conversation for
  rewind. Restore writes/removes files and marks the checkpoint consumed.
- Events: `vibe_protocol::EventMessage` is an internally tagged serde enum generated from the
  schema; serialization matches the TypeScript `ServerMessage` union (`type` field + camelCase).
- Settings/tool toggles: `EngineSettings.tools` accepts only catalog names; skill toggles edit
  managed SKILL.md frontmatter (`disable-model-invocation: true`) so discovery survives restarts.
- Protocol dead surface (never emitted, noted in `protocol/v0/protocol.json`): `build.passed/
  failed/skipped`, `stalled`, `iteration.cap_hit`, `tool.updated`, `hunk.recorded`,
  `max_turn_requests`, and the `hello` wire command.

## 8. Protocol schema & codegen

Single source: `protocol/v0/protocol.json` (copied from VibeCode2, kept identical so the
renderer's TypeScript protocol module and Rust types cannot drift). `npm run protocol:gen` writes
`src/modules/protocol/generated.ts` and `crates/vibe-protocol/src/generated.rs`.
`npm run protocol:check` fails on drift.

## 9. Truth loop, verification and constraints

- No claims without receipts: tests use isolated temp stores/worktrees and a real loopback mock
  provider; the bundle verifier asserts absence of sidecar/Swift artifacts and `libswift` linkage.
- Real packaged artifact evidence: `docs/evidence/vertical-slice-v2.png` (live tool turn) and
  `docs/evidence/restore-v2.png` (relaunch restore) captured from the packaged app on a private
  display, driven through its own GUI — no test hooks.
- Keep VibeCode2 and its live store untouched while iterating here; default app store is separate.
- No arbitrary dollar/iteration/retry caps: turns run until the model stops, the user cancels, or
  a real transport/backend failure surfaces. Repeated identical failing tool calls are refused
  with an explanation (a loop guard, not a budget cap). Context fitting trims only the request
  copy at user boundaries; it never rewrites persisted history.
- Three scoped truth-audits (harness, workspace+shell, JS suite) were performed 2026-12-31 with
  line-cited findings; their artifacts live in `docs/evidence/` and are summarized in §11.

## 10. Capability status

Receipts re-verified at HEAD `09bd30c`. "Tested" = a test drives the shipped path at the tier
that matters (in-process integration over real TCP mocks, or a real-UI smoke).

| Capability | Status | Receipts |
|---|---|---|
| Tauri shell, full assistant-first UI | Shipped, tested (renderer suite) | 396-test JS suite; packaged-app v2 receipts |
| Engine loop: streaming SSE, tool calls, cancel | Shipped, tested | `session.rs` 14 integration tests; live Ollama qualification |
| Non-streaming fallback, reasoning aliases, usage | Shipped, tested | `invariants.rs` 8; `backend.rs` units |
| Provider wire quirks + prompt-cache keys | Shipped, tested | `compatibility.rs` units |
| Edit cascade (`edit_file`) | Shipped, tested | 44 unit tests + end-to-end integration |
| Hooks dispatcher (5 events, `updatedInput`) | Shipped, tested | `hooks.rs` 29 tests (fail-open + wrapper payloads) |
| MCP stdio/HTTP/SSE + pool + budget | Shipped, tested | `mcp.rs`/`output_budget.rs` units; integration |
| MCP OAuth (PKCE) + session pools | Shipped, tested | `mcp_oauth.rs` units + integration |
| MCP tasks (`mcp:task:*`) + health probe | Shipped, tested | src-tauri units (runner, probe) |
| 52-tool catalog (incl. xcode pair) | Shipped, tested | catalog units; xcode units; wire receipts |
| Subagents (`task`) | Shipped, tested | `subagents.rs` 5 integration + units (custom markdown agents not ported) |
| Memory trio (recall, dream, opt-in LLM consolidator) | Shipped, tested | `memory.rs` units incl. the LLM path (`llm_wire_tests`) |
| Prepare-ahead background compaction | Shipped, tested | `compaction.rs` 4 integration + units |
| ACP conversation fork | Shipped, tested | remote.rs units (fork-at-boundary test) |
| Checkpoints + rewind | Shipped, tested | units + safety/integration; honesty gaps T13/T14 open |
| Recovery journal + resume | Shipped, tested core | `interruption.rs` 12; evidence layer thinner than Swift (W1) |
| Browser tools + WKWebView driver | Shipped, tested | browser units; real-WKWebView smoke PASS; subresource fence not ported (T5) |
| CUA gate (cua_driver proxy) | Shipped, tested | `cua.rs` 2 integration + units; bundle-id rules not matched (T7) |
| Cron/plan-mode tools | Shipped, tested | cron suite + plan-mode pair |
| find_symbol / tool_search | Shipped, tested | codeindex + deferred-tier units |
| Network fetchers (search/fetch/docs/rss) | Shipped, tested | websearch/webfetch units (SSRF guard) |
| Plugin tools + LSP diagnostics | Shipped, tested | plugin confinement units; LSP bridge units |
| Workspace store + worktrees | Shipped, tested | 16 workspace units + integration; branch-prefix regression fixed + tested |
| Remote gateways + loopback API + ACP bridge | Shipped, tested | remote.rs units incl. ACP fork (mock endpoints); flaky startup poll (see §11) |
| Automation scheduler | Shipped, tested | automations units; scheduler spawned at startup |
| Skills (discovery, gate, toggles) | Shipped, tested | skills + skillgate units |
| Live-model qualification (real Ollama) | Shipped, receipted | `docs/evidence/qualification/` |
| Custom markdown agents (`task`) | **Not ported** (falls back to general-purpose) | explicit parse fallback |
| XcodeMCPBridge dynamic tools | **Dropped by decision** (direct pair is) | user decision 2027-01-02; §12 entry 17 |
| `putSessionSync`, PDF w/o `pdftotext` | **Not ported** | async fallback / textutil |
| Signing / notarization / updater | Signing + updater scaffolded, tested | `docs/evidence/packaging.md` (Developer ID signing verified; notarization creds + update hosting still external) |

## 11. Known limitations (permanent record from the audits)

The three scoped audits (2026-12-31) are the permanent evidence: harness
(`docs/evidence/audit-harness.md`), workspace + shell (`docs/evidence/audit-shell.md`), JS suite
(`docs/evidence/audit-js.md`). Fixed findings are listed with their fix commits; everything else is
open with line-cited chains and fix lists in the audit docs.

**Fixed at HEAD:**

- F1 (critical): worktree sessions unsavable — store sanitizer rejected `vibecode3/` branches;
  both prefixes now accepted, shipped-chain regression test added (`50f5c36`).
- F2: ACP journal writes not atomic (contradicted its own doc) — now tmp+rename (`50f5c36`).
- F4: store read-modify-write races — `WorkspaceStore` mutation lock (`50f5c36`).
- T1: Plan/Approve bypass via shell wrapper commands (`env rm -rf src`) — SafeBash wrapper
  peeling restored, `sed -n w`, `kill/pkill/killall/eval/source` etc. added to dangerous
  lists (`09bd30c`).
- T2: seatbelt fence made the store's control plane writable and secrets readable — writable
  roots no longer include the store; hooks/api-keys/credentials/audit are deny-read (`09bd30c`).
- T4: Approve-mode MCP risk flag missed every namespaced tool — now `is_mcp_tool_name` (`09bd30c`).
- F3: `session:move` silently orphaned worktrees it could not discard and `session:delete` never
  touched the worktree — both now discard the checkout before rewriting/dropping the record and
  refuse (with the reason) when git will not let it go; legacy `vibecode2/` worktrees are valid
  move/delete/review targets again.
- F5: `session:export` honored any absolute path the renderer named — a renderer-named path is now
  confined to a bound project, the store, or `$HOME`; the native save dialog stays unrestricted.
- F6: corrupted settings silently reset to defaults and the next write destroyed the original —
  a corrupted or unreadable `settings.json` is preserved as `settings.json.corrupt-<ts>` and
  `workspace:load` surfaces an explicit `settingsError`.
- F7: `api-keys.json` was world-readable between rename and chmod, and a failed chmod was ignored —
  the temp file is born 0600 and the chmod is checked (private write discipline, like
  `McpTokenStore`).
- F8: `fork_conversation` re-read its source between boundary resolution and the prefix slice
  (TOCTOU with a reachable `messages[..K]` panic) — one read under the store's mutation lock; the
  slice is in bounds by construction.
- F15: worktree dependency linking was top-level-only and `revert_worktree_file` could delete
  through a dependency symlink into the main checkout — nested gitignored dependency dirs are
  linked (bounded scan) and revert refuses paths under the linked names.

**Fixed in the Wave 12 close-out (2027-01-01, verified by
`docs/evidence/wave12-verification.md`: 28 closed / 2 partial-at-verification, both partials
since closed):**

- T10/T11/T12 (hooks, `b84b68d`): hook capture drains past the 64 KiB cap and records overflow
  distinctly; CC `Tool(pattern)` matchers are parsed and evaluated (`HookMatcherRule` port with
  alias/pattern/segment semantics) instead of silently skipped; non-fatal hook dispatch errors
  and load notes surface as Info events / result notes; cancel settles an in-flight question
  deterministically as "cancelled before the user answered" (biased select + drop-the-sender),
  never "user dismissed — proceed with best judgment".
- T13/T14/W2 (checkpoints, `8b1cc9b`): a failed checkpoint capture refuses the mutation at every
  call site; the store has per-file sha256 integrity, fsync, and in-process + cross-process
  locks; rewind without a conversation snapshot fails whole before any file is touched.
- T15/T16/W10 (memory/skills, `f372c17`): SKILL.md toggles are atomic with a cross-process lock;
  end-turn capture failures emit a visible Info event; corrupt memory index, persist failures,
  unreadable SKILL.md, truncation and toggle-of-unknown-skill all fail loud. The verifier's W10
  residual (symlink restore) is closed on top: symlinks are captured as links (target content
  captured separately) and recreated as links on restore (`43a57d6` + follow-up).
- F3/F5/F6/F7/F8/F15 (store, `b4bf4b2`): session move/delete never orphan worktrees; export
  paths are confined; corrupt/unreadable settings are preserved with an explicit error;
  api-keys.json is 0600 from birth with checked chmod; fork reads under the mutation lock;
  dependency symlinks are fenced and nested deps are linked.
- T7/W4/W7/W8/W9/F14 (browser/CUA/MCP, `47bbe8c`): CUA rules match bundle ids (XML Info.plist
  read + installed-app index, binary plists fall back to names); MCP transport reads are
  process-capped (1 MiB lines, 8 MiB bodies) ahead of the prompt budget; a denied redirect fails
  the pending load fast with HostNotAllowed instead of a fake 20 s timeout; tool-driven visit
  rows are journaled per-session AND page-initiated refusals are journaled by the driver
  (verifier's W8 residual closed); CUA audit drops are counted and surfaced with a recovery
  marker row; policy-timing caveat carried into the top-level docs.
- F9/F10/F11/F13/F16 (remote, `82b0832`): loopback reads/writes are deadline-bounded and the
  token compare is constant-time; gateway cursors persist (atomic 0600); automations record a
  run only after successful delivery and roll back on failure, and `session/new` waits 8 s
  instead of answering the alias at 350 ms; eviction honors running jobs and pending rows, and
  stale resolves return explicit errors; `run_git` has a 30 s timeout and `identity_args` checks
  `user.name` and `user.email` independently.
- Pre-v0.1.0 fixes for the record: T1/T2/T4 (`09bd30c`), T3/T6/T8/T9 (`9441e32`),
  F1/F2/F4 (`50f5c36`).

**Genuinely open (with reasons):**

- T5: the browser subresource fence is upstream-blocked — wry exposes no WebKit content-rule
  API. Documented in the module, the tool schema, §5 and the README; revisit when wry grows the
  API or via a local proxy design.
- W1: the Swift journal's evidence layer (content digests, pid-liveness, effects-match,
  input-digest) is not ported — scheduled as a Wave 13 feature port.
- F6 residual (accepted): session/project records still drop malformed entries silently;
  per-record granularity was judged reasonable, the mute part stands.
- F11 residual (accepted): the scheduler loop is process-bound with no explicit shutdown flag
  (the phantom-run fix did not need one).
- W9 residual (accepted): the no-cua `McpSessionHolder::acquire` guard is documentation-only;
  production always passes a policy, drops are counted, and the wrapper is marked test-only.
- JS suite: 98/396 tests (24.7%) exercise Node-only twin modules the shipped webview never
  loads; 4 tested-validator policies contradict the shipped Rust validator (key stripping vs
  refusal, `turn.resume` grammar, empty answers, input caps); 6 test-file headers cite
  architectures that don't exist here. Disposition recommended in the audit: port the
  contradictions into Rust tests, quarantine the twins with honest headers.
- Test flake: `acp_bridge_enforces_auth_and_returns_the_active_chat_reply` — server-startup poll
  times out under full-workspace parallel load (observed 1-in-3 runs; 5/5 in isolation). The
  ACP server-ready poll needs a longer/condition-based wait.

## 12. Decision log

Chronological, one entry per major decision, with the commit that landed it:

1. **Tauri v2 single-process switch** (foundation). Replace Electron main + Swift sidecar +
   NDJSON pipe with one native process; React renderer unchanged in contract, harness/workspace
   become Rust crates. Gains: one state owner per concern, no process supervision, in-process
   tests, 23 MB vs 270 MB installed. Kept: protocol/v0 JSON, store file formats, the preload's
   `window.vibe` structural contract (`src/renderer/src/tauri-bridge.ts`).
2. **Generated protocol, one schema** (foundation). `protocol/v0/protocol.json` generates both
   the TS and Rust type layers (`scripts/codegen-protocol.mjs`); drift check in `npm run check`.
   Dead wire surface (`build.*`, `stalled`, `iteration.cap_hit`, `max_turn_requests`,
   `tool.updated`, `hunk.recorded`, `hello`) is retained in the schema with explicit
   never-emitted notes rather than deleted, so the renderer needs no rewrite.
3. **VibeCode2's store formats and branch-record compatibility kept** (foundation) — with the
   later decision to rename new worktree branches to `vibecode3/<session>` (`380d3ed`), which
   the store sanitizer missed; accepted back as a legacy prefix when audit F1 exposed it
   (`50f5c36`). Live VibeCode2 stores are never opened by default.
4. **Local-first, default-deny URL policy kept** (foundation): loopback/LAN allowed for local
   kinds, named clouds opt-in with provider-host pinning, anonymous public hosts refused.
5. **Aider-style SEARCH/REPLACE over JSON patches** (`05e9040`): small models cannot reliably
   escape JSON strings; the cascade is ported verbatim from AgentCore/Aider with byte-identical
   failure diagnostics.
6. **Hooks fail-open with the Claude/Grok exit-code contract** (`2ed781a`): exit 2 denies, JSON
   decisions override, other failures allow; 5 s timeout kills; `deny_tools.txt` fails closed
   before hooks run. (Documented AgentCore parity; the missing *visibility* of skipped/denied
   hooks is audit T11, still open.)
7. **MCP output budget is a prompt budget** (b556006): 64 KiB head+tail elision bounds what
   reaches the model; process-level line caps were audit W4, still open.
8. **Deferred tool tier** (`44efe1a`): `revise_plan` hidden until `tool_search` finds it,
   session-scoped unlock — AgentCore `ToolAvailability` parity.
9. **Browser seam + wry injection** (`d3dbf50`, `e5e5082`): the harness defines a `BrowserDriver`
   trait that fails closed with no host; the Tauri shell injects a wry/WKWebView driver per
   chat. Kept the Swift chain (exact-host allow-list, local-address refusal, per-mutation
   approval rows, TOCTOU revalidation); subresource fencing has no wry API and is documented
   unported.
10. **CUA in-process interception** (`912b81f`): the sidecar's re-exec'd CuaProxy becomes an
    in-process gate on the MCP pool's `tools/call` — same policy semantics, audit JSONL, packed
    skill, repeat-failure guard.
11. **Remote control in the shell** (`b147157`, `ea63be8`): gateways/loopback API/ACP bridge run
    inside the Tauri process, off by default, fail-closed; the SQLite ACP journal became an
    atomically-written JSON file (no native deps), with conversation fork at message boundary.
12. **Prepare-ahead compaction** (`ea63be8`): Swift's background schedule/finish/apply ported
    with double-checked token discipline, so trigger-crossing turns don't stall on a summary
    request.
13. **Audits before sign-off** (`4c22cc6` → `09bd30c`): claims inventory first, then three
    scoped truth-audits; criticals fixed same-day (F1/F2/F4, T1/T2/T4) with regression tests;
    remaining findings carried as §11 rather than silently dropped.
14. **JS suite ported as-is, then audited, kept with a flag** (`dab5e05`, `bd0646b`): the 385-test
    VibeCode2 vitest suite was ported wholesale to protect the renderer modules; the audit
    found 98 dead-path tests (Node twins of Rust paths) and 4 validator contradictions; the
    twins are retained as the reference mirror with the disposition documented, not deleted
    silently.
15. **The runtime context window beats the trained ceiling, everywhere** (this session, live
    receipts): Unsloth Studio reports `context_length: 500000` (what the loaded GLM-5.3-Flash
    GGUF is served with) next to `native_context_length`/`max_context_length: 1048576` (the
    GGUF trained maximum); the probe used to read the ceiling first and displayed 1M — a lie
    the meter, compaction budgets and subagent budgets all inherited. Resolution precedence is
    now `context_length` (runtime) → `max_context_length` → `native_context_length`, mirrored
    in Rust (`src-tauri/src/models.rs`) and TS (`src/modules/engine-bridge/models.ts`); for
    Ollama the `/api/ps` runtime context replaces `/api/show`'s trained maximum for loaded
    models. Regression tests carry the live Studio shape.
16. **Steer-time reasoning replay** (this session, server-behavior receipts): llama.cpp-family
    servers strip `reasoning_content` from prior assistant rows when building the prompt —
    proven live against Unsloth Studio with a secret-word canary (the model denied ever being
    told a word that existed only in replayed reasoning, in both the plain and tool-call
    shapes). The harness therefore replays the current turn's own reasoning as a wire-only
    `<system-reminder>` row before a mid-turn steer drains, so commenting on "what the model
    was just thinking" works regardless of the server's template. It rides the existing
    wire-only convention (excluded from search/handoff/summary rendering), stays in the
    committed history because the model really saw it, emits no UI event, clips to 24k chars
    keeping the most recent thinking, and never re-replays reasoning an earlier steer already
    delivered. Swift parity note: VibeCode2's default (`reasoningField: nil`) replayed no
    reasoning at all — this is a deliberate improvement, not a regression.
17. **XcodeMCPBridge: dropped by user decision** (2027-01-02). The Swift bridge loaded Xcode
    MCP servers dynamically and superseded the built-in `xcode_build`/`xcode_project_editor`
    pair when live. The user does not use Xcode MCP servers, so the port keeps the direct pair
    (always offered, VibeCode2-sidecar parity) and never ports the bridge or the
    `.platformGated` availability tier it motivated. This is a product decision, not a parity
    gap — it leaves §11, and `tools.rs`'s note about the missing third availability case
    documents the seam if it is ever wanted back.

18. **Ship-first triage: Wave 13/14 remainder deferred; updates hosted on GitHub
    Releases** (2027-01-02, user accepted recommendation). With v0.1.1 shipped and
    running, each remaining feature was re-tested against "does the user hit the gap
    in daily use?" rather than parity completeness: custom markdown agents (feature 2),
    `putSessionSync` + Rust PDF extraction (feature 3), and the W1 journal evidence
    layer (feature 4) are all graceful-fallback parity polish, not bugs — deferred.
    The PDF gap specifically is closed on the dev machine by `brew install poppler`
    (`pdftotext` present), which beats porting a PDF text extractor. The one item with
    daily value is the updater having somewhere to publish: GitHub Releases
    (`releases/latest/download/latest-mac.json`, flipped atomically by publishing a
    draft release). Endpoint wired in `tauri.conf.json`; publish path is
    `scripts/publish-update.mjs --github-release` (dry-run tested; asset URLs are
    per-release `releases/download/v<version>/…`). Wave 14's dead-path quarantine,
    seam tests, and ACP flake stay open as background work, not release blockers.

19. **Chat mode (`rawMode`): dropped by user decision** (2027-01-02). Swift's
    AgentLoop has a chat mode — empty system prompt, only `web_search` +
    `read_file`, no harness machinery — excluded from the LLM consolidator
    via `!rawMode`. Nothing in AgentCore ever sets it and VibeCode2's
    renderer never exposed a toggle, so the state is unreachable surface in
    the source itself. The port carries no raw-mode concept anywhere; the
    consolidator gate is `dream_llm && dream_enabled`, and building the
    deviations ledger verified the Swift term guards a state that cannot
    occur here. Recorded in `docs/deviations/chat-mode-unported.md`; if chat
    mode is ever wanted, the flag and the gate term land together.

20. **Explicit scratch chats** (2027-01-02, user-requested while testing).
    The store always supported unbound chats — own folder under scratch, no
    project binding — but neither VibeCode2 nor this port exposed a way to
    create one while a project was active: "New chat" follows the active
    project (auto-isolating in worktrees for git projects, entries 3/11),
    which read as a bug when the user wanted a fresh no-folder chat. Added a
    first-class `createScratchSession()` store method (never mints worktrees,
    ignores the active project) with a sidebar button and ⌘K palette entry.
    Addition beyond VibeCode2 parity, not a deviation of ported behavior.

21. **Selection is not activity** (2027-01-02, user-reported). Clicking a chat
    in the sidebar jumped it to the top: the desk checkpoint's change
    detection compared transcript blocks by array *identity*, so the fresh
    (content-identical) array a desk rebuilds on switch counted as a change,
    bumped `updatedAt`, and the recency sort reordered the list. Fixed by
    comparing content (cached serialization) plus priming the cache from the
    stored conversation on switch — selecting a chat can no longer write, let
    alone reorder. Real activity (turns, previews, queue, model/backend) still
    bumps recency. Applies to VibeCode2 parity code; bug, not deviation.

## 13. Remaining work (was: parity roadmap)

**Engine:** LSP backend for `find_symbol` (today: text-index only);
Swift's compact-model `core` schema policy; journal evidence layer (W1); `updatedInput`
re-authorization (T3); checkpoint integrity + capture fail-closed (T13/T14).

**Workspace/UI:** gateway cursor persistence; `run_git` timeouts; folder
attachment picker; final-checkpoint-on-close strategy; export/copy polish.

**Release engineering:** ~~code signing, notarization, updater~~ **done for macOS**
(v0.1.1 Developer-ID signed, notarized, stapled — docs/PACKAGING.md; updater endpoint
wired to GitHub Releases, §12 entry 18); app icon/branding pass;
cross-platform (non-macOS) plan — WKWebView/sandbox-exec/textutil are macOS-only today.

**Qualification:** LM Studio / Unsloth live runs (connection-refused receipts on file);
cross-model matrix; long-context compaction soak; the flaky ACP startup poll.

### Adoption queue (from the OpenCode architecture comparison, 2027-01-02, user-approved direction)

Ordered by value/cost. **Wiring rule for every entry:** an item is not "done" when the
mechanism exists — it is done when its integration test exists and failed before the
change (the standing regression standard), and when the seams below are the ones it
actually touches. No parallel/side path alongside an existing seam.

1. **Drift gate — partially built, finish it.** `npm run protocol:check`
   (`scripts/codegen-protocol.mjs --check`) already covers wire-type drift for
   `src/modules/protocol/generated.ts` + `crates/vibe-protocol/src/generated.rs`.
   Remaining: (a) verify it actually runs in CI, not just locally; (b) extend the
   same `--check` pattern to the other generated/duplicated surfaces (task-tool
   description vs catalog, capability table rows vs code). *Seams:*
   `scripts/codegen-protocol.mjs`, CI workflow, §8. *Cost:* hours.
2. **Skills system** (OpenCode: `SKILL.md` folders, description-based advertisement,
   on-demand loading). *Seams:* discovery (project + home skill dirs, first-seen
   wins — mirror the deferred markdown-agents discovery rules); a `skill` tool
   registered through the existing `ToolAvailability` Core/Deferred assembly in
   `tools.rs` so small models aren't drowned; loaded instructions enter the turn as
   context, **never** as permission grants (§5 invariants hold — a skill is prose,
   not authorization). *Gate:* advertisement-relevance + fail-closed tests.
   *Cost:* a Wave-14-scale feature.
3. **Headless drive** (OpenCode `opencode-drive` equivalent). Honest scope: drive
   the **engine + protocol event stream** headless with synthetic turns and capture
   the transcript/events — not wry pixel capture, which the qualification items
   don't need. *Seams:* vibe-harness engine entry point already event-sourced via
   `vibe_protocol::EventMessage`; ACP flake and compaction soak become harness tests
   driven the same way. *Unblocks:* two Qualification ledger items.
   *Cost:* medium.
4. **`changes_since` revision log** for store→UI sync. *Seams:* vibe-workspace store
   mutation API records touched keys under one flush; Tauri command layer emits
   diffs instead of full refreshes; renderer views keep a revision and re-sync
   everything once their revision falls out of the bounded log. *This* is the
   principled replacement for the `putSessionSync` fallback (§12 entry 18 defers
   the sync path; this supersedes it if built). *Gate:* staleness regression test —
   mutate through one handle, assert a second view receives exactly the touched
   keys. *Cost:* medium.
5. **Markdown agents + permission frontmatter** — deferred (§12 entry 18) but the
   spec should absorb OpenCode's per-agent `permissions:` allow/deny list when
   un-deferred, mapped onto our fail-closed rules: our `resolveCustom` semantics win
   on any conflict (deny adds nothing we don't already fail closed to; allows never
   resurrect write/shell from an empty declaration). *Seams:* `subagents.rs`
   dispatch, future `agents.rs`, §5.
6. **Deviations ledger — done** (2027-01-02). `docs/deviations/*.md`, one file
   per deliberate difference from the Swift/TS sources (15 entries), each
   citing Swift + Rust/TS lines, enforced by the `check:deviations` canary in
   `npm run check` and CI (fails when a citation goes stale). §12 stays the
   narrative record. Building it resolved the consolidator-gate UNKNOWN:
   Swift excludes raw mode (`!rawMode`) from the LLM consolidator and we do
   not — resolved by decision: chat mode is dropped entirely (§12 entry 19,
   `chat-mode-unported.md`).
