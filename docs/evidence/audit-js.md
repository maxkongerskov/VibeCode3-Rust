# JS test-suite truth-audit — tautological tests, coverage gaps, assertion rot

> **Provenance** — audited in worktree `VibeCode3-Rust-audit-js` (branch `port/audit-js`) at commit
> `6773f66` (2026-12-31, clean tree). Baseline re-run for this audit: `npm run test:js` →
> **384 passed / 36 files**, `npm run protocol:check` → current. Per-file counts below are from a
> verbose `vitest run`, not from source grepping. This extends
> [audit-prep.md](./audit-prep.md) §1 rows 31–33 (which found the 2 tautological tests
> `mcp-probe.test.ts` — deleted at `ceed048` when the Rust-path decision was made — and
> `diagnostics.test.ts`, still present) to the full suite.

**Method.** The shipped app is a Tauri webview: every OS capability crosses one Rust command
(`vibe_invoke`, `src-tauri/src/lib.rs:159`) via the hand-written bridge `src/renderer/src/tauri-bridge.ts`.
The renderer imports only seven module families (`protocol`, `instrument`, `transcript`,
`design-system`, `session`, `composer`, `permissions` — verified by import-graph traversal of
`src/renderer`). Two families inside `src/modules` are **never imported by any shipped code**:
`engine-bridge` (self-documented "main-only" in `src/modules/README.md` — but this repo has no JS
main) and `projects` (Node `fs`/`child_process` implementations ported from VibeCode2's Electron
main). Tests importing them exercise parallel implementations the shipped webview cannot even load.
Every file-level claim below was checked by building the full transitive import graph from both the
tests and the renderer, then matching every exported symbol name against the test corpus.

---

## 1. Tautological / dead-path tests — 98 of 384 (25.5%)

These tests stay green even if the shipped Rust path is fully broken, because they run a
Node-only twin the webview never loads. The live Rust path is noted for each.

| Test file | Dead-path tests | Node-only module under test | Live shipped path (Rust) |
|---|---|---|---|
| `tests/models.test.ts` | 31 / 31 | `engine-bridge/models.ts` (858 ln), `model-catalog.ts` — fetch probe, LM Studio v0/v1 + Ollama parsing, context resolution | `src-tauri/src/models.rs` `probe_models` (1,523 ln; `engine:probe`/`workspace:models`). Catalog *data* is single-sourced (Rust `include_str!`s `model-catalog.json` — the one place they did it right); the *parsing logic* is a hand-maintained twin |
| `tests/engine-bridge.test.ts` | 12 / 12 | `engine-bridge/validate.ts` `sanitizeStartInput`/`sanitizeCommand`, `sidecar.ts` `SidecarChannel` (spawns `child_process`), `host.ts` `EngineHost`, `sandbox.ts` Seatbelt profile | `src-tauri/src/engine.rs` `sanitize_start`/`engine_command` (the real validator); Seatbelt fence = `crates/vibe-harness/src/tools.rs` `seatbelt_profile` (**untested in Rust** — audit-prep risk #2) |
| `tests/projects.test.ts` | 24 / 24 | `projects/store.ts`, `worktree.ts`, `validate.ts`, `export.ts` — real scratch git repos via `execFileSync('git')` | `crates/vibe-workspace` `store.rs` (1,320 ln), `project.rs` (1,424 ln), `worktree.rs` (826 ln) — the actual store behind `workspace:*` |
| `tests/plugins.test.ts` | 5 / 5 | `projects/plugins.ts` (fs + symlinks) | `workspace:plugins:list` → `vibe-workspace`; harness `plugin_tools.rs` |
| `tests/docs.test.ts` | 4 / 4 | `projects/docs.ts` (fs) | `workspace:doc:read`/`doc:write` → `vibe-workspace/project.rs` |
| `tests/user-attachments.test.ts` | 5 / 7 | `projects/attachments.ts` `prepareAttachment` (fs/execFile) + `sanitizeCommand` | `workspace:pick-attachments`/`save-attachment`/`dropped-attachment` (3 Rust tests exist in `workspace.rs`) |
| `tests/agents.test.ts` | 2 / 2 | `projects/agents.ts` (fs) | `workspace:agents:list`/`agent:write` → `vibe-workspace/project.rs` |
| `tests/commands.test.ts` | 3 / 12 | `projects/commands.ts` (fs frontmatter) — only the "custom command files" block | `workspace:commands` → `vibe-workspace/project.rs` |
| `tests/mentions.test.ts` | 4 / 11 | `projects/files.ts`, `attachments.ts` `saveImageAttachment` — only the "workspace file index" block | `workspace:files`/`context`/`folder-context`/`save-attachment` |
| `tests/engine-settings.test.ts` | 2 / 19 | `projects/store.ts` persistence — only "engine settings on disk" | `workspace:engine:set` → `vibe-workspace/store.rs` |
| `tests/redaction.test.ts` | 2 / 4 | `projects/export.ts` `renderConversationMarkdown`, `validate.ts` `sanitizeBlockedEntry` | `workspace:session:export` → `vibe-workspace/project.rs` `redact_secrets` (an untested hand-port of `protocol/redact.ts`) |
| `tests/diagnostics.test.ts` | 1 / 1 | `projects/diagnostics.ts` `parseTscOutput` (Node tsc) — the prep-audit's surviving tautology | `vibe-workspace/project.rs` `run_project_diagnostics` — **still untested** (audit-prep row 32's action item remains open) |
| `tests/skills.test.ts` | 1 / 1 | `projects/skills.ts` (fs scaffolding) | `workspace:skill:create` → `vibe-workspace/project.rs` |
| `tests/search.test.ts` | 1 / 1 | `projects/store.ts` + `search.ts` (fs scan) | `workspace:search` → `vibe-workspace` |
| `tests/review-revert.test.ts` | 1 / 1 | `projects/worktree.ts` revert (execFile git) | `workspace:worktree:revert-file` → `vibe-workspace/worktree.rs` |
| **Total** | **98** | | |

