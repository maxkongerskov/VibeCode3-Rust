# VibeCode3-Rust — Packaging, signing and the auto-updater

How a release gets from `cargo tauri build` to an app a user can drag from a
DMG, that Gatekeeper accepts, and that updates itself. Everything here runs on
the `port/packaging` scaffolding: the machinery is wired, the credentials it
consumes are deliberately external.

## What is already in place

| Piece | State |
|---|---|
| Developer ID certificate | **present in the keychain** — `Developer ID Application: Max Køngerskov (6LZ2DS9JPD)` (Team `6LZ2DS9JPD`, Apple Developer Program enrollment active) |
| Updater minisign keypair | **generated** — public key pinned in `tauri.conf.json`, private key at `~/.tauri/vibecode3.key` (never in the repo) |
| `tauri-plugin-updater` | wired: plugin + `check_for_updates` / `install_update` commands + `updater:default` capability |
| Updater artifacts | `bundle.createUpdaterArtifacts: true` → `VibeCode3.app.tar.gz` + `.sig` on every build |
| DMG | background, drag-to-Applications icon layout, 660×400 window, volume name `VibeCode3` |
| Update manifest | `scripts/publish-update.mjs` writes `dist/latest-mac.json` (+ optional minisign signature) |
| Notarization | automatic during `cargo tauri build` **when credentials are exported** (below) |

## 1. Code signing (Developer ID)

macOS Gatekeeper only opens apps downloaded from the internet without the
"unidentified developer" dialog when they carry a **Developer ID Application**
signature **and** a notarization ticket. The certificate exists in the keychain
(see above); builds sign when the identity is exported.

```bash
# SHA-1 hash form is the robust default: plain ASCII survives every shell
# and pipeline (the human-readable name with "ø" can be re-encoded by some
# non-UTF-8 layers, which makes codesign fail with "no identity found").
export APPLE_SIGNING_IDENTITY="0EF5E5C4F619F8322BB10EE8255603A26AB18553"
# equivalently: "Developer ID Application: Max Køngerskov (6LZ2DS9JPD)"
npm run build          # .app + .dmg signed with the Developer ID
```

**Mind the variable name.** `npm run build` (a direct `cargo tauri build`)
reads `APPLE_SIGNING_IDENTITY` — without it the build silently ships **ad-hoc
signed** (this bit us live on 2027-01: the build "succeeded", Gatekeeper said
rejected). `VIBECODE3_SIGN_IDENTITY` is the *publish script's* knob:
`scripts/publish-update.mjs` maps it onto `APPLE_SIGNING_IDENTITY` for you.
For a signed local build without publishing anything:

```bash
VIBECODE3_SIGN_IDENTITY="0EF5E5C4F619F8322BB10EE8255603A26AB18553" \
  npm run publish:update -- --build-only
```

A SHA-1 hash survives every shell (the human-readable name has "ø", which some
non-UTF-8 layers re-encode into "no identity found"). Without an identity,
builds stay ad-hoc signed: fine locally, rejected by Gatekeeper on other Macs.

### Notarization credentials (external, needed to ship)

The bundler notarizes and staples automatically when these exist alongside the
identity — there is no separate notarization step to run:

| Variable | Value |
|---|---|
| `APPLE_ID` | `maxkongerskov@icloud.com` |
| `APPLE_PASSWORD` | an **app-specific password** (not the Apple ID password) — create at <https://appleid.apple.com> → Sign-In and Security → App-Specific Passwords |
| `APPLE_TEAM_ID` | `6LZ2DS9JPD` |

(Alternative: App Store Connect API key via `APPLE_API_KEY` + `APPLE_API_ISSUER`
+ `APPLE_API_KEY_PATH`.)

What each piece costs/requires, for the record:

- **Apple Developer Program** enrollment — $99/yr, already active for this team.
- **Developer ID Application certificate** — created from the developer
  account, stored in the login keychain. Present.
