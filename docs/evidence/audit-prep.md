# Truth-audit preparation — claims inventory, evidence map, gap flags

> **Receipt provenance** — captured at commit `cf694879897713c8b764ca0a88eef86fa445d98f`
> (2026-12-31, clean tree) · tests at that revision: **437 passing** (`cargo test --workspace`, §0) ·
> built-in tools at that revision: **50** · packaged binary sha256:
> `91028e4c237606abaa0c43bd45fb7197e3ccdce12a2d943b10d33a0af1fa1065`.
> **Status:** baseline prep doc. Its P0 findings were actioned in `54ab971` (README truth-up); the
> vertical-slice artifacts it flagged STALE (18-tool wire schema) are re-captured at HEAD `3909988`
> as `vertical-slice-v2.png`, `vertical-slice-requests-v2.json` and `restore-v2.png` — see
> [INDEX.md](./INDEX.md). Numbers below describe revision `cf69487`, not HEAD (52-tool catalog,
> 513 tests at `3909988`).

**Date:** 2026-12-31 · **Repo:** VibeCode3-Rust worktree `VibeCode3-Rust-audit-prep` ·
**Branch:** `port/audit-prep` · **Baseline commit:** `cf694879897713c8b764ca0a88eef86fa445d98f`
(clean tree) · macOS 27.3.

This is the prep pass before the Astra-style truth audit. It inventories every capability
claim in `README.md` and `docs/ARCHITECTURE.md`, maps each to its code and tests, and
flags the gaps the audit would find. Evidence quality labels:

| Label | Meaning |
|---|---|
| **PROVEN** | A test (or fresh receipt) exercises the claimed behavior at the tier that matters |
| **WEAK** | Tests exist but only cover adjacent/narrower behavior than the claim |
| **UNTESTED PATH** | Code exists and works by inspection, but no test drives it |
| **UNPROVEN** | Claimed (safety-relevant) behavior with no test at all |
| **TAUTOLOGICAL** | A green test that would stay green even if the shipped product path were broken |
| **STALE** | The doc claim no longer matches the artifact (either direction) |
| **ACCURATE** | "Not yet ported" claim verified: genuinely explicit error/absent behavior |

## 0. Receipts re-verified fresh on this tree (2026-12-31)

| Receipt (README claim) | Claimed | Actual (this pass) | Verdict |
|---|---|---|---|
| `cargo test --workspace` | 367 passing (305 harness unit + 19 integration + 12 workspace + 31 src-tauri) | **437 passing, 0 failed** (363 harness unit + 21 integration (14 session, 5 subagents, 2 cua) + 12 workspace + 41 src-tauri) plus the `browser_webview` custom-main smoke: **PASS** (real WKWebView, real network) | **STALE** (understates by 70) |
| `npm run test:js` | 385 passing in 37 files | **385 passed (37 files)** | ACCURATE |
| `npm run typecheck` | clean | clean | ACCURATE |
| `npm run protocol:check` | no drift | "protocol generated files are current" | ACCURATE |
| `cargo tauri build` + `npm run verify` | PASS, native bundle, no sidecar/Swift/libswift | Build OK (`VibeCode3.app` + DMG); verify **PASS**; binary sha256 `91028e4c237606abaa0c43bd45fb7197e3ccdce12a2d943b10d33a0af1fa1065` | ACCURATE (fresh receipt) |
| Evidence files (`tauri-rust-vertical-slice.png`, `tauri-rust-restored-chat.png`, `vertical-slice-requests.json`) | present | present — but the request summary shows an **18-tool schema**, i.e. the slice predates the fetcher/browser/cron/plan-mode commits | **STALE ARTIFACT** |

The Rust receipt is understated because the README was not refreshed after the
`port/fetchers` and `port/browser-driver` merges. Understatement is still a receipt lie:
an audit recomputes totals, and the claims doc must match the artifact.

## 1. Claims inventory — "What works today" + ARCHITECTURE invariants