Straddles noted honestly: a handful of assertions inside these files do pin *shipped* code —
`validateLocalBackendURL` (protocol, shipped) inside `engine-bridge.test.ts:137-142`, and
`BACKEND_CHOICES` (shipped `session/defaults.ts`) via `models.test.ts:45-47`. That does not change
the verdict: the subject of each file above is the parallel implementation.

Also double-dead, in both directions: `engine-bridge/pool.ts` (`EngineSessionPool`, 177 ln) has
**zero tests in this repo** (its tests "stayed in VibeCode2" per the file header) *and* is
unreachable in the shipped app; the live pool is the Rust `AppState.pool` (`src-tauri/src/engine.rs`,
itself untested — audit-prep row 38). Same for `host.ts`/`sidecar.ts`/`sandbox.ts` outside the 12
engine-bridge tests.

**What is NOT tautological (verified).** The fake-bridge suites — `session.test.ts` (53),
`workspace.test.ts` (23), most of `permissions.test.ts` (20) — implement the hand-written
`DeskBridge`/`WorkspaceBridge` contracts (`session/bridge.ts`, `session/workspace-bridge.ts`) that the
Tauri bridge also implements, and assert the **controller's reaction** to bridge data. Those are
genuine renderer tests. Likewise all `transcript`/`composer`/`modes`/`instrument`/`design-system`/
`permissions`/`protocol`-pure tests exercise shipped modules. The shared protocol math
(`protocol/automations.ts`), the shared model-catalog JSON, and the generated protocol types are
single-sourced and genuinely protected.

**Headline number:** 98/384 tests (25.5%) prove Node twins; 286/384 (74.5%) prove shipped renderer
code. Suite greenness says nothing about the 20+ Rust handlers the twins mirror (5 Rust tests exist
for `workspace.rs`, 0 for the `engine_command` dispatch arms — audit-prep rows 31/53).

---

## 2. Coverage gaps — shipped code no test exercises

### 2.1 The live seam (biggest hole, outside `src/modules`)