- **App-specific password** — created 2027-01-02 and stored as a notarytool
  keychain profile (never in the repo or shell env files):

  ```bash
  xcrun notarytool store-credentials vibecode3-notary \
    --apple-id maxkongerskov@icloud.com --team-id 6LZ2DS9JPD
  # use: xcrun notarytool submit <file> --keychain-profile vibecode3-notary --wait
  ```

  The Tauri bundler reads the plain env vars (`APPLE_ID`/`APPLE_PASSWORD`/
  `APPLE_TEAM_ID`), not the profile — export them for `npm run build`.
  Caveat learned the same day: the bundler notarizes and staples the **app**
  automatically, but the **DMG** only gets signed — notarize it separately
  (`notarytool submit … --keychain-profile vibecode3-notary --wait` then
  `xcrun stapler staple <dmg>`), or Gatekeeper can still question the
  container. Verified 2027-01-02: app `spctl -a` accepted, DMG staple
  validates.

## 2. The auto-updater

Stack: `tauri-plugin-updater` v2 with **minisign signature verification**.
Nothing from the update channel is trusted beyond its signature: the endpoint
only decides *where to look*, the pinned public key decides *what installs*.

### Pieces

- `src-tauri/Cargo.toml` — `tauri-plugin-updater = "2"`.
- `src-tauri/src/updater.rs` — `check_for_updates` (status only, always
  resolves; failures ride in the payload) and `install_update` (re-check,
  stream, verify, swap bundle, relaunch — never returns on success). Emits
  `updater:progress` `{ downloadedBytes, contentLength }` while downloading.
- `tauri.conf.json` → `plugins > updater`:
  - `pubkey` — the pinned minisign public key (below).
  - `endpoints` — **GitHub Releases** (decision log §12 entry 18):
    `https://github.com/maxkongerskov/VibeCode3-Rust/releases/latest/download/latest-mac.json`.
    The `latest` URL always resolves to the newest *published* release's
    asset, so publishing a release flips every installed client atomically.
    Set `VIBECODE3_UPDATE_BASE_URL` to repoint the manifest's asset URLs at
    other static hosting.
- `VIBECODE3_UPDATE_ENDPOINT` — runtime override (dev/testing). One
  `latest-mac.json` URL, comma-separated list allowed. Takes precedence over
  the config.
- `tauri.conf.json` → `bundle > createUpdaterArtifacts: true` — produces
  `target/release/bundle/macos/VibeCode3.app.tar.gz` (the artifact the updater
  installs; the DMG is for humans, not the updater).
- `capabilities/default.json` — `updater:default` permission.
- Renderer surface: `window.vibe.updater` → `check()`, `install()`,
  `onProgress()` (`src/renderer/src/tauri-bridge.ts`, typed in
  `src/preload/api.d.ts`).

### Updater signing key (external)

Keypair generated with `npx tauri signer generate`:

- Public: `dW50cnVzdGVkIGNvbW1lbnQ6…` (base64), pinned in `tauri.conf.json`.
- Private: `~/.tauri/vibecode3.key` (mode 600, **outside the repo**). Lost key
  ⇒ no more updates for installed builds — back it up.

Builds that produce updater artifacts need the private key:

```bash
export TAURI_SIGNING_PRIVATE_KEY=~/.tauri/vibecode3.key   # path or literal key
# export TAURI_SIGNING_PRIVATE_KEY_PASSWORD=…   # if the key has a password
```