| # | Claim (source) | Code | Test(s) | Quality | Action needed |
|---|---|---|---|---|---|
| 1 | Tauri app boots with full assistant-first UI (README) | `src/renderer`, `src-tauri/src/lib.rs` | 385 JS module tests; fresh `cargo tauri build` + bundle verify; packaged-app screenshots | PROVEN (receipt-based; no automated packaged-app boot smoke) | Optional: scripted `open VibeCode3.app` smoke |
| 2 | Real vertical slice: probe → stream → `write_file` → saved history (README) | `src-tauri/src/engine.rs`, harness loop | `docs/evidence/tauri-rust-vertical-slice.png` + `vertical-slice-requests.json` | PROVEN (receipt) — **artifact is stale** (18-tool schema) | Re-capture receipts against the current build |
| 3 | Streaming SSE loop with tool execution (README/ARCH §4) | `backend.rs`, `engine.rs` | `session.rs::streams_text_and_executes_tools_with_checkpoint_and_history` over a real TCP SSE mock | PROVEN | — |
| 4 | Non-streaming JSON fallback (README/ARCH §4) | `backend.rs:639,826` (`parse_non_streaming_response`) | none found | **UNTESTED PATH** | Add a test where `/chat/completions` answers non-SSE and the loop still completes |
| 5 | Tool-call delta assembly (README) | `backend.rs` SSE parser | integration: tool round-trip turns | PROVEN | — |
| 6 | Reasoning deltas + aliases (README/ARCH) | `backend.rs`, `thinking.rs` (2 tests) | only exercised indirectly via integration mocks | WEAK | Unit-test the reasoning-alias SSE chunk shapes |
| 7 | Usage accounting (`usage` event) (README/ARCH) | `engine.rs` (1 emit site) | none direct | WEAK | Assert `EventMessage::Usage` in one integration turn |
| 8 | History trimming at user boundaries, persisted history untouched (README/ARCH §9) | `engine.rs`, `compaction.rs` | `budget_trimmer_cuts_only_at_user_boundaries` | PROVEN | — |
| 9 | Cancellation, fail-closed (README/ARCH §4) | `engine.rs`, `interaction.rs` | `ask_mode_waits_for_approval_and_can_cancel_fail_closed`; browser smoke deny step | PROVEN | — |
| 10 | Aider-style edit cascade incl. `replace_all`, `partial_ok`, byte-identical failure diagnostics (README) | `editblock.rs` | 44 unit tests + `edit_file_tool_end_to_end_write_strict_failure_and_creation` | PROVEN | — |
| 11 | Hook dispatcher: 5 events, matchers, 5s timeout fail-open, deny/ask + `updatedInput`, `deny_tools.txt` (README) | `hooks.rs` | 29 tests incl. `hook_past_timeout_is_killed_and_fails_open`, `pre_tool_updated_input_and_ask_merge`, `deny_tools_txt_*` | PROVEN | — |
| 12 | MCP stdio + Streamable HTTP + legacy SSE, pool sharing, 64 KiB budget, timeouts, server validation (README) | `mcp.rs`, `output_budget.rs` | 27 `mcp.rs` + 3 `output_budget.rs` + `mcp_pool_is_shared_across_turns_via_session_holder` | PROVEN | — |
| 13 | **"30 built-in tools"** (README) | `tools.rs::tool_catalog()` — **50 entries** | per-family tests below | **STALE** | Update count; state tier/browsing gating (50 catalog; `revise_plan` deferred; `browser_*` only with browsing on) |
| 14 | `task` subagents: explore/plan/general-purpose, foreground + background (README) | `subagents.rs` | 7 unit + 5 integration (`foreground_task_round_trips…`, `background_task_returns_task_id_immediately…`) | PROVEN | — |
| 15 | `memory`/`memory_search`/`memory_get` hybrid recall (README) | `memory.rs` | 38 tests | PROVEN | — |
| 16 | Permission modes plan/ask/approve/auto/full + legacy (README/ARCH §5) | `permissions.rs` | 6 tests + integration (`plan_denies_mutations_but_allows_inspection`, `approve_asks_for_risky_actions…`) | PROVEN | — |
| 17 | Deny/ask rules honored per mode (ARCH §5) | `permissions.rs`, `engine.rs` | mode tests only; no direct deny-rule-across-modes test | WEAK | Add rule tests (deny in every mode; ask suppressed only in Full) |
| 18 | Workspace write confinement (README/ARCH §5) | `permissions.rs`, tools | `write_outside_workspace_is_denied_even_when_approved` | PROVEN | — |
| 19 | Ask-mode patch-review sheet (`patch.requested`/`patch.decision`) (README/ARCH §5) | `interaction.rs::review_patch` (emits), `tools.rs::maybe_review_patch` | `diff_preview_reports_changed_lines` only — no test drives the patch decision flow | WEAK | Integration test: Ask-mode file mutation raises `patch.requested`, accept/reject both proven |
| 20 | Always/Never approval grants (README) | `engine.rs` `DecisionGrant`/`canonical_grants` | none found | **UNTESTED PATH** | Unit test: Always → next identical call auto-approved, Never → auto-denied |
| 21 | macOS Seatbelt write fence for `run_shell` when sandboxed (README/ARCH §5) | `tools.rs:1881` `seatbelt_profile`, sandbox-exec wrapper | **none** — every test asserts `[seatbelt: off]`; all integration runs use `sandbox: false` | **UNPROVEN** (security boundary) | See risk #2 — needs a sandboxed integration test |
| 22 | Repeated-failure guard (README/ARCH §4/§9) | `engine.rs:1672-1915` | none found | **UNTESTED PATH** | Test the identical-failing-call refusal message |
| 23 | Checkpoint capture + restore incl. deletions (README/ARCH §7) | `checkpoints.rs` | `captures_and_restores_files_including_deletions`, `restore_checkpoint_tool_restores_latest_and_reports_swift_lines`, integration turn test | PROVEN | — |
| 24 | Checkpoint **list with current diff data** (README) | `checkpoints.rs:286` | none for the diff payload | **UNTESTED PATH** | Assert `checkpoint.list` rows carry real diff data |
| 25 | Optional conversation **rewind event** (`session.rewound`) (README/ARCH §7) | `engine.rs:1162-1196`, `src-tauri/src/engine.rs:539` | only `restore_checkpoint(None, false)` asserted; JS side only sanitizes `rewind: true` | **UNTESTED PATH** | Test rewind=true emits `session.rewound` with the restored history |
| 26 | Workspace store round-trips + sanitizers (README/ARCH §6) | `vibe-workspace/src/store.rs` | `store_round_trips_projects_sessions_and_conversations`, `settings_default_and_cloud_keys_never_enter_snapshot` | PROVEN | — |
| 27 | Attachment picking + doc/rtf/html extraction (README) | `project.rs`, `src-tauri/src/workspace.rs` | 4 `project.rs` + 3 `picked_attachments_*` | PROVEN | — |
| 28 | Git worktrees + ignored-dependency linking + review/revert/discard (README/ARCH §6) | `worktree.rs` | `worktree_is_prepared_with_linked_ignored_dependencies`, `review_revert_and_discard_never_commit_engine_metadata` | PROVEN | — |
| 29 | Automations storage + due semantics (README/ARCH §3) | `automations.rs`, `src-tauri/src/workspace.rs:454` | 4 `automations.rs` tests; `workspace:automation:due` emitted only from run-now (tick not ported — matches docs) | PROVEN | — |
| 30 | MCP OAuth IPC: discovery/registration/token store (README "ported already") | `mcp_oauth.rs`, `src-tauri/src/workspace.rs` | 21 `mcp_oauth.rs` + 6 `oauth_*` shell tests | PROVEN | — |
| 31 | Workspace search / export / docs / files / commands / agents / plugins IPC (README) | `src-tauri/src/workspace.rs` handlers | JS module tests run against **fake bridges**; the Rust handlers have no tests | **UNTESTED PATH** | Rust-side tests for at least export, search, docs, commands |
| 32 | TypeScript diagnostics (README) | **live path:** `vibe-workspace/src/project.rs:711 run_project_diagnostics` (no test). Green JS test covers `parseTscOutput` in `src/modules/projects/diagnostics.ts` — a Node `child_process` module the shipped webview never runs | `tests/diagnostics.test.ts` | **TAUTOLOGICAL** | Test the Rust path; label the JS parser test as node-only contract |
| 33 | Settings → MCP server probe (UI) | live path: `workspace:mcp:probe` → explicit stub "MCP servers are not yet available in the Rust harness port." (`src-tauri/src/workspace.rs:1453`). Green JS test `mcp-probe.test.ts` spawns a real stdio server via `probeMcpServer` — a Node module **unreachable in the app** (renderer only calls the stubbed bridge) | `tests/mcp-probe.test.ts` | **TAUTOLOGICAL** | Either implement the Rust probe or mark the JS test node-only; document the stub in the README omissions |
| 34 | Worktree workspace truth: prompt paths, read-only main-checkout reads, confined writes (README) | `prompt.rs`, `engine.rs` | `worktree_session_gets_main_checkout_context_and_read_only_audit_access` | PROVEN | — |
| 35 | Skills: discovery roots, progressive index, `load_skill`, project-wins (README/ARCH §5) | `skills.rs`, `skillgate.rs` | 9 + 7 tests + `skill_gate_*` dispatch tests + packed-cua-skill tests | PROVEN | — |
| 36 | Model-invocation toggles persist in `SKILL.md` (README/ARCH §7) | `skills.rs:693 set_model_invocable` + `engine.rs:733` | none found | **UNTESTED PATH** | Test that a settings toggle rewrites `disable-model-invocation` and survives re-discovery |
| 37 | Local-first policy: cloud opt-in, fail-closed probe/engine, URL validation (README/ARCH §5) | `backend.rs`, `src-tauri/src/models.rs`, `remote.rs` | `validates_local_and_cloud_endpoints`, `status_redacts_tokens_and_fails_closed_by_default`, `gateways_and_server_stay_off_until_explicitly_enabled`, models enrichment tests | PROVEN | — |
| 38 | Engine pool: max 6 sessions, LRU idle eviction, busy never evicted (ARCH §4) | `src-tauri/src/engine.rs` | none (shell-level pool untested) | **UNTESTED PATH** | Shell test for eviction/`engine:exit` on idle eviction |
| 39 | Turn journal + safe-point resume + dead-pid reconcile (ARCH §4) | `journal.rs` | `safe_point_resumes_after_dead_process_reconcile`, `effects_after_safe_point_and_finished_turns_are_not_resumable`, `interrupted_turn_resumes_from_safe_point_without_replaying_user_message`, `non_sandboxed_session_never_offers_recovery` | PROVEN | — |
| 40 | Background jobs: shell + subagents, snapshots, wake events, task tools (ARCH §4) | `jobs.rs`, `jobhistory.rs` | `background_shell_job_reports_completion_and_task_tools_round_trip` + 5 unit | PROVEN | — |
| 41 | Proactive compaction when estimate crosses trigger (ARCH §4) | `engine.rs:1684` | manual compaction tested (`manual_compaction_summarizes_older_history_and_preserves_boundary`); the auto-trigger path is not | **UNTESTED PATH** | Drive a conversation past `trigger_tokens` and assert `context.compacted` |
| 42 | Compaction cut never orphans tool results; extractive fallback (ARCH §4) | `compaction.rs` | `cut_never_orphans_tool_results`, `extractive_summary_is_bounded_and_never_invents` | PROVEN | — |
| 43 | Settings update containing hooks policy fails with explicit error (ARCH §5) | `engine.rs:2219-2227` | none (the 3 settings tests cover mcp/memory/computer-use) | **UNTESTED PATH** | Assert the "Hooks are not yet available… Disable them to continue." rejection |
| 44 | Browser tools + policy + host driver (README/ARCH §5) | `browser.rs`, `src-tauri/src/browser.rs` (`WryBrowserDriver`, injected at session start `src-tauri/src/engine.rs:279`) | 21 harness + 10 shell tests + `tests/browser_webview.rs`: **real WKWebView smoke — PASS** (fail-closed gates, allow-list, denied vs approved mutations, blocked-nav visit rows, typing, shutdown) | PROVEN (strongest evidence in the repo) | Keep the smoke in `npm run check` |
| 45 | `find_symbol` text-index with honesty line (ARCH §5) | `codeindex.rs` | 10 tests + `find_symbol_dispatches_text_index_results_in_swift_format` | PROVEN | — |
| 46 | Deferred tier + session-scoped `tool_search` unlock (ARCH §5) | `tools.rs` | `availability_tier_matches_swift_registry`, `tool_schemas_hide_deferred_until_unlocked`, `tool_search_unlocks_deferred_tools_for_the_session`, `deferred_tool_unlock_is_isolated_per_session` | PROVEN | — |
| 47 | CUA gate: per-app allow/deny, audit JSONL, retry refusal, packed skill, prompt line (README/ARCH §5) | `cua.rs`, `mcp.rs` | 11 unit + `computer_use_settings_accepted_reported_and_a_cua_call_is_audited`, `prompt_cua_line_follows_the_enabled_cua_server` | PROVEN | — |
| 48 | Protocol codegen single-source, drift check (ARCH §8) | `scripts/codegen-protocol.mjs`, `vibe-protocol` | `npm run protocol:check` — current | PROVEN | — |
| 49 | Store writes are atomic temp+rename; reads sanitize/degrade (ARCH §6) | `vibe-workspace/src/store.rs` | round-trip test covers content, not atomicity | WEAK | Optional: temp-file crash-injection test |
| 50 | API keys: `api-keys.json` mode 0600, injected by Rust, never in renderer snapshots (README/ARCH §5/§7) | `store.rs:919` sets 0600 (with `let _ =` — a failed `set_permissions` is silently ignored) | snapshot-stripping test ✓; mode unasserted | WEAK | Assert file mode in the store test; don't ignore the `set_permissions` error |
| 51 | Cron suite over `<store>/scheduledTasks` (README "ported already") | `cron.rs` | 10 tests | PROVEN | — |
| 52 | Plan-mode pair + host approval reviewer (README/ARCH §5) | `planmode.rs` | 6 tests | PROVEN | — |
| 53 | Engine session lifecycle commands work; unported commands error explicitly (ARCH §4) | `src-tauri/src/engine.rs` dispatch (all 19 v0 commands + fallthrough `unknown_type`) | harness-side behaviors proven; the shell dispatcher arms themselves untested | WEAK | One shell-level dispatch test would cover the boundary |
| 54 | Recovery only for sandboxed sessions; effects after safe point permanently block resume (ARCH §4) | `journal.rs` | covered by rows 39's tests | PROVEN | — |