- **`src/renderer/src/tauri-bridge.ts` (196 lines) — zero tests.** ~86 hand-written
  `call('workspace:…')` method mappings and 5 event subscriptions. A typo'd method string, a wrong
  arg order, or a missed `null` coercion fails only at runtime in the packaged app. The JS
  fake-bridge tests prove controllers against a *contract*, and the Rust side answers with
  hand-written `json!({...})` values — nothing pins the two together. Spot-checks for this audit
  found them currently in sync (`turnId`/`report`/`checkpoints`/`jobs` reply shapes match
  `DeskCommandResult`), but that is luck plus code review, not a test.

### 2.2 Shipped `src/modules` files with zero direct test exercise

| File | Shipped via | Risk |
|---|---|---|
| `session/defaults.ts` — `probeBackend`, `saveApiKey`, `apiKeyKinds`, `backendChoice`, `defaultBaseURL`, `BACKEND_KEY_HINT` | `SettingsSheet.tsx` (the connection + API-key front door) | **High** — the entire settings probe/key flow is untested at every tier; `engine:probe`/`set-key` also have no src-tauri tests |
| `session/CheckpointsPanel.tsx` | `DeskView.tsx:1077` | Medium — checkpoint restore UX renders against `DeskController` with no test |
| `transcript/CodeBlock.tsx` | transcript views (SSR-tested siblings `DiffBlock`/`markdown` are covered; CodeBlock is not) | Medium — core code/diff rendering |
| `session/bridge.ts` `windowBridge` + `session/workspace-bridge.ts` `windowWorkspace` | every renderer entry point | Medium — the "no backend present → honest null" degrade paths are exactly what tests fake out |
| `transcript/gallery.tsx` (`Gallery`), `instrument/stage.tsx` (`InstrumentStage`) | `App.tsx` | Low — display stages |
| `composer/JobsButton.tsx` | exported from the shipped barrel but **imported by nothing** | Low — dead exported component; remove or cover |
| `session/automations.ts` `loadAutomations`/`saveAutomations` (deprecated localStorage shims) | nothing in production (`workspace:automations:*` is the live path) | Low — delete with the deprecation |

### 2.3 Shipped exported symbols no test ever names (partial-file gaps)

Grouped by file, with the ones that matter most first:

- `session/controller.ts`: `initialDeskState`, `deskEngineStateFrom`, `modelLabel` (only reached
  indirectly inside DeskController flows — acceptable, but never asserted directly).
- `session/workspace.ts`: `backendChoiceLabel`, `applyFontScale`, `createWorkspaceModeStorage`,
  `UNBOUND_PROJECT_ID`.
- `protocol/engine.ts`: `isCloudBackendKind`/`isLocalBackendHost` (used by `Sidebar.tsx` and
  `defaults.ts` — the cloud/local gating shown in the UI), `validateBackendURL` (only pinned through
  the dead-path `engine-bridge` alias), plus the label tables.
- `permissions/shell.ts`: `splitSegments`, `tokenize`, `peelWrappers`, `suggestedAllowPrefix` — the
  tokenizer internals behind the tested `commandPrefix`/`isDangerousCommand`. Indirectly covered at
  best; the **Rust authority they mirror** (`vibe-harness/permissions.rs`) is the real decision-maker.
- `transcript/format.ts`: `formatSeconds`, `formatClock`, `summarizeToolArgs`, `prettyArguments`.
- `transcript/file-changes.ts`: `deriveAllTurnFileChanges`, `deriveFileChanges` (only
  `deriveTurnFileChanges` is tested — the review-sheet file list path is unpinned).
- `transcript/chat-scroll.ts`: `findTurnElement` (live scroll anchoring), `STICK_THRESHOLD_PX`.
- `transcript/plan.ts` `PLAN_TOOLS`; `transcript/markdown.tsx` `parseInline`.
- `instrument`: `applyInstrumentEvents`, `phaseWord`, `activeToolDetail`, `contextMessageCount`,
  `StreamDots` (`InstrumentStage`).
