# OAuth never opens a browser; begin/complete split instead

Swift's `MCPOAuthCoordinator.runInteractiveFlow` opens the authorize URL
itself via `NSWorkspace.openInBrowser`. The harness has no browser: it starts
the callback server and returns the authorize URL to the caller (the Tauri
shell opens it), with `complete_authorization` finishing the flow.
`ensure_authenticated` only performs non-interactive load/refresh plus the
in-process dedup wait — it never opens a browser.

## Citations

- rust: crates/vibe-harness/src/mcp_oauth.rs : `No user-agent opening`
- swift: Sources/AgentCore/MCP/MCPOAuthCoordinator.swift : `await self.openInBrowser(url: authURL)`