**Distribution (54 claim rows):** PROVEN 33 · WEAK 7 · UNTESTED PATH 10 · UNPROVEN 1 ·
TAUTOLOGICAL 2 · STALE 1 (row 13; receipt R1 and the omission rows below add more STALE).

## 2. Omissions audit — "Not yet ported" claims (lies of omission, both directions)

The README promises these "return explicit errors/defaults in this build — they never
pretend to work." Verified per item:

| Claim | Verdict | Evidence |
|---|---|---|
| `web_search` / `fetch_url` / `apple_docs` / `fetch_rss` not ported | **STALE — implemented** | `websearch.rs` (5 tests) + `webfetch.rs` (5 tests, loopback mock endpoints); catalogued in `tool_catalog()` |
| `find_symbol` / CodeIndex not ported | **STALE — implemented** | `codeindex.rs`, 10 tests; ARCH already documents it as ported — README contradicts ARCHITECTURE.md |
| `tool_search` + deferred tier not ported | **STALE — implemented** | `tools.rs` tier tests + 2 integration unlock tests |
| `monitor_jobs` not ported | **STALE — implemented** | `jobmonitor.rs`, 2 tests |
| `send_message` not ported | **STALE — implemented** | `mailbox.rs`, 2 tests |
| `read_session_context` not ported | **STALE — implemented** | `session_context.rs`, 3 tests |
| xcode pair (`xcode_build` etc.) | **ACCURATE** | absent from catalog; subagent `EXECUTE_TOOLS` entries get stripped as unknown; `.platformGated` documented as unported |
| Plugin executable tools not ported | **STALE — implemented** | `plugin_tools.rs` (1,431 lines, 14 tests): discovery, manifest validation, JSON-over-stdio child protocol |
| LSP diagnostics not ported | **STALE — implemented** | `diagnostic_lsp.rs` (1,237 lines, 10 tests); known gap (desk rule list) honestly documented in-module |
| ACP fork-replay journal not ported | **LIKELY STALE** | `src-tauri/src/remote.rs` implements ACP `session/replay` (journal paging, `journal_pages_prunes_and_survives_restart`) and `session/fork` — clarify what remains, then fix the claim |
| Prepare-ahead (background) compaction not ported | **ACCURATE** — but `compaction.rs:53 prepare_tokens()` is **dead code** (never called): a half-finished port marker that implies a capability the loop never uses | Remove or wire it; the V2 `BackgroundCompaction` pre-summary has no counterpart |
| Browser WKWebView host driver "is the Tauri shell's to inject" | **STALE — injected** | `src-tauri/src/browser.rs` + `sync_session_driver` on session start; real-webview smoke PASS. ARCHITECTURE.md is correct; README is stale |
| LLM memory consolidator not ported | **ACCURATE** | `memory.rs`: "Dream (consolidation) is extractive only here" — honest in-module |
| Cron suite + plan-mode pair "ported already" | ACCURATE | rows 51-52 |
| MCP task IPC not ported | **ACCURATE** | `workspace.rs:1544-1547` explicit errors + in-code evidence note. Nuance: `mcp:task:clear` returns `true` — a trivially-true no-op; `mcp:task:update` is subscribed by the bridge but never emitted (consistent with zero tasks) |
| Synchronous `putSessionSync` not ported | ACCURATE | bridge omits it (`tauri-bridge.ts:89`); dispatcher accepts `workspace:session:put-sync` as the same async write, honestly commented |
| PDF extraction without `pdftotext` | ACCURATE | `project.rs:1166-1208`: pdf requires `pdftotext`; doc/rtf/html via `textutil` tested |
| Code signing / notarization / updater | ACCURATE | ad-hoc dev signing only; no updater plugin in the bundle |
| Remote gateways / model-probe enrichment / folder attachments / MCP OAuth / browser settings + cua "ported already" | ACCURATE | 41 src-tauri tests (13 remote, 9 models, 9 workspace, 10 browser) |