- `modes`: `isPermissionMode`, `migratePermission`, `modesProjectFromKey`, `PRIMARY_PERMISSION_OPTIONS`.
- `composer`: `shortWorktreeBranch` — used by the shipped `WorkspaceShell.tsx` worktree banner.
- `session/engine-edit.ts`: `isServerName`, `computerUseAppName`, `MAX_COMPUTER_USE_APPS`.
- `session/settings-search.ts`: label tables, `isAdvancedSettingsGroup` (the tested
  `searchSettings`/`visibleSettingsGroups` sit on top of untested index data).
- `protocol/attachments.ts`: `MAX_ATTACHMENTS`, `MAX_ATTACHMENT_IMAGES`, `MAX_USER_ATTACHMENTS`,
  `MAX_CLIPBOARD_BYTES` — the limits are only ever asserted through the dead-path attachment tests.
- `protocol/automations.ts`: `sanitizeAutomationRun` (the `sanitizeAutomations` wrapper is tested;
  the run-record sanitizer is not).

---

## 3. Assertion-rot findings

### 3.1 The tested JS validator has drifted from the live Rust validator — 4 confirmed contradictions

`engine-bridge/validate.ts` is a full twin of the live validation in `src-tauri/src/engine.rs`, and
the tests pin the **JS** side of policies the **Rust** side no longer implements:

1. **Key-smuggling policy.** `engine-bridge.test.ts:145-150` asserts a start payload carrying
   `backend.apiKey` is **refused outright** ("only main may attach one"). The live
   `sanitize_start` (`engine.rs:104-106`) **strips** the key and starts anyway. The security
   invariant (renderer keys never reach the engine) holds in both, but the shipped behavior is not
   the tested behavior.
2. **`turn.resume` grammar.** The test (lines 213-216) demands a UUID-shaped `turnId` **and** a
   `chatKey`. Live `engine.rs:570-575` accepts any string — or none — and defaults `chatKey` to
   `"default"` (`engine.rs:337-342`). Production never trips this (DeskController always sends a
   journal UUID), but the test documents a gate that is not on duty.
3. **Empty `question.answer`.** Test line 248 rejects `answer: ''`; live `engine.rs:472-479`
   forwards the empty string to the session.
4. **Input caps.** The JS validator enforces images ≤ 4 × 4,000 chars (test 163-166), message text
   ≤ 200k, `displayText` ≤ 20k, `history` ≤ 25M (test 123-135), `context.compact` focus ≤ 4,000
   (test 250), and rich model-spec constraints (test 104-118). The live `engine_command`/`sanitize_start`
   enforce **none** of these (`engine.rs:385-397, 525-526, 94-121`). The suite proves a stricter
   gatekeeper than the one shipping — silently.

None of these can fail while both suites stay green: the JS tests test the JS copy, the Rust tests
(which exist for other arms) test the Rust copy, and nothing cross-checks the two.

### 3.2 Hand-synced duplicates with no generator

- `MAX_USER_ATTACHMENTS = 4` lives in `protocol/attachments.ts:10` **and**
  `src-tauri/src/workspace.rs:53` — kept in step by a comment ("TS protocol MAX_USER_ATTACHMENTS"),
  not by codegen. Positive counter-example worth copying: `model-catalog.json` is shared via Rust
  `include_str!`, and the whole protocol layer is generated from one JSON (see 3.4).
- `redactSecrets` (protocol/redact.ts) ↔ `redact_secrets` (`vibe-workspace/project.rs:885`) — the
  live export-boundary redactor is an untested manual port; the tested one is the dead-path twin.
- The hand-written enum sets in `validate.ts` (PERMISSIONS, EFFORTS, DECISIONS, …) match
  `protocol.json` enums today (all 15 verified) — but they are hand-copied, and the generated
  `PROTOCOL_SCHEMA` they could be derived from is sitting unused one file away.

### 3.3 The suite's own headers are the most rotten assertions

Six test files cite architecture that does not exist in this repo, telling the reader a real
backend is being proven when it is not:

