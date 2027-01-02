# Memory chunk ids derive from content, not fresh UUIDs

Swift's `MemoryIndex` chunks default their id to a fresh `UUID().uuidString`
on every init — and each memory tool call reindexes, so an id printed by
`memory_search` was already gone when `memory_get` ran. VibeCode3 derives
file-chunk ids from (path, startLine, text) as UUIDv5 so the id in a search
result still resolves later. Explicitly upserted chunks (tool facts,
compaction recovery) keep Swift's random UUIDs because reindex preserves them.

## Citations

- rust: crates/vibe-harness/src/memory.rs : `Content-derived stable id`
- swift: Sources/AgentCore/Memory/MemoryIndex.swift : `public init(id: String = UUID().uuidString`
