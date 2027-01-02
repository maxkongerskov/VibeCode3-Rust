# EditBlock: Swift's replace_all and strip traps fixed, not ported

Three small robustness deviations from the Swift parser (behaviour otherwise
1:1): under `replace_all`, a whitespace-only SEARCH section is applied exactly
once where Swift's repeat loop appends forever; `strip_quoted_wrapping` on a
single fenced line drops the line once where Swift traps on double
removeFirst/removeLast; `EditBlock::filename` is `Option<String>` to fit the
crate's tool contract while still failing when no filename is recoverable.
Aider's fuzzy fallback stays unported in both (disabled upstream anyway).

## Citations

- rust: crates/vibe-harness/src/editblock.rs : `falls into its repeat loop and appends`
- rust: crates/vibe-harness/src/editblock.rs : `Swift traps on the`
- spec: docs/ARCHITECTURE.md : `ported verbatim from AgentCore/Aider with byte-identical`
