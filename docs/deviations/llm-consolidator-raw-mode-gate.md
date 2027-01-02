# Swift skips the LLM consolidator in raw mode; we do not

**Status: DISCOVERED 2027-01-02 while building this ledger — decision pending.**

Swift's gate: `dreamLLMEnabled && dreamEnabled && !rawMode`
(`AgentLoop.swift` — raw mode forces the extractive consolidator). VibeCode3's
gate is `dream_llm && dream_enabled` with no raw-mode check, so a raw-mode
session still runs the LLM consolidator where Swift would not. This resolved
the UNKNOWN recorded in `docs/roadmap/llm-consolidator-spec.md` (§"gate").
Next step is a decision: port the `!raw_mode` term, or document why raw mode
may consolidate (if so, rewrite this entry as accepted and cite §12).

## Citations

- rust: crates/vibe-harness/src/engine.rs : `The gate is`
- swift: Sources/AgentCore/Agent/AgentLoop.swift : `config.dreamLLMEnabled && config.dreamEnabled && !config.rawMode`
- spec: docs/roadmap/llm-consolidator-spec.md : `UNKNOWN`