**Omission sweep of in-code stubs** (all explicit, none silent): `task isolation=worktree`
(explicit error, tested), `resume_agent_id` (Swift's honest "no resume requested", tested),
hook rule-syntax matcher groups (skipped with reason, tested), hooks-in-settings (explicit
error, **untested**), `workspace:mcp:probe` (explicit error, **undocumented in README**),
MCP task IPC (explicit errors, documented). The one misleading copy:
"Hooks are not yet available in the Rust harness port" — file-based hooks **do** work;
only the settings-payload path is rejected. Reword to avoid contradicting the working
hook dispatcher.

## 3. Protocol cross-check — `protocol/v0/protocol.json` (33 event types, 20 client commands)

- **Emitted by the harness (26):** `turn.started`, `iteration.started`, `step.started`,
  `step.finished`, `message.user`, `text.delta`, `thinking.delta`, `message.assistant`,
  `tool.started`, `tool.finished`, `tool.result`, `turn.error`, `turn.finished`,
  `question.asked`, `approval.requested`, `approval.settled`, `patch.requested`,
  `patch.settled`, `context.compacted`, `usage`, `info`, `browser.visit`,
  `background.job.completed`, `tool.allowlist_stripped`, `session.history`,
  `session.rewound` — all verified as `EventMessage` constructions with integration
  coverage for the important ones.
- **Documented dead surface:** `tool.updated` (protocol.json note: "Reserved… the current
  loop does not emit it") ✓; `hunk.recorded` (documented **in code only** —
  `tools.rs:1102-1108`; no note in protocol.json).
- **Undocumented dead surface — finding:** `build.passed`, `build.failed`,
  `build.skipped`, `stalled`, `iteration.cap_hit` are **never emitted** and carry **no
  dead-surface note**. The renderer still renders all five (`transcript/blocks.ts:524-683`),
  so the UI silently never shows build/stall state. Also unreachable: `TurnOutcome`
  values `max_turn_requests` / `max_tokens` (the port has no iteration caps by policy).
  Action: add protocol.json notes (like `tool.updated`) or wire them; do not leave the
  renderer's handlers as dead wire surface.
- **Client commands:** all 20 v0 commands have dispatcher arms except `hello`, which falls
  through to the explicit `unknown_type` error. `hello` (version handshake) is dead in an
  in-process harness but is neither handled nor documented as dead — same treatment as above.
- **Shell events:** `engine:event`, `engine:exit` (idle eviction only — matches docs),
  `workspace:automation:due` (run-now only — matches docs).

## 4. Top 5 truth-risks (ranked by blast radius × likelihood)

1. **The claims document itself is untrue, in both directions.** The README's "Not yet
   ported" list contains eight-plus implemented, tested capabilities (network fetchers,
   session context, mailbox, monitor, find_symbol, tool_search + deferred tier, plugin
   tools, LSP diagnostics, the injected WKWebView driver); "What works today" undercounts
   tools (30 vs the 50-entry catalog) and the Rust test receipt (367 vs 437); README
   contradicts ARCHITECTURE.md on find_symbol/tool_search/browser driver. The port is
   *ahead* of its honesty doc — the audit's first recomputation will find every one of
   these. **Fix the README before anything else.**
