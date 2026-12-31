# VibeCode3-Rust — Architecture (modular monolith)

Status: **initial port foundation, working vertical slice, parity incomplete**. This document is
the authority for module boundaries and invariants while the port is built.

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
  ├─ lib.rs        window/bootstrap, one `vibe_invoke` dispatcher
  ├─ state.rs      AppState: WorkspaceStore + EnginePool + reqwest Client
  ├─ engine.rs     engine pool, session lifecycle, protocol event emission
  ├─ workspace.rs  workspace/store/worktree/project IPC
  ├─ models.rs     /v1/models probe + local model catalog enrichment
  └─ updater.rs    tauri-plugin-updater: check/install commands + status views
        │
        ├─ crates/vibe-harness   (pure Rust; no Tauri dependency)
        │    engine.rs        HarnessSession, turn loop, events, policy gate
        │    backend.rs       URL policy, OpenAI-compatible streaming client
        │    tools.rs         built-ins + permission kinds + availability tiers + plan state
        │    codeindex.rs     SymbolIndex text scan + find_symbol (CodeNav text backend)
        │    cron.rs          cron suite over <store>/scheduledTasks (one JSON per task)
        │    planmode.rs      enter/exit_plan_mode + host plan-approval reviewer
        │    permissions.rs   modes, rules, confinement, risk heuristics
        │    interaction.rs   approvals/questions/patch review oneshot desk
        │    checkpoints.rs   per-turn file snapshots + restore
        │    skills.rs        discovery, frontmatter, index, load_skill, packed cua-driver skill
        │    cua.rs           cua-driver MCP policy gate: per-app allow/deny, audit JSONL,
        │    │               repeat-failure guard, SecretRedactor (CuaProxy port)
        │    mcp.rs          MCP stdio/HTTP/SSE clients + pool; cua gate hook on tools/call
        │    mcp_oauth.rs    MCP OAuth (PKCE, token store) + cross-turn session pool holder
        │    prompt.rs        harness rules, profile, workspace/memory/rules
        │    conversation.rs  portable ChatMessage JSON codec
        ├─ crates/vibe-workspace  (store + git worktree + project helpers)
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
| `engine:exit` | `{ chatKey, code, signal, reason }` (only for idle-session eviction in this build) |
| `updater:progress` | `{ downloadedBytes, contentLength }` while an update download streams |
| `workspace:automation:due` | `{ automation, runId, sessionId }` (run-now; scheduler tick not ported) |

The renderer event subscriptions mirror the old preload (`onEvent`, `onExit`, etc.) and return
unsubscribe functions.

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
crosses the per-window trigger before a request.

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
are first-class tools; `jobs.list` / `jobs.kill` are session IPC.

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

## 5. Safety & permission invariants

- **Plan** is read-only: mutations and non-inspection shell commands are denied at dispatch.
- **Ask** asks before every tool except `ask_user`; file changes additionally go through the
  patch-review sheet (`patch.requested`/`patch.decision`) before writing.
- **Approve** runs routine tools; risky heuristics (credentials/secrets, privilege escalation,
  destructive commands, delete, external tools) ask first.
- **Auto** does not ask while the OS sandbox is on; risky actions ask when it is off.
- **Full** explicitly bypasses asks; no workspace write fence. Still honors explicit deny rules.
- Explicit deny rules apply in every mode; explicit ask rules apply except Full.
- Mutating tools are confined to the open worktree/workspace (unless Full). Reads may use the
  main checkout when the session runs in a linked worktree (read-only audit guidance).
- `run_shell` on macOS with sandbox on wraps `/bin/zsh -c` in `/usr/bin/sandbox-exec` with a
  write fence limited to workspace/store/temp and a read-deny for untrusted config names; missing
  `sandbox-exec` fails closed. Output reports real `[seatbelt: session|off]` and `[exit N]` plus
  `shellExitCode`; timeout/cancel kill the child.
- API keys never enter renderer snapshots; cloud revocation is checked on probe, start, model
  switch and inference commands against the active chat's backend kind.
