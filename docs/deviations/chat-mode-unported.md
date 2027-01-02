# Chat mode (Swift rawMode) unported; consolidator gate has no raw-mode term

**Decision: dropped by user choice, 2027-01-02 — the XcodeMCPBridge pattern
(§12 entry 19).**

Swift's AgentLoop carries a **chat mode** (`rawMode`, persisted in settings):
pure conversation — empty system prompt (no host instructions, harness rules,
project rules, memory or skills), only `web_search` + `read_file`, no
verify-edits, stall detection, grounding nudges or MCP tools. Swift's LLM
consolidator gate excludes it: `dreamLLMEnabled && dreamEnabled &&
!rawMode` — chat mode consolidates extractively only.

VibeCode3 carries no raw-mode concept anywhere (engine, protocol, prefs), so
the gate is `dream_llm && dream_enabled`. This is **not a missing term**: the
guarded state cannot occur in this engine. Evidence it was dead surface in the
source as well — no code anywhere in AgentCore assigns `rawMode = true`, and
VibeCode2's renderer never exposed a toggle (word-boundary grep: zero hits;
the one textual match was `sanitizeModesRaw`, an unrelated variable name).
Building the deviations ledger is what surfaced and verified this (it resolved
the UNKNOWN in `docs/roadmap/llm-consolidator-spec.md` item 4).

If chat mode is ever wanted back, the protocol/prefs flag and this gate term
must land together — do not add one without the other.

## Citations

- rust: crates/vibe-harness/src/engine.rs : `unported by user decision; that state cannot occur here`
- rust: crates/vibe-harness/src/engine.rs : `The gate is`
- swift: Sources/AgentCore/Agent/AgentLoop.swift : `Still active in chat mode:`
- swift: Sources/AgentCore/Agent/AgentLoop.swift : `config.dreamLLMEnabled && config.dreamEnabled && !config.rawMode`
- spec: docs/roadmap/llm-consolidator-spec.md : `RESOLVED`
- spec: docs/ARCHITECTURE.md : `Chat mode`