# NO_REPLY sentinel matched exactly, not by substring

Swift's `MemoryBackend` tests the consolidation/dream gate with
`consolidated.contains("NO_REPLY")`, which silently discards a real
consolidation that merely *mentions* the sentinel mid-document. VibeCode3 uses
exact equality at BOTH the consolidator and the `dream_if_needed` gate so the
sentinel policy is one rule. Fixed as audit W10; kept as a standing decision.

## Citations

- rust: crates/vibe-harness/src/memory.rs : `exact-match at BOTH the consolidator`
- rust: crates/vibe-harness/src/memory.rs : `consolidated == "NO_REPLY"`
- swift: Sources/AgentCore/Memory/MemoryBackend.swift : `consolidated.contains("NO_REPLY")`
- spec: docs/roadmap/llm-consolidator-spec.md : `Swift uses substring`