- Tools that are not ported are absent from the tool catalog and capabilities report. Settings
  updates containing hooks policy fail with an explicit error instead of being stored
  while inert. Browser and computer-use settings are the real, enforced exceptions:
  browser is validated and stored like the Swift sidecar (host allow-list, max 60,
  normalized), with the four `browser_*` tools catalogued and offered only while the
  project's browsing switch is on. The harness itself still ships no webview host — the
  `BrowserDriver` seam fails every call closed with the explicit no-driver error until one
  is injected — and the Tauri shell now injects one: `src-tauri/src/browser.rs`'s
  `WryBrowserDriver`, the wry/WKWebView port of the sidecar's `SessionBrowserDriver` +
  `WebBox` (hidden per-chat `WebviewWindow`, the Swift's exact snapshot/click/type JS, the
  navigation allow-list gate on every wry navigation, per-mutation approval rows through
  the session's interaction desk with `permissionRequestAlreadyEvaluated`, and the
  generation/element-signature TOCTOU revalidation). Subresource fencing (WebKit content
  rule lists) and navigation-failure events have no wry API and are documented as
  unported in the module docs. Nothing fakes a navigation, snapshot or mutation result.
  `computerUse` is accepted and enforced (see below).
- **Computer use (cua_driver MCP server)**: the Swift sidecar wrapped the `cua_driver` stdio
  server in a re-exec'd policy proxy (`CuaProxy --cua-proxy`); the harness runs the same
  interception in-process on the pool's `tools/call` path (`cua.rs` + `mcp.rs`). Every
  `cua_driver__apps`/`__computer`/`__browser` (and unknown cua tool) call is checked against
  the session's `computerUse` settings — `defaultAppAccess` plus first-match per-app rules on
  normalized name variants — and allowed calls are forwarded with the Codex-style
  `_meta` confirmation metadata. Local denials surface as tool errors quoting the reason and
  the Settings path. Every decision appends a redacted JSONL record to
  `<store>/engine/cua-audit.jsonl` (sorted keys: app/decision/reason/timestamp/tool; the
  proxy start record is `tool:"_proxy", decision:"start"`). An immediate identical retry of
  a failed call is refused with the last error. PID selection fails closed (no AppKit
  bridge in-process) with the Swift's own "could not identify the running app" deny; a
  `cua_driver` server is never left unenforced — a missing policy config reproduces the
  Swift's missing-env default (allow, no rules, audit off). Sessions with an enabled
  `cua_driver` server also discover the packed `cua-driver` skill (project skills of the
  same name win; a user-home legacy copy is pre-empted) and get the harness prompt's
  "use ONLY the `cua_driver__*` tools" line.
- **Tool availability tiers** (AgentCore `ToolAvailability`): every builtin ships in the tool
  schemas except *deferred* tools, which stay hidden until the model finds them via
  `tool_search`. A successful search merges the revealed names onto the session's unlock set
  (Swift `Conversation.unlockedDeferredTools`) — later iterations and turns in that session
  include the schemas; other sessions never see the unlock. `revise_plan` is the deferred
  builtin today (AgentCore parity). `find_symbol` answers from the ported CodeIndex
  (`codeindex.rs`, a substring scan — the harness has no language server, so results always
  carry `backend: text-index` plus the honesty line).

## 6. Workspace store and worktrees

The store keeps VibeCode2's file names and JSON shapes (`projects.json`, `sessions.json`,
`modes.json`, `settings.json`, `permissions.json`, `engine.json`, `blocked.json`,
`automations.json`, `api-keys.json`, `conversations/`, `browse/`, `worktrees/`). Reads sanitize
and degrade safely; writes are atomic temp+rename. The Rust sanitizers mirror the TS validation
surface (ids, absolute paths, enum values, API key stripping, engine history length/format).

Worktrees are created under `<store>/worktrees/<projectId>/<sessionId>` on branch
`vibecode2/<session>` (kept for git history/record compatibility). Git commands are argv-only
(no shell interpolation) with terminal prompts disabled. Reviews use a disposable index copy and
exclude top-level `.vibecoder` metadata from status/review/merge. Creation links ignored
dependency directories (`node_modules`, `.venv`, `venv`) from the main checkout and appends them to
the worktree's local `info/exclude` so symlinks never pollute diffs.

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

