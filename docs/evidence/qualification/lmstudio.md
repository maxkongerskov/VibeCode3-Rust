# Live-model qualification — LM Studio

> **Receipt provenance** — captured on branch `port/qualification`, committed in
> `fa12003ee24a333153a4db5d5373a5918943d0f2` (2026-12-31) · built-in tools at that revision: **50** ·
> packaged binary sha256: **not recorded at capture time**. **Status:** current as an honest
> "NOT RUN" receipt — no live LM Studio bytes crossed the wire at `fa12003`, and none have since;
> re-run the flow above (now against the 52-tool catalog at HEAD `3909988`) when a server is up.

**Date:** 2026-12-31 · **Endpoint:** `http://127.0.0.1:1234/v1` (LM Studio default, the URL VibeCode3's backend catalog uses)

## Result: **NOT RUN — server not available**

- `curl http://127.0.0.1:1234/v1/models` → **connection refused** (exit 7). Nothing is listening on port 1234 on this Mac.
- LM Studio was not running at qualification time, and the local server could not be started from the shell (LM Studio's server is started from its GUI; no headless server binary was present on PATH).

## What this means

No claims are made about LM Studio. Every check (probe, session start, text turn, tool-call turn, history, cancel, compaction) is **untested against LM Studio**, honestly. The engine path exercised against Ollama is the same OpenAI-compatible wire path LM Studio serves (`/v1/chat/completions` + `/v1/models`), and the app additionally ships LM Studio-native probe enrichment (local API v0/v1 model + loaded-instance context reporting, see `src-tauri/src/models.rs`), which is unit-tested against recorded LM Studio response shapes — but no live LM Studio bytes crossed the wire in this run.

## How to re-run when a server is up

```bash
# with LM Studio's local server running on the default port:
VIBECODE3_STORE_DIR=<isolated store> …/VibeCode3.app/Contents/MacOS/VibeCode3
# seed a chat with backend {kind:"lmStudio", baseURL:"http://127.0.0.1:1234/v1"}
# then repeat the Ollama receipt flow; optionally point baseURL at a logging proxy like
# the one used for Ollama (docs/evidence/qualification/ollama.md).
```