2. **The Seatbelt write fence is claimed but never tested.** A security boundary
   ("macOS Seatbelt write fence for run_shell when sandboxed") with zero coverage: no test
   asserts `seatbelt_profile` output, no test runs `sandbox-exec`, every test asserts
   `[seatbelt: off]`, and "missing sandbox-exec fails closed" is untested. If the fence is
   wrong, a sandboxed session can mutate outside the workspace while the UI reports
   `[seatbelt: session]`. This is the classic unproven-safety-boundary finding.
3. **Green-but-dead JS tests give false confidence on live Rust paths.** `mcp-probe.test.ts`
   and `diagnostics.test.ts` pass by exercising Node `child_process` modules the shipped
   webview never runs; the live paths are the Rust stub (`workspace:mcp:probe`, explicit
   error, undocumented) and the untested `run_project_diagnostics`. Suite green ≠ product
   true — the Astra "proxy passes while the real medium is broken" signature.
4. **Undocumented dead protocol surface with live renderer handlers.** `build.*`,
   `stalled`, `iteration.cap_hit` (plus `hunk.recorded` missing its protocol note, and
   the `hello` command) — the renderer has UI for events the harness can never emit. The
   system honestly doesn't fake them, but nothing documents the deadness; a UI-truth
   audit will ask why the Problems/build panel can never populate.
