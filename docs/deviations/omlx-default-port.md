# oMLX default port is 8000; Swift's 8080 was stale upstream

VibeCoder's `AppSettings.omlxPort` defaulted to **8080** and its
`OMLXBackend.swift` docs say "default localhost:8080" — but oMLX itself ships
a zero-config default of **port 8000** (the oMLX README, and the live server
on this machine answers on 8000). VibeCode2's renderer tables carried the
stale 8080, and this port inherited it faithfully — so first-time oMLX
connection failed until the URL was corrected by hand (user hit exactly that,
2027-01-02, then resolved it with a custom URL).

VibeCode3 defaults `http://127.0.0.1:8000/v1` everywhere oMLX appears
(renderer backend tables and the harness's `provider_default_url`). Tests in
both layers pin it. Users who run oMLX on a nonstandard port still set the
custom URL as before.

## Citations

- rust: crates/vibe-harness/src/backend.rs : `http://127.0.0.1:8000/v1`
- ts: src/modules/engine-bridge/models.ts : `http://127.0.0.1:8000/v1`
- ts: src/modules/session/defaults.ts : `http://127.0.0.1:8000/v1`
- swift: Sources/AgentCore/Settings/AppSettings.swift : `omlxPort: Int = 8080`
- swift: Sources/AgentCore/Backends/OMLXBackend.swift : `oMLX exposes an OpenAI-compatible API`