Export the password variable **even when it is empty** — in a non-interactive
shell the CLI otherwise tries to prompt for it and fails with
`Device not configured (os error 6)`. Without the key `cargo tauri build`
fails once `createUpdaterArtifacts` + `pubkey` are configured ("A public key
has been found, but no private key"). Rotate by
generating a new pair, updating `pubkey`, and shipping one bridge release that
still verifies with the old key (or accept that old installs stop updating).

### The `latest-mac.json` manifest

Static tauri-plugin-updater format, produced by `scripts/publish-update.mjs`:

```json
{
  "version": "0.0.2",
  "pub_date": "2026-12-31T12:00:00.000Z",
  "notes": "Release notes shown in the update prompt.",
  "platforms": {
    "darwin-aarch64": {
      "signature": "<contents of VibeCode3.app.tar.gz.sig>",
      "url": "https://<host>/VibeCode3.app.tar.gz"
    }
  },
  "dmg":            { "file": "…", "size": 0, "sha256": "…" },
  "updaterArtifact": { "file": "VibeCode3.app.tar.gz", "size": 0, "sha256": "…" },
  "signing": "developer-id",
  "releasedAt": "…"
}
```

- `platforms` is the part the updater reads; keys are updater targets
  (`darwin-aarch64`, `darwin-x86_64`). `signature` signs the `.app.tar.gz`
  (minisign), never the DMG.
- Everything after `platforms` is advisory metadata for humans and
  `verify-bundle.mjs`-style checks.
- A universal build gets both darwin keys pointing at the same artifact.

### Publishing an update

```bash
export VIBECODE3_SIGN_IDENTITY="0EF5E5C4F619F8322BB10EE8255603A26AB18553"
export APPLE_ID=… APPLE_PASSWORD=… APPLE_TEAM_ID=6LZ2DS9JPD
export TAURI_SIGNING_PRIVATE_KEY=~/.tauri/vibecode3.key
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD=          # empty is fine; export it anyway
npm run publish:update -- --github-release
```

The script builds (signing + notarizing via the bundler), copies
`VibeCode3.app.tar.gz`, its `.sig` and the DMG into `dist/`, computes sha256s,
writes `dist/latest-mac.json` — and, when a minisign key is present,
signs the manifest itself (`dist/latest-mac.json.sig`). With
`--github-release` it then creates a **draft** GitHub release `v<version>` via
the `gh` CLI, uploads all artifacts + `latest-mac.json` to it, and publishes
the release as the final step — draft-first so the atomic flip at
`releases/latest/download/latest-mac.json` can never expose a half-uploaded
asset set. It refuses to touch an existing release tag (bump the version
instead). `--dry-run` publishes nothing; `--skip-build` republishes existing
artifacts; pass `VIBECODE3_UPDATE_BASE_URL` instead of `--github-release` for
other static hosting. Remember the DMG is only *signed* by the bundler —
notarize and staple it separately before uploading (above).

Then upload `dist/` (artifacts + manifest) to your hosting and point
`plugins > updater > endpoints` at the manifest URL.

### End-to-end update flow

1. **Build & publish** — above; manifest lands at a stable URL, artifacts next
   to it.
2. **Client check** — renderer calls `window.vibe.updater.check()` → Rust
   `check_for_updates` reads the endpoint (config or `VIBECODE3_UPDATE_ENDPOINT`),
   compares the manifest's `version` with the running one (semver), returns a
   status view. No download yet.
3. **User accepts** — renderer calls `install()` → Rust re-checks (the manifest
   may have moved on), streams the `.app.tar.gz` while emitting
   `updater:progress`, **verifies the minisign signature against the pinned
   pubkey**, swaps the `.app` bundle, relaunches into the new version.
4. **Failure paths are honest** — no endpoint ⇒ `configured: false` with an
   explanatory `error` (never a thrown IPC error); network/manifest failures ⇒
   `available: false` + the reason; a tampered or mis-signed artifact ⇒ install
   aborts before anything is replaced.

## 3. DMG

Configured in `tauri.conf.json` → `bundle > mac > dmg`:

- **Background**: `src-tauri/dmg/background.png` (660×400, branded white +
  electric blue matching the app icon, drop zones at the icon positions).
- **Layout**: app icon at (180, 170), Applications symlink at (480, 170) —
  the classic drag-to-install composition; `--app-drop-link` in the bundler's
  `bundle_dmg.sh` creates the symlink.
- **Window**: 660×400, volume name `VibeCode3` (= `productName`), volume icon
  from `icons/icon.icns`.

## 4. Verification

- `cargo tauri build` — full bundle incl. updater artifacts and DMG.
- `cargo test --workspace` — Rust unit tests (incl. `updater.rs` endpoint
  parsing and status shape).
- `npm run test:js` — manifest contract tests (`tests/publish-update.test.ts`).
- `npm run verify` — bundle sanity (native binary, no sidecar, plist).
- Local smoke of the whole channel: host `dist/` (`npx serve dist`), run the
  packaged app with `VIBECODE3_UPDATE_ENDPOINT=http://127.0.0.1:<port>/latest-mac.json`
  and watch `check()` find the version you published.
