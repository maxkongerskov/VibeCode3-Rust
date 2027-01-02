# Porting spec: LLM memory consolidator ("dream")

Status: **spec only — not implemented.** No code changes accompany this document.
Target: port Swift's optional LLM dream consolidation into `crates/vibe-harness`
so `dream` can use the model instead of the extractive-only path, with
Swift-faithful failure semantics (fail-open to extractive).

Research sources (read-only, 2026-12-31 / 2027-01-01):

- Swift original: `/Users/maxkongerskov/Vibecoder/Sources/AgentCore/`
  (`Memory/MemoryConsolidator.swift`, `Memory/MemoryBackend.swift`,
  `Memory/MemoryStorage.swift`, `Agent/AgentLoop.swift`,
  `Backends/InferenceBackend.swift`, `Conversation/Conversation.swift`,
  `Agent/AgentRunBootstrap.swift`), plus
  `/Users/maxkongerskov/Vibecoder/Tests/AgentCoreTests/DepthD3MemoryConsolidatorTests.swift`.
- Sidecar settings plumbing: `/Users/maxkongerskov/Projects/VibeCode2/sidecar/Sources/vibecode2-headless/EnginePreferences.swift`.
- Rust today: `crates/vibe-harness/src/memory.rs`, `crates/vibe-harness/src/engine.rs`,
  `crates/vibe-harness/src/backend.rs`, `crates/vibe-protocol/src/generated.rs`.

Rule used throughout: anything not found in those sources is marked
**UNKNOWN** instead of guessed.

---

## 1. What the Swift original does

### 1.1 The consolidator protocol

`MemoryConsolidator.swift:14-20`:

```swift
public protocol MemoryConsolidating: Sendable {
    /// Return markdown notes to append to workspace MEMORY.md.
    /// Return empty or a string containing `NO_REPLY` to skip append
    /// (caller may still fall back to extractive).
    func consolidate(sessionBlob: String) async throws -> String
}
```

Three implementations:

- `ExtractiveMemoryConsolidator` (`MemoryConsolidator.swift:23-29`) — delegates to
  `MemoryDream.extractiveConsolidate`.
- `ClosureMemoryConsolidator` (`MemoryConsolidator.swift:32-42`) — wraps a pure
  `(String) -> String` function; used by tests/hosts.
- `LLMMemoryConsolidator` (`MemoryConsolidator.swift:47-95`) — one short,
  no-tools chat completion (see §1.2). **This is the part Rust lacks.**

### 1.2 `LLMMemoryConsolidator` — exact call shape

Constructor (`MemoryConsolidator.swift:59-69`):

```swift
public init(
    backend: any InferenceBackend,
    model: ModelDescriptor,
    sampling: SamplingParams = SamplingParams(temperature: 0.2, maxTokens: 600),
    maxInputChars: Int = 24_000
)
```

`SamplingParams` defaults for the fields not set by the consolidator
(`Conversation.swift:406-410`): `topP: 0.95`, `topK: 40`, `repeatPenalty: 1.10`.

`consolidate(sessionBlob:)` (`MemoryConsolidator.swift:71-94`):

1. Clip the input: `String(sessionBlob.prefix(maxInputChars))` — first
   24,000 characters (Swift `Character` count, not bytes).