5. **A cluster of untested engine invariants.** Always/Never grants, the repeated-failure
   loop guard, checkpoint list-with-diff, rewind event emission, proactive compaction,
   hooks-settings rejection, SKILL.md toggle persistence, session-pool eviction, the
   non-streaming fallback — all implemented, all claimed or implied in docs, none driven
   by a test. Each is a small blast radius, but together they are exactly the
   "would the test fail if the claim were false? there is no test" pattern.

## 5. Fix list before the real audit (priority order)

**P0 — make the claims doc true (hours, doc-only):**
1. README receipts: 437 Rust tests (363 + 21 + 12 + 41 + webview smoke), describe
   src-tauri tests accurately (models/remote/workspace/browser, not "shell").
2. README tool count: 50 catalogued built-ins with tier/gating caveats.
3. Move fetchers, session-context, mailbox, monitor, find_symbol, tool_search, plugin
   tools, LSP diagnostics, and the browser driver out of "Not yet ported" into "works";
   keep xcode pair, prepare-ahead compaction, LLM consolidator, MCP task IPC,
   putSessionSync, PDF-without-pdftotext, signing/updater there; clarify ACP
   fork-replay-journal; mention the `workspace:mcp:probe` stub.
4. Add the `hello` command + 5 dead events to the documented-dead list (or implement).

