# Packaging, signing and updater — receipt

> **Receipt provenance** — captured on branch `port/packaging` (2026-12-31) at the
> scaffolding commit for the updater/DMG/signing work. Machine: the developer's
> own Mac (aarch64), login keychain holding the team's Developer ID certificate.
> **Status:** current for the Developer-ID signing, updater-artifact, DMG and
> manifest-publishing claims. Notarization and a live hosted update swap are
> **NOT RUN** — they need external credentials / a hosting decision (below).

**Date:** 2026-12-31 · **Branch:** `port/packaging` · **Version bundled:** 0.0.1 (aarch64)

## What was run, what it produced

```bash
export APPLE_SIGNING_IDENTITY="0EF5E5C4F619F8322BB10EE8255603A26AB18553"   # Developer ID Application: Max Køngerskov (6LZ2DS9JPD)
export TAURI_SIGNING_PRIVATE_KEY=~/.tauri/vibecode3.key
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD=                                # empty; exported on purpose
npm run build            # cargo tauri build
```

Result: **PASS** — three bundles:

| Artifact | sha256 |
|---|---|
| `target/release/bundle/macos/VibeCode3.app` (binary) | `3cce8a7c9060b72e493e9e3954beb292650f1d896ca0a6d6ac4e43304d829625` |
| `target/release/bundle/dmg/VibeCode3_0.0.1_aarch64.dmg` | `f6d3e79ed7d52c899a5890905a8908d50c6fefb20ae0b70d1e50e380451cecb2` |
| `target/release/bundle/macos/VibeCode3.app.tar.gz` (updater) | `4a2fe42f17a199dc3c12e0aff32b2647a279492cc74bec1e0648f4d5355bf96a` |

Plus `VibeCode3.app.tar.gz.sig` — a valid minisign signature over the updater
artifact, key-matching the `plugins > updater > pubkey` pinned in
`tauri.conf.json` (the build would have logged a mismatch warning otherwise).

### Code signature (verified)

```
codesign -dv --verbose=4 …/VibeCode3.app
  Authority=Developer ID Application: Max Køngerskov (6LZ2DS9JPD)
  Authority=Developer ID Certification Authority
  Authority=Apple Root CA
  TeamIdentifier=6LZ2DS9JPD
  Timestamp=Dec 31, 2026 …
codesign --verify --deep --strict …/VibeCode3.app   → valid on disk; satisfies its Designated Requirement
```

`spctl -a -t execute` → **rejected: "Unnotarized Developer ID"** — the honest
expected state: Developer ID signed, not yet notarized (no `APPLE_*`
notarization credentials were exported). Gatekeeper on other Macs will accept
this app only after notarization (see below).

### DMG (verified by mounting)

`hdiutil attach` → volume **VibeCode3** contains: `VibeCode3.app`,
`Applications -> /Applications` symlink, `.background/background.png` (the
660×400 branded background), `.VolumeIcon.icns`, and Finder's `.DS_Store`
with the icon layout (app icon 180,170; Applications 480,170 in a 660×400
window — `bundle > macOS > dmg` in `tauri.conf.json`).

### Update manifest (verified by running the publisher)

```bash
node scripts/publish-update.mjs --skip-build --dry-run   # placeholder origin
```

→ `dist/latest-mac.json` written in the static tauri-plugin-updater format
(`platforms.darwin-aarch64.{signature,url}` + advisory dmg/artifact hashes +
`signing: "developer-id"` **detected from the built app via codesign**, not
from env claims), minisign-signed to `dist/latest-mac.json.sig` with
`TAURI_SIGNING_PRIVATE_KEY`. The `signing` field is classified from
`codesign -dv` output by `classifySigningOutput()`; unit-tested in
`tests/publish-update.test.ts`.

## Gates at this revision

- `cargo test --workspace` — **PASS** (558 test cases ok across suites,
  including the new `updater.rs` endpoint-parsing and status-shape tests).
- `npm run test:js` — **PASS** (396 tests, incl. 12 publish-manifest contract
  tests). `npm run typecheck` — PASS.
- `npm run verify` — **PASS** (native Mach-O, no sidecar, no libswift).
- `cargo tauri build` — **PASS** with all three artifacts above (this receipt).

## NOT RUN — honest limits

1. **Notarization** — no `APPLE_ID` / `APPLE_PASSWORD` (app-specific password)
   / `APPLE_TEAM_ID` were exported, so the bundler logged
   "skipping app notarization" and `spctl` rejects as unnotarized. Requires
   creating the app-specific password at appleid.apple.com (the only missing
   credential — certificate + team enrollment already exist).
2. **Live hosted update swap** — no update host chosen yet, so no install →
   check → download → verify → swap → relaunch run against a real channel.
   The flow is unit- and contract-tested, the artifact signature is real and
   key-matched, and the runtime override
   (`VIBECODE3_UPDATE_ENDPOINT`) exists to drive it the moment a host exists
   (`npx serve dist` + the packaged app pointing at the manifest URL).
3. **Updater on x86_64/universal** — only `darwin-aarch64` was built here.

## How to re-run

See [docs/PACKAGING.md](../PACKAGING.md) — signing env, updater key handling,
publish flow and the two operational gotchas recorded there (identity name
encoding → prefer the SHA-1 hash form; export the empty
`TAURI_SIGNING_PRIVATE_KEY_PASSWORD` in non-interactive shells).
