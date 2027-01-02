# Gateway API base URLs are env-overridable; the TS original hardcoded them

VibeCode2's `remote-ipc.ts` hardcoded the Telegram/Discord/Slack API bases.
VibeCode3 keeps those exact defaults but lets `GatewayEndpoints` (or the
`VIBECODE3_*_API_URL` env vars) point each gateway at a loopback mock, so the
gateway tests never touch real services. The only behavioral adaptation in
the remote-control port (§12 entry 11).

## Citations

- rust: src-tauri/src/remote.rs : `Configurable gateway base URLs`