2. Build exactly one `ChatRequest`:
   - `model`: the injected `ModelDescriptor` (the turn's model — see §1.4).
   - `messages`: `[ChatMessage(role: .system, content: Self.systemPrompt),
     ChatMessage(role: .user, content: clipped)]`.
   - `tools: []` — no tools, ever.
   - `sampling`: as above.
   - `streamID`, `thinking`, `promptCacheKey`: **not set** — Swift's
     `ChatRequest` init defaults apply (`streamID: UUID()`,
     `thinking: nil`, `promptCacheKey: nil`; `InferenceBackend.swift:115-127`).
3. **Stream** via `backend.stream(request:)` (`AsyncThrowingStream<ChatChunk, Error>`,
   `InferenceBackend.swift:163-179`). Accumulate **only** `.contentDelta`
   chunks into one string; `.done` breaks the loop; `.reasoningDelta`,
   `.toolCallDelta` and `.usage` are ignored (`continue`).
4. Return the accumulated text, trimmed of leading/trailing whitespace
   and newlines (`trimmingCharacters(in: .whitespacesAndNewlines)`).

#### The system prompt, verbatim

`MemoryConsolidator.swift:53-57`:

> You consolidate project agent session notes into durable MEMORY.
> Output ONLY concise markdown: decisions, constraints, open todos, files that matter.
> No preamble. No tool calls. If nothing durable, reply exactly: NO_REPLY

There is no other prompt text anywhere in the consolidator path. The user
message is the clipped blob, verbatim — no wrapping, no instructions added.

#### What it writes / how it merges

**It does not merge or dedupe.** The consolidator returns markdown notes;
the caller appends them as a new timestamped block to workspace
`MEMORY.md` (§2). Existing `MEMORY.md` content is passed *into* the model
as input context (§1.3) but is never edited, rewritten, or deduped by
this code. There is no dedup logic in `MemoryConsolidator.swift` or in
the `dreamIfNeeded` path.

### 1.3 Where the input comes from (`MemoryBackend.dreamIfNeeded`)

`MemoryBackend.swift:224-288`:

1. Gates first (unchanged by this port): `MemoryDream.evaluate` on the
   dream-lock file mtime + session-log count (`not_enough_sessions`,
   `too_soon`). Then `no_session_logs` if the log list is empty.
2. Blob assembly: the **last** `maxSessionLogsPerDream` (12) session
   logs, each read and appended as `"\n\n--- <filename> ---\n" + body`.
   `contentChars` counts log *bodies* only (trimmed); if
   `contentChars < minSessionBlobChars` (48), return
   `logs_too_thin` **without stamping the lock**.
3. Prompt input: `existing = storage.readMemory(scope: .workspace) ?? ""`,
   then `promptInput = String((existing + "\n\n# Sessions\n" + blob).prefix(32_000))`
   — first 32,000 characters. **Note the double clip:** the consolidator
   then clips *this* to its first 24,000 characters, so the effective
   model input is at most 24,000 characters, taken from the start of
   `promptInput` (existing MEMORY first, then session logs).
4. `runConsolidate(promptInput:consolidator:)` (§3).
5. If the result is empty or contains `NO_REPLY`: return
   `didRun: false`, reason `extractive_no_signal` (tag `extractive`) or
   `no_signal_after_fallback` (any other tag). No append, no lock stamp.
6. Otherwise: `storage.appendMemory(scope: .workspace, text: consolidated)`,
   delete **only the consumed logs** (the same last-12 suffix),
   `index.reindex`, `MemoryDream.recordConsolidation` (stamps the lock
   file), and report `didRun: true` with reason `consolidated_llm` /
   `llm_empty_extractive_fallback` / `llm_error_extractive_fallback` /
   `consolidated_extractive` (§3).

`appendMemory` (`MemoryStorage.swift:78-99`): read-modify-write under a
static lock, atomically. The appended block is:

```
\n\n## <ISO8601 timestamp>\n\n<text, trimmed>\n
```

New files get the header `# Memory\n\nCurated long-term notes for this project.\n`
first. No-op for non-global scopes when storage is ephemeral.

### 1.4 Enabling: `dreamLLMEnabled` vs injection

`AgentLoop.Configuration` (`AgentLoop.swift:67-73`):

- `dreamLLMEnabled: Bool` — default **false**, opt-in cost/latency.
  Fail-open to extractive on model error/empty.
- `dreamConsolidator: (any MemoryConsolidating)?` — optional host/test
  injection; wins over the flag.

Resolution, once per turn (`AgentLoop.swift:525-530`):

```swift
let dreamConsolidator = MemoryConsolidatorResolver.resolve(
    injected: config.dreamConsolidator,
    llmEnabled: config.dreamLLMEnabled && config.dreamEnabled && !config.rawMode,
    backend: backend, model: model)
```

`MemoryConsolidatorResolver.resolve` (`MemoryConsolidator.swift:98-113`):
injected wins; otherwise, if `llmEnabled` and both `backend` and `model`
are non-nil, build `LLMMemoryConsolidator(backend:model:)` (default
sampling/clip); otherwise `nil` (= extractive). The backend/model are
**the turn's** inference backend and model — there is no separate
"consolidation model" setting.

**Plumbing gap in the Swift tree as searched:** `AgentRunBootstrap`
(`AgentRunBootstrap.swift:81`) sets only `dreamEnabled` from settings;
no source under `Vibecoder/Sources` or the sidecar sets
`dreamLLMEnabled`. The sidecar maps `memory.consolidate` →
`settings.dreamEnabled` only (`EnginePreferences.swift:222`). So in the
shipped Swift app the LLM path is reachable only via direct
`AgentLoop.Configuration` injection / tests
(`DepthD3MemoryConsolidatorTests.swift`). **UNKNOWN:** whether any UI or
host outside the searched trees sets `dreamLLMEnabled`.

`endTurnCapture` (`MemoryBackend.swift:181-222`) flushes first, then
calls `dreamIfNeeded(consolidator:)` when `dreamEnabled`. The
consolidator is threaded through every end-of-turn call site in
`AgentLoop` (cancelled/error/finished paths alike).

---

## 2. Rust today (what already exists)

- `crates/vibe-harness/src/memory.rs:19-22` documents the gap honestly:
  dream is extractive only; `LLMMemoryConsolidator` is not ported.
- `MemoryDream` constants, gates, `extractive_consolidate` and the blob
  assembly (last 12 logs, `--- name ---` banners, 32,000-char
  `prompt_input`, `MIN_SESSION_BLOB_CHARS = 48`) are already faithful
  ports (`memory.rs:850-958`, `1224-1327`).
- `run_consolidate` (`memory.rs:1373-1381`) is a stub that always
  returns `(extractive_consolidate(prompt_input), "extractive")`.
- `dream_if_needed_with` / `end_turn_capture(_with)` are **synchronous**
  (`std::io::Result`) — they cannot await a backend call today.
- `engine.rs`: `MemorySettings.consolidate` → `TurnSnapshot.dream_enabled`
  (`engine.rs:1424`), and the end-of-turn call is
  `backend.end_turn_capture(&self.id, &messages, snapshot.dream_enabled)`
  — it passes **no backend, model, or client**. `TurnSnapshot` does
  hold `backend: BackendConfig` and `model: ModelSpec` (`engine.rs:256-258`)
  but they are not threaded into the capture call.
- Protocol: `MemorySettings` (`crates/vibe-protocol/src/generated.rs:407-414`)
  has only `enabled`, `injectProjectMemory`, `consolidate` — **no
  dream-LLM field exists**, so a faithful flag needs a protocol change
  (`protocol/v0/protocol.json` + regeneration) plus engine plumbing.
- `backend.rs::stream_completion` (`backend.rs:755-774`) is the Rust
  equivalent of `InferenceBackend.stream`: streaming, returns a fully
  assembled `TurnCompletion { content, reasoning, tool_calls, … }`
  (`backend.rs:47-55`). `ChatRequest` is a different shape from Swift's
  (`backend.rs:57-73`): flat `model: String`, `system_prompt: String`,
  `messages`, `tools`, `temperature`, `top_p`, `max_tokens`,
  `include_reasoning`, `thinking`, `compatibility`, `prompt_cache_key`;
  `ChatRequest::new` defaults `temperature: 0.7, top_p: 0.95,
  max_tokens: None, include_reasoning: true`.

Rust divergences from Swift that predate this port and must be decided,
not silently reverted:

- **NO_REPLY check:** Swift uses substring `contains("NO_REPLY")` at
  both the `runConsolidate` and `dreamIfNeeded` levels. Rust's
  `dream_if_needed_with` uses exact equality (`consolidated == "NO_REPLY"`,
  `memory.rs:1292`, W10 fix, with a test at `memory.rs:2734`) so real
  consolidations that merely *mention* the sentinel are not dropped.
  `run_consolidate`'s stub has no equivalent check yet.
- **Log-deletion failure:** Swift `try? removeItem` swallows errors;
  Rust propagates an `Err` after the append (`memory.rs:1308-1315`).

---

## 3. Failure semantics (Swift, to be reproduced)

`MemoryBackend.runConsolidate` (`MemoryBackend.swift:292-310`) is the
whole contract:

| Situation | Result | Tag |
|---|---|---|
| No consolidator injected | `extractiveConsolidate(promptInput)` | `extractive` |
| Consolidator returns non-empty text without `NO_REPLY` | trimmed text | `llm` |
| Consolidator returns empty or text containing `NO_REPLY` | `extractiveConsolidate(promptInput)` | `llm_empty_extractive_fallback` |
| Consolidator throws (any backend/stream error) | `extractiveConsolidate(promptInput)` | `llm_error_extractive_fallback` |

Consequences:

- A model error **never propagates** out of dream and never aborts the
  turn. `LLMMemoryConsolidator.consolidate` throws only by propagating
  `backend.stream` iteration errors; a stream that yields zero chunks
  returns `""` → empty fallback, not an error.
- If the extractive fallback then yields `NO_REPLY`, the dream is a
  no-signal (`no_signal_after_fallback`, `didRun: false`) and nothing
  is appended or deleted.
- No timeout, retry, or second attempt exists in the Swift code.
  **UNKNOWN:** whether a timeout is desirable in Rust; parity says none.
- Success reasons after a successful append: `consolidated_llm` for
  tag `llm`; the fallback tags are reported verbatim; anything else →
  `consolidated_extractive` (`MemoryBackend.swift:279-286`).

---

## 4. What the port must add

1. **A consolidator abstraction** in `memory.rs`, async:
   `consolidate(&self, session_blob: &str) -> Result<String, E>` (error
   type TBD — any error maps to the extractive fallback, so the concrete
   type matters less than the `Result`). Implementations:
   `ExtractiveConsolidator` (wraps the existing function),
   `ClosureConsolidator` (tests), `LLMConsolidator`.
2. **Make `dream_if_needed_with` and `end_turn_capture_with` async**
   (and `dream_if_needed` / `end_turn_capture`), and thread the call
   through `run_consolidate` as an `Option<&dyn Consolidator>` (or an
   enum) instead of the current stub. Preserve the existing gate,
   blob-assembly, append, consume-only-deletion, reindex and
   lock-stamp behavior.
3. **LLM call mapping** (from §1.2):
   - `ChatRequest::new(model_id, SYSTEM_PROMPT, [user(clipped)], vec![])`
     with `temperature = 0.2`, `max_tokens = Some(600)`, `top_p = 0.95`
     (the `new()` default). **Dropped in Rust:** `topK` and
     `repeatPenalty` have no `ChatRequest` fields — **UNKNOWN** whether
     any backend encodes them; parity only requires temp/max_tokens.
   - Clip the blob to the first 24,000 **characters** inside the
     consolidator (`chars().take(24_000)`), after the existing 32,000
     clip in `dream_if_needed_with` — same double-clip order as Swift.
   - Call `stream_completion(client, backend, &request, cancel, &mut
     on_delta)`; use the returned `TurnCompletion.content`, trim it.
     Ignore `reasoning`, `tool_calls` and `Usage` deltas (Swift ignores
     the corresponding chunks). `include_reasoning`: **UNKNOWN** whether
     it changes the wire body in `request_body`; the safe default is to
     leave it as `new()` sets it unless a backend test shows otherwise.
   - Cancellation: Swift has a per-request `streamID` + `cancel()`.
     Rust's `stream_completion` takes a `CancellationToken`. **Decision
     needed:** use the turn's cancel token (dream runs after the loop,
     so a cancelled turn would fall back to extractive) or a fresh
     token. Either way, `BackendError::Cancelled` must hit the
     `llm_error_extractive_fallback` path, not propagate.
   - The model id: Swift uses the turn's `ModelDescriptor`. Rust
     equivalent is `TurnSnapshot.model` (`ModelSpec`) — thread
     `snapshot.backend` / `snapshot.model` into the end-of-turn call
     (currently not passed; see §2).
