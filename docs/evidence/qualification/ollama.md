# Live-model qualification — Ollama

> **Receipt provenance** — captured on branch `port/qualification`, committed in
> `fa12003ee24a333153a4db5d5373a5918943d0f2` (2026-12-31) · tests at that revision: **442 passing**
> per the README receipt of the day (the in-receipt note counts 449 unit tests) · built-in tools at
> that revision: **50** · packaged binary sha256: **not recorded at capture time** (the binary was
> rebuilt after the two launch-blocker fixes `7e25288` + `51fa448`; `npm run verify` PASS is recorded
> below). **Status:** current for the live-model claims. The tool catalog has since grown to 52 with
> 47 offered on a default-project wire — re-verified at HEAD `3909988` in
> [`../vertical-slice-requests-v2.json`](../vertical-slice-requests-v2.json).

**Date:** 2026-12-31 · **Branch:** `port/qualification` · **App:** packaged `VibeCode3.app` (cargo tauri build, `npm run verify` PASS)

## Environment

- Backend: **Ollama** at `http://127.0.0.1:11434` (OpenAI-compatible `/v1`).
- Model used: **`glm5.3-flash:q6-vision`** — 320.8B, Q6_K, real context window **1,048,576** tokens, capabilities tools + thinking + vision (from `ollama show`, served warm on GPU).
- The packaged app was pointed at a transparent logging proxy (`127.0.0.1:8807` → forwards byte-identical to `127.0.0.1:11434`, logging every request + streamed response sample) so the receipts contain **the actual requests the app sent**. Backend kind stayed `ollama`, so all Ollama-native probe enrichment (`/v1/models` + `/api/tags` + `/api/ps` + `/api/show`) went through the proxy too.
- Store: isolated `VIBECODE3_STORE_DIR`; seeded project `qual-project` with one chat (`s-qual-ollama`), permission mode `auto` (Run automatically), Think `medium`.
- Wire receipts: [`ollama-app-requests.jsonl`](./ollama-app-requests.jsonl) · screenshots: `ollama-turn1-*.png`, `ollama-turn2-toolcall.png`, `ollama-turn3-*.png`, `ollama-restart-restored.png`.

## Two launch-blocking bugs found first (honest receipts)

The packaged app at `port/qualification` HEAD **could not be qualified out of the box** — it crashed or bricked its whole IPC surface. Both were found by this run and fixed on this branch:

1. **SIGABRT at launch** — `tokio::spawn` inside Tauri `setup()` ran on the main thread with no Tokio reactor (`src-tauri/src/lib.rs:209`), panicking before a window appeared. Introduced by the automation-scheduler port (0d880e3), after the older vertical-slice evidence. Fixed in `7e25288` (`tauri::async_runtime::spawn`).
2. **Every IPC call rejected** — the same port wrapped `AppState` in an `Arc` for the scheduler but still called `app.manage(state)`, registering `Arc<AppState>` while `vibe_invoke` resolves `State<'_, AppState>`. Result: the app booted to a normal-looking UI whose entire IPC surface was dead ("Store unavailable", no store, no engine — silent, because `bridge.load()` just rejects). Diagnosed by eval'ing an IPC probe into the packaged app's webview (setup-time `window.eval`) that surfaced the exact Tauri error: `state not managed for field 'state' on command 'vibe_invoke'`. Fixed in `51fa448` (manage/resolve `Arc<AppState>`). **449 unit tests never caught this** — nothing else exercises `vibe_invoke` through Tauri's state container. A packaged-app smoke is the only net for this class.

After the two fixes the app was rebuilt (`cargo tauri build`) and re-verified (`npm run verify` PASS: native Mach-O, no sidecar, no libswift).

## Checks

### 1. Model probe returns real models with context lengths — **PASS**

Captured from the app's own probe traffic (in `ollama-app-requests.jsonl`): `GET /v1/models` (38 models), Ollama-native enrichment `GET /api/tags`, `GET /api/ps` (marks `glm5.3-flash:q6-vision` as loaded), and `POST /api/show` for every model. The `/api/show` response for our model reports `context_length: 1048576`, `parameter_size: 320.8B`, capabilities `["tools","thinking","completion","vision"]` — and the app surfaced it: the chat's context meter read **"0 of 1M tokens"** at session start (see `ollama-turn1-thinking.png`), i.e. the enriched context length flowed through probe → `ModelSpec.contextLength` → session start → instrument. (Many `/api/show` calls returned 500 — broken test-model blobs in the local Ollama; the enrichment correctly tolerates them.)

### 2. Session starts without error — **PASS**

Boot with the seeded store: the app loaded the store ("Personal workspace"), listed the seeded chat, probed the backend and started the engine session on `glm5.3-flash:q6-vision` with no error banner; composer active, model + context meter populated.

### 3. Text-only turn completes — **PASS**

Sent: *"Reply with exactly the words: qualification text turn works"*. The wire (proxy receipt): 1 streaming request, `messages: [system, user]`, `tools: 45`, **153.8 s** end-to-end (the 320B reasoning model thinks before the 6-token answer), usage **9,581 prompt / 6 completion tokens**. The transcript shows the user card and the model's reply **"qualification text turn works"**; the context meter updated to "1% used, 9.6K of 1M". Screenshots: `ollama-turn1-thinking.png` (live turn, "Thinking" + Stop visible), `ollama-turn1-complete.png` (finished exchange).

### 4. Tool-call turn completes; file created — **PASS**

Sent: *"Create a file called test.txt in the project directory with exactly the word hello in it. Use the write_file tool."* The app executed a genuine multi-step agent loop — 3 streaming requests, all captured:

