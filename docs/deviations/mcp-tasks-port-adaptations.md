# mcp_tasks: time/kill/poll/auth adaptations over the TS original

Ported from VibeCode2's `src/main/mcp-tasks.ts` with the TS semantics table
verbatim, plus documented adaptations: `SystemTime`/monotonic `tokio::time::Instant`
instead of JS stamps (and shrinkable in tests); SIGKILL via `start_kill()`
where Node sends SIGTERM; the HTTP transport pins an explicit 300 s timeout
where Node relied on undici defaults; sequential polling where the TS interval
could overlap. One behavioral limitation: `authorizationHeader` refresh serves
fresh tokens only (the Swift-format credential carries no token-endpoint URLs).

## Citations

- rust: crates/vibe-harness/src/mcp_tasks.rs : `Deviations, each noted at its site`
- rust: crates/vibe-harness/src/mcp_tasks.rs : `serves fresh tokens only`
