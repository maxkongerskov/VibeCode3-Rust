# MCP OAuth tokens live under the session store dir, not ~/.vibecoder

Swift stores MCP credentials in a process-global `~/.vibecoder/mcp_credentials.json`.
VibeCode3 keeps all engine state inside the session-owned store directory (the
way `hooks.rs` and `journal.rs` do), so credentials are scoped per store like
everything else — no cross-session global file.

## Citations

- rust: crates/vibe-harness/src/mcp_oauth.rs : `process-global home-directory file`
- swift: Sources/AgentCore/MCP/MCPTokenStore.swift : `mcp_credentials.json`
