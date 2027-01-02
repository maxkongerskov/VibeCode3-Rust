# Xcode MCP bridge never ported; direct xcode tools always offered

Swift dynamically loaded Xcode MCP servers via `mcpbridge` and superseded the
built-in `xcode_build`/`xcode_project_editor` pair when live, motivating the
third `.platformGated` availability tier. The user does not use Xcode MCP
servers, so VibeCode3 never ports the bridge nor that tier: the direct pair is
always offered (VibeCode2-sidecar parity). Product decision, §12 entry 17 —
not a parity gap. A `tools.rs` note documents the seam if it is ever wanted.

## Citations

- rust: crates/vibe-harness/src/tools.rs : `has no Rust counterpart`
- swift: Sources/AgentCore/Tools/ToolRegistry.swift : `Runtime-registered tools (e.g. Xcode MCP proxies`
- spec: docs/ARCHITECTURE.md : `XcodeMCPBridge: dropped by user decision`
