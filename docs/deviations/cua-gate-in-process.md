# CUA policy gate is in-process, not a re-exec'd proxy binary

Swift's sidecar enforced computer-use policy by re-execing itself as a
`CuaProxy` server in front of the CUA MCP tools. VibeCode3 ports the same
policy semantics, audit JSONL, packed skill and repeat-failure guard as an
in-process gate on the MCP pool's `tools/call` (§12 entry 10) — same decisions,
no subprocess.

## Citations

- rust: crates/vibe-harness/src/cua.rs : `Intended adaptation — in-process instead of re-exec`
- spec: docs/ARCHITECTURE.md : `in-process gate on the MCP pool's`