## 8. Protocol schema & codegen

Single source: `protocol/v0/protocol.json` (copied from VibeCode2, kept identical so the
renderer's TypeScript protocol module and Rust types cannot drift). `npm run protocol:gen` writes
`src/modules/protocol/generated.ts` and `crates/vibe-protocol/src/generated.rs`.
`npm run protocol:check` fails on drift.

## 9. Truth loop, verification and constraints

- No claims without receipts: tests use isolated temp stores/worktrees and a real loopback mock
  provider; the bundle verifier asserts absence of sidecar/Swift artifacts and `libswift` linkage.
- Real packaged artifact evidence: `docs/evidence/tauri-rust-vertical-slice.png` (live tool turn)
  and `docs/evidence/tauri-rust-restored-chat.png` (relaunch restore) captured from
  `target/release/bundle/macos/VibeCode3.app` (not a fixture route).
- Keep VibeCode2 and its live store untouched while iterating here; default app store is separate.
- No arbitrary dollar/iteration/retry caps: turns run until the model stops, the user cancels, or
  a real transport/backend failure surfaces. Repeated identical failing tool calls are refused
  with an explanation (a loop guard, not a budget cap). Context fitting trims only the request
  copy at user boundaries; it never rewrites persisted history.

## 10. Parity roadmap (next phases)

**P1 — Engine parity (highest priority)**
1. ~~Anthropic/Gemini/Responses transports; thinking/effort~~ done.
2. ~~Manual compaction + safe-point resume/turn journal recovery~~ done
   (remaining: full interruption matrix qualification).
3. ~~Hooks dispatch~~ done; ~~MCP stdio/HTTP/SSE~~ done (OAuth tasks remain);
   ~~edit cascade~~ done; ~~execute_code/project_diagnostics/git tools~~ done;
   ~~memory backend + memory/memory_search/memory_get tools + extractive dream~~ done
   (LLM consolidator remains).
4. ~~Browser tools + browsing policy~~ done; ~~the WKWebView host driver~~ done — the
   Tauri shell's `WryBrowserDriver` (`src-tauri/src/browser.rs`) is injected through the
   `BrowserDriver` seam while the project's browsing switch is on (harness-side calls
   still fail closed when no host is installed);
   ~~Computer-use policy (cua_driver MCP gate: per-app allow/deny, audit, packed skill,
   prompt flag)~~ done; subagents/task;
   ~~tool allowlist gating after `load_skill`~~ done.
5. ~~Code intelligence: `find_symbol` (CodeIndex text scan) + `tool_search` with the
   core/deferred availability tier and session-scoped unlock~~ done (an LSP backend for
   find_symbol and the sidecar's compact-model `core` schema policy remain unported).
6. Hunk ledger/diff cards; remaining read-before-edit edge cases; large output budgets.
7. MCP OAuth coordinator; cross-turn session-shared pools; provider compatibility
   overrides; prompt-cache keys; list-models enrichment parity.

**P2 — Workspace/UI parity**
1. Remote control gateways; automation due scheduler tick; MCP task IPC/events.
2. Synchronous final checkpoint strategy on window close; folder attachment picker; document text
   extraction adapter (PDF/doc) for pasted/dropped files; export/copy parity polish.
3. Port JS unit/smoke suites into this repo or a shared test package; add real-app smoke automation.
4. ~~Signing/notarization/updater~~ scaffolded on `port/packaging` (Developer ID signing, minisign-verified updater, DMG polish, update manifest publishing — see [PACKAGING.md](./PACKAGING.md)); remaining: notarization credentials in CI, update hosting decision, app icon/branding pass, cross-platform sandbox plan.

**P3 — Qualification**
1. Cross-model live local runs, long-context compaction, interruption/recovery matrix.
2. Parity scorecards against VibeCode2 and OpenCode/Claude Code harness behaviours.
3. Real app screenshots/receipts for every claimed capability before marking it verified.