- `session.test.ts:4` — "the real sidecar is exercised in `engine-bridge.test.ts`". False here:
  that file spawns `/nonexistent/vibecode2-headless` and a bare `node -e` process; there is no
  sidecar binary in this repo.
- `workspace.test.ts:4-5` — "The real IPC + store + git are exercised in `projects.test.ts`". False
  here: that is the Node twin; the real store/git is Rust (`vibe-workspace`).
- `permissions.test.ts:4-5` and `engine-settings.test.ts:3-4` — cite `sidecar-roundtrip.test.ts`,
  **which does not exist in this repo**.
- `models.test.ts:1-2` — "main-side engine-bridge": there is no JS main; and its sync test
  ("keeps the renderer copy in step with main's BACKENDS table", line 45) pins two JS tables
  (`BACKEND_CHOICES` ↔ `BACKENDS`) while the live Rust side has no equivalent table to drift from.
- `engine-bridge.test.ts:1-5` / `vitest.config.mts:4-6` — the only honest ones: they say outright
  that sidecar-driving tests "stay in VibeCode2". The config comment is correct; the per-file
  headers that point readers at phantom proofs are the rot.

### 3.4 The protocol-drift question — answer: clean

- `npm run protocol:check` passes; `protocol.test.ts:44-51` independently re-verifies the embedded
  `PROTOCOL_SCHEMA` equals `protocol/v0/protocol.json` field-for-field.
- Both generated layers (`src/modules/protocol/generated.ts` and
  `crates/vibe-protocol/src/generated.rs`) come from that one JSON via
  `scripts/codegen-protocol.mjs` — one schema, two languages, zero hand-edited duplicates (checked:
  the codegen writes both, and the banner forbids hand edits).
- No test depends on an old protocol shape. The fake-bridge reply shapes (`turnId`, `report`,
  `checkpoints`, `jobs`) match what the Rust dispatcher actually returns (verified against
  `engine.rs:398, 500, 533-534, 556-558`).
- **The drift that does exist lives one layer down**, in the hand-written JS↔Rust twins catalogued
  in 3.1/3.2 — precisely where `protocol:check` has no reach. That is the gap to close.

---

## 4. Verdict

- **Tautological/dead-path tests: 98 of 384 (25.5%)** — concentrated in `models` (31),
  `engine-bridge` (12) and `projects` (24+). Each mirrors a live Rust path noted in §1.
- **Coverage gaps: 7 shipped files with zero direct exercise** (§2.2) plus the untested 196-line
  Tauri bridge seam (§2.1) and ~40 shipped exported symbols no test names (§2.3).
- **Biggest truth-risk:** the 43-test `engine-bridge`/`models` cluster — a complete Node twin of the
  engine surface, tested as if it were the product, whose assertions **already contradict the
  shipped Rust path** on four security-relevant policies (§3.1), while the real validator's
  neighboring boundaries (Seatbelt fence, engine dispatch arms, shell-eviction pool) are exactly
  the ones audit-prep flagged untested. Green here is actively misleading: it certifies input
  sanitization, URL allow-listing and sandbox profiling that the running app performs elsewhere,
  under different rules.
- **Overall:** the renderer core is honestly tested — 286 genuine tests over the modules the app
  actually ships, good single-sourcing discipline in the protocol and model-catalog layers, and no
  stale protocol shapes anywhere. But one quarter of the suite is a VibeCode2 museum whose plaques
  (the file headers) still point at proofs that live in another repo, and whose exhibits (the
  sanitizers) have quietly diverged from the production they claim to describe. **Recommended
  disposition:** port the four live-behavior contradictions into Rust tests of `sanitize_start`/
  `engine_command` (they are currently documented only by a dead twin), add one Rust test per
  duplicated-constant pair or generate them, delete or explicitly quarantine the Node twins
  (`@modules/projects`, `@modules/engine-bridge`) with headers that say "reference implementation —
  not the shipped path", and fix the six stale file headers. Until then, read `npm run test:js`
  as "renderer modules: proven · engine/workspace bridge surface: proven only against fakes".
