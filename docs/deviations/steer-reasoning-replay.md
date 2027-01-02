# Steers replay the turn's reasoning; Swift default replayed none

llama.cpp-family servers strip `reasoning_content` from prior assistant rows
(proven live with a secret-word canary, §12 entry 16). Swift's
`OpenAICompatibleClient` takes `reasoningField: String?` defaulting to `nil` —
VibeCode2 replayed no reasoning at all. VibeCode3 replays the current turn's
own reasoning as a wire-only `<system-reminder>` row before a mid-turn steer
drains, clipped to 24k chars. Deliberate improvement over the source, riding
the existing wire-only convention.

## Citations

- rust: crates/vibe-harness/src/engine.rs : `steer_reasoning_reminder`
- swift: Sources/AgentCore/Backends/OpenAICompatibleClient.swift : `public let reasoningField: String?`
- spec: docs/ARCHITECTURE.md : `deliberate improvement, not a regression`