4. **Settings flag.** Add a dream-LLM opt-in (name TBD — **decision
   needed**; e.g. `dreamLLM` in `MemorySettings`, mirroring
   `dreamLLMEnabled`). It must be threaded
   `protocol/v0/protocol.json` → generated `MemorySettings` →
   `EnginePrefs` → `TurnSnapshot`. Gate exactly as Swift:
   `dream_llm_enabled && dream_enabled && !raw_mode`. **RESOLVED
   2027-01-02:** chat mode was dropped by user decision — nothing in
   AgentCore ever set `rawMode` and VibeCode2's renderer never exposed a
   toggle, so the state is unreachable surface (§12 entry 19,
   docs/deviations/chat-mode-unported.md). The gate is just
   `dream_llm && dream_enabled`; do not invent a raw-mode gate — the term
   lands with the flag if chat mode is ever wanted.
5. **NO_REPLY decision.** Keep Rust's W10 exact-match at the final
   `dream_if_needed` gate, but reproduce Swift's substring rule inside
   `run_consolidate` for the LLM result (empty / contains `NO_REPLY` →
   extractive fallback)? Or apply exact-match at both levels? **Decision
   needed** — the two rules differ only for text that mentions the
   sentinel mid-document. Do not change the existing Rust test
   (`memory.rs:2734`) without an explicit decision.
