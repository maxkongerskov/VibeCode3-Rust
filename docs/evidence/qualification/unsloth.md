# Live-model qualification — Unsloth Studio

> **Receipt provenance** — captured on branch `port/qualification`, committed in
> `fa12003ee24a333153a4db5d5373a5918943d0f2` (2026-12-31) · built-in tools at that revision: **50** ·
> packaged binary sha256: **not recorded at capture time**. **Status:** current as an honest
> "NOT RUN" receipt — no live Unsloth Studio bytes crossed the wire at `fa12003`, and none have since;
> re-run the flow above (now against the 52-tool catalog at HEAD `3909988`) when a server is up.

**Date:** 2026-12-31 · **Endpoint:** `http://127.0.0.1:8888/v1` (Unsloth Studio default, the URL VibeCode3's backend catalog uses)

## Result: **NOT RUN — server not available**

- `curl http://127.0.0.1:8888/v1/models` → **connection refused** (exit 7). Nothing is listening on port 8888 on this Mac.
- Unsloth Studio was not running at qualification time.

## What this means

No claims about Unsloth Studio. All checks are **untested against Unsloth Studio, honestly**. Two Unsloth-specific behaviours are worth noting for the next run:

1. The app's backend catalog expects Studio to **ask every `/v1` request for a Bearer key** (`BACKEND_KEY_HINT.unslothStudio`) — the key flows through `engine:set-key` into `<store>/api-keys.json` (0600) and is injected by Rust as a Bearer header; the renderer never sees it.
2. The permission-mode vocabulary in this app (`ask`/`approve`/`auto`/`full` + plan) is Unsloth-Studio-parity by design, but that parity is only proven by tests, not by live Studio traffic in this run.

## How to re-run when a server is up

```bash
# with Unsloth Studio serving on 8888 and a key configured:
VIBECODE3_STORE_DIR=<isolated store> …/VibeCode3.app/Contents/MacOS/VibeCode3
# store the key once via Settings → AI provider, seed a chat with
# backend {kind:"unslothStudio", baseURL:"http://127.0.0.1:8888/v1"}, then repeat
# the Ollama receipt flow.
```