| # | Request roles (system elided) | Model action | Duration |
|---|---|---|---|
| 1 | user ×2 + prior assistant | `write_file {"content":"hello\n","path":"test.txt"}` | 12.1 s |
| 2 | + assistant/tool (write result) | reasoning "Verify quickly." → `read_file {"path":"test.txt"}` | 9.6 s |
| 3 | + assistant/tool (read result: `hello`) | prose: "Done — created test.txt … verified by re-reading the file." | 50.0 s |

**File on disk** (the actual mutation, verified from the shell):

```
$ ls …/vibe3-qual/project/
README.md  test.txt
$ xxd test.txt
00000000: 6865 6c6c 6f0a                           hello.
```

Transcript card: "Created test.txt, read test.txt +1" with diff/undo (checkpoint) buttons — screenshot `ollama-turn2-toolcall.png`.

### 5. Session history survives restart — **PASS**

After the turns, the store held `conversations/s-qual-ollama.json` (17 transcript blocks; portable engine history of 8 messages incl. both tool results: "Wrote 6 bytes to test.txt" and the read-back `hello`) and `sessions.json` with `turns: 3` + preview. Killed the app (SIGTERM), relaunched the same binary with the same store: the chat reappeared ("Live qualification · qual-project · 3 turns") with the **full transcript restored** — both exchanges, the tool card, the "Done" reply, diff/undo buttons. Screenshot `ollama-restart-restored.png`.

### 6. Cancel works cleanly — **PASS**

Sent a long-generation prompt ("3000-word essay…"). While the turn was streaming ("Thinking", Stop button up), pressed **⌘.** (the app's window-level stop shortcut). The UI immediately reverted Stop→Send, the composer re-enabled, and the proxy socket was torn down at the wire (0 established connections). The cancelled turn was **not** written into the portable engine history (restart keeps 8 messages), but its user message + partial thinking were honestly preserved in the transcript blocks. Honest note: Ollama itself kept generating server-side into the closed socket (~6 min, logged at 03:07:58) — the app-side cancel is what a user experiences (instant, clean, no orphaned turn). Screenshots: `ollama-turn3-before-cancel.png`, `ollama-turn3-cancelled.png`.

### 7. Compaction triggers on long conversations — **PASS at the harness level, NOT triggered in the packaged app (honest)**

The app ran against a real **1M-token** context window, so in-app proactive compaction (fires at 80% of the window) is not reachable in a live demo conversation. The same proactive path *is* reachable exactly when a real small-window model is used, so it was qualified at the engine level against the same live Ollama model: `HarnessSession` with `ModelSpec.contextLength = 2048` (the spec a small-window model produces), two long prompts → the engine proactively compacted and emitted `ContextCompacted { dropped_messages, summary_preview }` with a model-written summary. Receipt: `crates/vibe-harness/tests/live_qualification.rs` (`live_proactive_compaction_fires_on_small_window`), output below.

## Harness-level receipts (same live Ollama, direct `127.0.0.1:11434`, no proxy)

Opt-in live tests added at `crates/vibe-harness/tests/live_qualification.rs` (env-gated: `VIBE3_LIVE_OLLAMA`, `VIBE3_LIVE_MODEL`; they skip when unset, so CI is unaffected). All four passed against `glm5.3-flash:q6-vision` on 2026-12-31:

```
test live_text_turn_completes ... ok               12.0s
  model replied: "live harness text turn works"          (exact requested words)

test live_tool_call_creates_file ... ok            28.4s   233 events
  transcript: tool.started:write_file → "Wrote 5 bytes to test.txt" (checkpoint hunk recorded)
            → tool.started:read_file → "1 | hello" → turn.finished:Completed
  test.txt content: "hello"

test live_cancel_stops_turn_cleanly ... ok        37.1s
  waited for real generation, session.cancel() accepted,
  turn.finished:Some(Cancelled)

test live_proactive_compaction_fires_on_small_window ... ok   839.1s
  contextLength 2048 → after one long turn the engine proactively compacted:
  "turn.started context.compacted:8 step.started …" — 8 messages dropped into a
  model-written summary boundary before the next request
```

Raw logs: `harness-live-test.log`, `harness-compaction.log`, `harness-text-tool.log` (qualification run artifacts; timings above are from the final passing runs). Honest notes: the compaction run is slow because the thinking model also chose to run `execute_code` (python sandbox, Auto permission) for the story prompts — a legal tool choice, and extra evidence the tool dispatcher works live; cancel needed `ThinkingEffort::Off` in the spec because the model otherwise reasons for minutes before the first visible delta.

## GUI-driving notes (for future qualification runs)

- cua-driver **clicks do not reach WKWebView web content** on this host (neither AXPress on web buttons nor foreground HID pixel clicks fire React handlers) — but **keyboard does**. The workable driver recipe: `press_key` for hotkeys (⌘K palette, arrows + Return to run palette items, ⌘. to stop), clipboard + ⌘V to "type" (CGEvent typing doesn't land), and **Option+Tab** to move focus between web text fields (plain Tab is swallowed).
- The app's Tauri window keeps the native title; `document.title` probes are invisible from outside — use setup-time `window.eval` that writes a DOM element if you need webview-internal diagnostics (visible in the AX tree).

## Verdict

With the two launch-blockers fixed on this branch, **the packaged app works end-to-end with a real local model**: probe → session start → streaming text turn → real tool call mutating the project → checkpoint UI → persisted history → relaunch restore → clean cancel. All failures found were app-level regressions unrelated to model serving, and are fixed with commits on this branch.

**Ollama: 7/7 checks pass** (check 7 qualified at the harness level as documented).
