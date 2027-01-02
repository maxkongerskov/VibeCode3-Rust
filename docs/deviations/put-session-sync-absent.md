# putSessionSync is absent; async fallback only

VibeCode2's preload exposed a synchronous `putSessionSync` IPC for the
renderer's flushSync path. Tauri IPC is async-only, so VibeCode3 deliberately
does not port it: the renderer's flushSync path falls back to async
`putSession`. The structural `window.vibe` contract is otherwise preserved
(§12 entry 1).

## Citations

- ts: src/renderer/src/tauri-bridge.ts : `putSessionSync is deliberately absent`
- spec: docs/ARCHITECTURE.md : `deliberately absent (the renderer's flushSync falls back to the async`
