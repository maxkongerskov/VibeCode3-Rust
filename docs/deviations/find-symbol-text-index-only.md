# find_symbol is always backend: text-index

Swift's `CodeNavService` prefers a pooled SourceKit-LSP session and labels
results `backend: lsp` when it answers. The harness has no language-server
client, so every result is `backend: text-index` and the honesty line says so
instead of describing an LSP path that cannot occur. Result *shape* is the
Swift `CodeNavResult.formatToolOutput` contract unchanged. The LSP backend
remains open work (§13); until then this is the deviation, not a silent lie.

## Citations

- rust: crates/vibe-harness/src/codeindex.rs : `Honest deviation from the Swift strings`
- swift: Sources/AgentCore/LSP/CodeNavService.swift : `backend=lsp means SourceKit-LSP answered`