6. **Resolver precedence** (mirror `MemoryConsolidatorResolver`):
   injected consolidator (tests/host) > `dream_llm && dream_enabled`
   with a backend+model present > `None` (extractive).
7. **Tests to port** from `DepthD3MemoryConsolidatorTests.swift`:
   injected consolidator writes marker → `consolidated_llm`; no
   consolidator → `consolidated_extractive`; `NO_REPLY` closure →
   `llm_empty_extractive_fallback`; throwing consolidator →
   `llm_error_extractive_fallback`; resolver prefers injected over the
   flag; resolver with flag but no backend → `nil`. Plus Rust-side:
   system prompt is verbatim, single user message, `tools` empty,
   `temperature`/`max_tokens` as above, 24,000-char clip, and a
   mock-backend test that `stream_completion` errors fall back to
   extractive (not propagate).

## 5. Explicit unknowns

- Whether any Swift UI/host sets `dreamLLMEnabled` outside
  `AgentCore` (searched `Vibecoder/Sources`, sidecar sources, tests:
  no assignment found). If none, the Rust flag has no Swift precedent
  for a settings toggle — adding one is a product decision, not a port.
- Whether `topK` / `repeatPenalty` are encoded by any Rust backend
  (no fields on `ChatRequest`).
- Whether `include_reasoning` affects the wire body for a
  `tools: []` request.
- Timeout / retry policy for the consolidator call (Swift: none).
- Whether the consolidator should ever use a model other than the
  turn's (Swift: always the turn's; no separate setting).
- The exact Rust field name for the new settings flag (see §4.4).
- `rawMode` equivalent in Rust (see §4.4).
- NO_REPLY substring-vs-exact-match policy after the W10 fix (§4.5).