**P1 — prove the safety boundaries (high value, low count):**
5. Sandbox integration test: sandbox-on `run_shell` cannot write outside the fence;
   `[seatbelt: session]` marker present; missing `sandbox-exec` fails closed.
6. Always/Never grant tests; repeated-failure-guard test; patch-review flow test
   (`patch.requested` → both decisions); deny-rule-across-modes test.

**P2 — close the protocol gap:**
7. Add protocol.json dead-surface notes for `build.passed/failed/skipped`, `stalled`,
   `iteration.cap_hit`, `hunk.recorded`, `hello` (mirror the `tool.updated` note), or
   wire the emitters; note the unreachable `TurnOutcome` values.

**P3 — test the live paths the JS suite fakes:**
8. Rust test for `run_project_diagnostics`; Rust tests for export/search/docs/commands
   handlers; either implement `workspace:mcp:probe` (the harness client already exists)
   or mark the JS probe test node-only.
9. Checkpoint list-with-diff, rewind event, SKILL.md toggle persistence, proactive
   compaction, hooks-settings rejection, pool eviction, non-streaming fallback tests.

**P4 — receipt hygiene:**
10. Re-capture the vertical-slice receipts against the current build (the committed
    `vertical-slice-requests.json` shows an 18-tool schema — predating the fetchers,
    browser-driver, cron and plan-mode commits); stamp evidence with commit hash + date;
    make `npm run check` (now protocol + typecheck + 437 tests + webview smoke) the
    gate that updates the README numbers.

## 6. Honest assessment

The port is in better shape than its README suggests, and worse shape than its test
count suggests. The strong parts are genuinely strong: 437 Rust tests all green on a
clean run, integration over real TCP SSE mocks and real stdio servers, a real-WKWebView
smoke that passed in this environment, and honest in-module documentation of every
deliberate gap (`platformGated`, extractive-only dream, no content-rule lists). Nothing
was found that *fakes* success: no invented results, no silent degradation on the stub
paths checked — every unported surface errors explicitly, with two copy-level nits
(the hooks-settings message, `mcp:task:clear` returning `true`).

The dominant failure mode of this tree is **documentation drift**: the artifact outran
its claims document, and several receipts (test counts, tool count, the vertical-slice
evidence, half the "Not yet ported" list) describe a revision that no longer exists. An
Astra audit recomputes before it reads, so every one of those would open the report.
The second failure mode is **untested boundaries**: the seatbelt fence above all, plus a
dozen implemented-but-never-driven invariants, and two JS tests that stay green while
the shipped path is a stub. Fixing P0 + P1 (a day of work, mostly writing and two or
three new tests) would leave the real audit with little to find beyond the P2/P3 items
queued here.
