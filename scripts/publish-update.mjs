#!/usr/bin/env node
// Publish a VibeCode3 update: run the release build (app + DMG + signed
// updater artifact), hash everything, and write the `latest-mac.json`
// manifest tauri-plugin-updater expects — optionally minisign-signed.
//
// The build itself is `cargo tauri build` through `npm run build`; this
// script only maps credentials into the environment the Tauri bundler reads
// and then publishes what the bundler produced.
//
// Usage:
//   node scripts/publish-update.mjs [--github-release] [--build-only] [--skip-build] [--dry-run] [--notes <text>]
//
// Hosting: --github-release publishes the artifacts as assets of a draft
// GitHub release `v<version>` (created via the gh CLI), uploads
// latest-mac.json with them, then publishes the release — so the update
// endpoint `releases/latest/download/latest-mac.json` flips atomically from
// the previous version to this one. VIBECODE3_UPDATE_BASE_URL overrides the
// asset base for other static hosting.
//
// Environment:
//   VIBECODE3_UPDATE_BASE_URL   optional: https origin the artifacts are
//                               served from. With --github-release the
//                               GitHub Releases URL is derived and this is
//                               only needed for other hosting. --dry-run
//                               substitutes a placeholder origin.
//   VIBECODE3_SIGN_IDENTITY    Developer ID identity (name or SHA-1 hash);
//                               mapped to APPLE_SIGNING_IDENTITY for the build.
//                               Ad-hoc (unsigned) when absent — local only.
//   APPLE_ID + APPLE_PASSWORD + APPLE_TEAM_ID
//                               App-specific password + team: when present and
//                               a Developer ID is set, the bundler notarizes
//                               and staples automatically.
//   TAURI_SIGNING_PRIVATE_KEY (path or literal) [+ TAURI_SIGNING_PRIVATE_KEY_PASSWORD]
//                               minisign key that signs the updater artifact
//                               (.sig) and — in this script — the manifest.
//   VIBECODE3_RELEASE_NOTES    optional release notes for the manifest.
import { execFileSync, spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, statSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const repoRoot = fileURLToPath(new URL('..', import.meta.url))
const log = (message) => console.log(`[publish] ${message}`)
const fail = (message) => {
  console.error(`[publish] FAIL ${message}`)
  process.exitCode = 1
  throw new Error(message)
}

/** updater target keys for a build architecture */
export function platformKeys(arch) {
  if (arch === 'universal') return ['darwin-aarch64', 'darwin-x86_64']
  if (arch === 'aarch64') return ['darwin-aarch64']
  if (arch === 'x64' || arch === 'x86_64') return ['darwin-x86_64']
  throw new Error(`unsupported architecture: ${arch}`)
}

/** sha256 hex of a file, streamed in memory (artifacts are ≤ a few hundred MB) */
export function sha256File(path) {
  return createHash('sha256').update(readFileSync(path)).digest('hex')
}

/**
 * The `latest-mac.json` body the updater expects (static format): top-level
 * release fields plus a `platforms` map keyed by updater target
 * (`darwin-aarch64`, …). `signature` is the minisign signature of the
 * `.app.tar.gz` updater artifact — NOT of the DMG. Extra keys (dmg sha256,
 * notarized, …) are advisory metadata the updater ignores but humans and
 * `scripts/verify-bundle.mjs` can check.
 */
export function buildUpdateManifest({ version, arch, baseUrl, tarName, signature, notes, releasedAt, extra = {} }) {
  const url = `${baseUrl.replace(/\/+$/, '')}/${tarName}`
  const platforms = {}
  for (const key of platformKeys(arch)) platforms[key] = { signature, url }
  return {
    version,
    pub_date: releasedAt,
    ...(notes ? { notes } : {}),
    platforms,
    ...extra
  }
}

/**
 * Classifies a `codesign -dv` output honestly: the manifest's `signing`
 * field must reflect what the artifact actually carries, not what the
 * environment claims.
 */
export function classifySigningOutput(codesignOutput) {
  if (/Authority=Developer ID Application/i.test(codesignOutput)) return 'developer-id'
  if (/Signature=adhoc/i.test(codesignOutput)) return 'ad-hoc'
  return 'unknown'
}

/** Parses a git origin remote URL into { owner, repo } (https or ssh form). */
export function parseGitHubRemote(url) {
  const match = String(url).match(/github\.com[/:]([^/:]+)\/([^/]+?)(?:\.git)?\/?$/)
  if (!match) throw new Error(`not a GitHub remote URL: ${url}`)
  return { owner: match[1], repo: match[2] }
}

/**
 * URLs for GitHub-Releases-hosted updates. `baseUrl` is the per-release
 * asset prefix the manifest's download URLs point at; `endpoint` is the
 * stable `latest` URL the updater polls, which GitHub redirects to the
 * newest published (non-draft, non-prerelease) release's asset — so
 * publishing a release atomically flips every installed client's view.
 */
export function githubReleaseUrls({ owner, repo, version }) {
  return {
    baseUrl: `https://github.com/${owner}/${repo}/releases/download/v${version}`,
    endpoint: `https://github.com/${owner}/${repo}/releases/latest/download/latest-mac.json`,
  }
}

/**
 * The asset set a release must carry. Fails closed: every required artifact
 * must exist in dist (the earlier findArtifacts/manifest steps guarantee
 * them); the optional manifest minisign signature is included when present.
 */
export function releaseAssets({ dist, tarName, dmgName, manifestName = 'latest-mac.json' }) {
  const required = [tarName, `${tarName}.sig`, dmgName, manifestName]
  const missing = required.filter((name) => !existsSync(join(dist, name)))
  if (missing.length > 0) fail(`dist artifacts missing for upload: ${missing.join(', ')}`)
  const optionalSig = `${manifestName}.sig`
  return existsSync(join(dist, optionalSig)) ? [...required, optionalSig] : required
}

/** Maps this project's signing env into the vars the Tauri bundler reads. */
export function signingEnvironment(env = process.env) {
  const buildEnv = { ...env }
  const identity = env.VIBECODE3_SIGN_IDENTITY?.trim()
  if (identity) buildEnv.APPLE_SIGNING_IDENTITY = identity
  return buildEnv
}

function detectAppSigning(appPath) {
  // `codesign -dv` reports on stderr even on success, so capture both
  // streams rather than distinguishing exit codes.
  const result = spawnSync('/usr/bin/codesign', ['-dv', '--verbose=4', appPath], { encoding: 'utf8' })
  return classifySigningOutput(`${result.stdout ?? ''}\n${result.stderr ?? ''}`)
}

function findArtifacts(version) {
  const bundleDir = join(repoRoot, 'target/release/bundle')
  const macosDir = join(bundleDir, 'macos')
  const dmgDir = join(bundleDir, 'dmg')
  const appTar = join(macosDir, 'VibeCode3.app.tar.gz')
  const appTarSig = `${appTar}.sig`
  if (!existsSync(appTar)) fail(`updater artifact missing: ${appTar} — build with createUpdaterArtifacts: true`)
  if (!existsSync(appTarSig)) {
    fail(
      `updater signature missing: ${appTarSig} — build with TAURI_SIGNING_PRIVATE_KEY set ` +
        '(see docs/PACKAGING.md, "Updater signing key")'
    )
  }
  const dmgs = existsSync(dmgDir)
    ? readdirSync(dmgDir).filter((name) => name.startsWith(`VibeCode3_${version}_`) && name.endsWith('.dmg'))
    : []
  if (dmgs.length === 0) fail(`DMG missing in ${dmgDir} — expected VibeCode3_${version}_<arch>.dmg`)
  if (dmgs.length > 1) fail(`ambiguous DMGs in ${dmgDir}: ${dmgs.join(', ')}`)
  const dmg = join(dmgDir, dmgs[0])
  const arch = dmgs[0].slice(`VibeCode3_${version}_`.length, -'.dmg'.length)
  return { dmg, arch, appTar, appTarSig }
}

async function main() {
  const args = process.argv.slice(2)
  const githubRelease = args.includes('--github-release')
  const buildOnly = args.includes('--build-only')
  const skipBuild = args.includes('--skip-build')
  const dryRun = args.includes('--dry-run')
  const notesFlagIndex = args.indexOf('--notes')
  const notes = notesFlagIndex >= 0 ? args[notesFlagIndex + 1] : process.env.VIBECODE3_RELEASE_NOTES
  const config = JSON.parse(readFileSync(join(repoRoot, 'src-tauri/tauri.conf.json'), 'utf8'))
  const version = config.version
  const dist = join(repoRoot, 'dist')
  mkdirSync(dist, { recursive: true })

  if (!skipBuild) {
    const identity = process.env.VIBECODE3_SIGN_IDENTITY?.trim() ?? ''
    log(`cargo tauri build (${identity ? `Developer ID: ${identity}` : 'ad-hoc, no identity supplied'})`)
    execFileSync('npm', ['run', 'build'], {
      cwd: repoRoot,
      env: signingEnvironment(),
      stdio: 'inherit'
    })
  } else {
    log('build skipped (--skip-build); publishing existing artifacts')
  }

  if (buildOnly) {
    // Signed local build without publishing anything: the artifacts stay in
    // target/release/bundle. This is the honest way to use
    // VIBECODE3_SIGN_IDENTITY locally — a bare `cargo tauri build` reads
    // APPLE_SIGNING_IDENTITY directly and silently ships ad-hoc without it.
    log(`build-only: artifacts left in target/release/bundle (no manifest written, version ${version})`)
    return
  }

  const { dmg, arch, appTar, appTarSig } = findArtifacts(version)
  let ghRepo = null
  if (githubRelease) {
    const remoteUrl = execFileSync('git', ['remote', 'get-url', 'origin'], { cwd: repoRoot, encoding: 'utf8' }).trim()
    ghRepo = parseGitHubRemote(remoteUrl)
  }
  const derived = githubRelease ? githubReleaseUrls({ ...ghRepo, version }) : null
  const baseUrl = process.env.VIBECODE3_UPDATE_BASE_URL?.trim() || derived?.baseUrl || ''
  if (!baseUrl && !dryRun) {
    fail('no hosting target: pass --github-release or set VIBECODE3_UPDATE_BASE_URL (or pass --dry-run)')
  }
  const origin = baseUrl || `https://updates.invalid/vibecode3/v${version}`
  if (!baseUrl) log('dry-run: manifest URLs use the placeholder origin ' + origin)

  const tarName = 'VibeCode3.app.tar.gz'
  const dmgName = dmg.split('/').pop()
  copyFileSync(appTar, join(dist, tarName))
  copyFileSync(appTarSig, join(dist, `${tarName}.sig`))
  copyFileSync(dmg, join(dist, dmgName))

  const releasedAt = new Date().toISOString()
  const manifest = buildUpdateManifest({
    version,
    arch,
    baseUrl: origin,
    tarName,
    signature: readFileSync(appTarSig, 'utf8').trim(),
    notes,
    releasedAt,
    extra: {
      // Advisory metadata beyond what the updater reads.
      dmg: {
        file: dmgName,
        size: statSync(dmg).size,
        sha256: sha256File(dmg)
      },
      updaterArtifact: {
        file: tarName,
        size: statSync(appTar).size,
        sha256: sha256File(appTar)
      },
      signing: detectAppSigning(join(repoRoot, 'target/release/bundle/macos/VibeCode3.app')),
      releasedAt
    }
  })
  const manifestPath = join(dist, 'latest-mac.json')
  writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`)

  // Optional minisign signature over the manifest itself — an integrity
  // channel check for humans/CI; the updater only verifies the artifact.
  // `tauri signer sign` wants the literal key (or TAURI_SIGNING_PRIVATE_KEY_PATH):
  // when the ambient TAURI_SIGNING_PRIVATE_KEY holds a path (as the build step
  // accepts), read it and pass the literal through.
  let signerEnv = process.env
  if (process.env.TAURI_SIGNING_PRIVATE_KEY && existsSync(process.env.TAURI_SIGNING_PRIVATE_KEY.trim())) {
    signerEnv = {
      ...process.env,
      TAURI_SIGNING_PRIVATE_KEY: readFileSync(process.env.TAURI_SIGNING_PRIVATE_KEY.trim(), 'utf8'),
      TAURI_SIGNING_PRIVATE_KEY_PATH: undefined
    }
  }
  const hasKey = Boolean(signerEnv.TAURI_SIGNING_PRIVATE_KEY || signerEnv.TAURI_SIGNING_PRIVATE_KEY_PATH)
  if (hasKey) {
    log('minisign-signing the manifest (tauri signer sign)')
    execFileSync('npx', ['tauri', 'signer', 'sign', manifestPath], { cwd: repoRoot, env: signerEnv, stdio: 'inherit' })
  } else {
    log('manifest minisign signature skipped: set TAURI_SIGNING_PRIVATE_KEY (or _PATH) to produce latest-mac.json.sig')
  }

  log(`manifest: ${manifestPath}`)
  log(`  version ${version} (${arch}) published ${releasedAt}`)
  log(`  updater artifact: ${tarName} (sha256 ${manifest.updaterArtifact.sha256})`)
  log(`  dmg: ${dmgName} (sha256 ${manifest.dmg.sha256})`)
  log(`  endpoint payload: ${origin}/latest-mac.json → platforms ${Object.keys(manifest.platforms).join(', ')}`)
  if (derived) log(`  updater polls: ${derived.endpoint}`)
  if (manifest.signing !== 'developer-id') {
    log('reminder: build is not Developer ID signed — Gatekeeper will not open it on other Macs (see docs/PACKAGING.md)')
  }

  if (githubRelease) {
    publishGitHubRelease({ repo: ghRepo, version, dist, dryRun, notes })
  }
}

/**
 * Uploads the dist artifacts to a draft GitHub release `v<version>`, then
 * publishes it. Draft-first ordering is the point: `releases/latest/…`
 * resolves to the newest *published* release, so uploading latest-mac.json
 * while the release is still a draft cannot hand a half-uploaded asset set
 * to installed updaters; the flip to the new version happens in the single
 * publish step.
 */
function publishGitHubRelease({ repo, version, dist, dryRun, notes }) {
  const tag = `v${version}`
  const slug = `${repo.owner}/${repo.repo}`
  const gh = (ghArgs) => execFileSync('gh', ghArgs, { cwd: repoRoot, encoding: 'utf8' })
  const assets = releaseAssets({ dist, tarName: 'VibeCode3.app.tar.gz', dmgName: findArtifacts(version).dmg.split('/').pop() })

  if (dryRun) {
    log(`dry-run: would create draft release ${tag} in ${slug} and upload: ${assets.join(', ')}`)
    return
  }

  const existing = spawnSync('gh', ['release', 'view', tag, '--repo', slug], { encoding: 'utf8' })
  if (existing.status === 0) {
    fail(`release ${tag} already exists in ${slug} — delete it first or bump the version; overwriting a live release would strand installed updaters`)
  }

  log(`creating draft release ${tag} in ${slug}`)
  gh(['release', 'create', tag, '--draft', '--title', `VibeCode3 ${version}`,
    '--notes', notes || `VibeCode3 ${version}`, '--repo', slug])
  for (const asset of assets) {
    log(`  uploading ${asset}`)
    gh(['release', 'upload', tag, join(dist, asset), '--repo', slug])
  }
  gh(['release', 'edit', tag, '--draft=false', '--repo', slug])
  log(`release ${tag} published — updater clients now see this version`)
}

const invokedDirectly =
  process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href
if (invokedDirectly) {
  main().catch((error) => {
    console.error(String(error?.message ?? error))
    process.exit(1)
  })
}
