// The publish-update manifest contract: `latest-mac.json` must keep the
// static tauri-plugin-updater shape (top-level release fields + `platforms`
// keyed by updater target) exactly, or installed clients will stop finding
// updates. Pure helper tests — no build, no network.
import { mkdtempSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { describe, expect, it } from 'vitest'
import { buildUpdateManifest, classifySigningOutput, githubReleaseUrls, parseGitHubRemote, platformKeys, releaseAssets, signingEnvironment } from '../scripts/publish-update.mjs'

const signature = 'dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZQ=='

describe('platformKeys', () => {
  it('maps each build architecture to its updater target key(s)', () => {
    expect(platformKeys('aarch64')).toEqual(['darwin-aarch64'])
    expect(platformKeys('x64')).toEqual(['darwin-x86_64'])
    expect(platformKeys('x86_64')).toEqual(['darwin-x86_64'])
    expect(platformKeys('universal')).toEqual(['darwin-aarch64', 'darwin-x86_64'])
  })

  it('rejects unknown architectures', () => {
    expect(() => platformKeys('armv7')).toThrow(/unsupported architecture/)
  })
})

describe('buildUpdateManifest', () => {
  it('produces the static updater manifest shape', () => {
    const manifest = buildUpdateManifest({
      version: '0.0.2',
      arch: 'aarch64',
      baseUrl: 'https://updates.example.invalid/vibecode3/v0.0.2',
      tarName: 'VibeCode3.app.tar.gz',
      signature,
      notes: 'Fixes the turn loop.',
      releasedAt: '2026-12-31T12:00:00.000Z'
    })
    expect(manifest.version).toBe('0.0.2')
    expect(manifest.pub_date).toBe('2026-12-31T12:00:00.000Z')
    expect(manifest.notes).toBe('Fixes the turn loop.')
    expect(manifest.platforms['darwin-aarch64']).toEqual({
      signature,
      url: 'https://updates.example.invalid/vibecode3/v0.0.2/VibeCode3.app.tar.gz'
    })
    expect(Object.keys(manifest.platforms)).toEqual(['darwin-aarch64'])
  })

  it('points every universal target at the same artifact', () => {
    const manifest = buildUpdateManifest({
      version: '1.0.0',
      arch: 'universal',
      baseUrl: 'https://updates.example.invalid/v1.0.0',
      tarName: 'VibeCode3.app.tar.gz',
      signature,
      releasedAt: '2026-12-31T12:00:00.000Z'
    })
    const urls = new Set(Object.values(manifest.platforms).map((platform) => platform.url))
    expect(urls.size).toBe(1)
    expect(Object.keys(manifest.platforms)).toEqual(['darwin-aarch64', 'darwin-x86_64'])
  })

  it('omits empty notes rather than publishing an empty field', () => {
    const manifest = buildUpdateManifest({
      version: '0.0.2',
      arch: 'aarch64',
      baseUrl: 'https://updates.example.invalid',
      tarName: 'VibeCode3.app.tar.gz',
      signature,
      releasedAt: '2026-12-31T12:00:00.000Z'
    })
    expect('notes' in manifest).toBe(false)
  })

  it('normalizes trailing slashes on the base url', () => {
    const manifest = buildUpdateManifest({
      version: '0.0.2',
      arch: 'aarch64',
      baseUrl: 'https://updates.example.invalid/vibecode3///',
      tarName: 'VibeCode3.app.tar.gz',
      signature,
      releasedAt: '2026-12-31T12:00:00.000Z'
    })
    expect(manifest.platforms['darwin-aarch64'].url).toBe(
      'https://updates.example.invalid/vibecode3/VibeCode3.app.tar.gz'
    )
  })

  it('carries advisory metadata (dmg hash, sizes) without touching updater fields', () => {
    const manifest = buildUpdateManifest({
      version: '0.0.2',
      arch: 'aarch64',
      baseUrl: 'https://updates.example.invalid',
      tarName: 'VibeCode3.app.tar.gz',
      signature,
      releasedAt: '2026-12-31T12:00:00.000Z',
      extra: {
        dmg: { file: 'VibeCode3_0.0.2_aarch64.dmg', size: 123, sha256: 'ab'.repeat(32) },
        signing: 'developer-id'
      }
    })
    expect(manifest.dmg?.sha256).toBe('ab'.repeat(32))
    expect(manifest.signing).toBe('developer-id')
    expect(manifest.platforms['darwin-aarch64'].signature).toBe(signature)
  })
})

describe('signingEnvironment', () => {
  it('maps VIBECODE3_SIGN_IDENTITY onto the bundler variable', () => {
    const env = signingEnvironment({
      VIBECODE3_SIGN_IDENTITY: 'Developer ID Application: Max Køngerskov (6LZ2DS9JPD)',
      APPLE_ID: 'maxkongerskov@icloud.com'
    })
    expect(env.APPLE_SIGNING_IDENTITY).toBe('Developer ID Application: Max Køngerskov (6LZ2DS9JPD)')
    expect(env.APPLE_ID).toBe('maxkongerskov@icloud.com')
  })

  it('leaves the environment untouched without a local identity override', () => {
    const env = signingEnvironment({ PATH: '/usr/bin' })
    expect(env.APPLE_SIGNING_IDENTITY).toBeUndefined()
    expect(env.PATH).toBe('/usr/bin')
  })
})

describe('classifySigningOutput', () => {
  it('recognizes a Developer ID signature from codesign -dv output', () => {
    expect(
      classifySigningOutput(
        'Executable=/x\nIdentifier=dev.max.vibecode3\nAuthority=Developer ID Application: Max Køngerskov (6LZ2DS9JPD)\n'
      )
    ).toBe('developer-id')
  })

  it('recognizes an ad-hoc signature', () => {
    expect(classifySigningOutput('Executable=/x\nSignature=adhoc\nIdentifier=dev.max.vibecode3\n')).toBe('ad-hoc')
  })

  it('reports unknown rather than guessing', () => {
    expect(classifySigningOutput('code object is not signed at all')).toBe('unknown')
    expect(classifySigningOutput('')).toBe('unknown')
  })
})

describe('parseGitHubRemote', () => {
  it('parses https and ssh origin forms', () => {
    expect(parseGitHubRemote('https://github.com/maxkongerskov/VibeCode3-Rust.git')).toEqual({
      owner: 'maxkongerskov',
      repo: 'VibeCode3-Rust'
    })
    expect(parseGitHubRemote('git@github.com:maxkongerskov/VibeCode3-Rust.git')).toEqual({
      owner: 'maxkongerskov',
      repo: 'VibeCode3-Rust'
    })
  })

  it('parses URLs without a .git suffix or trailing slash', () => {
    expect(parseGitHubRemote('https://github.com/maxkongerskov/VibeCode3-Rust')).toEqual({
      owner: 'maxkongerskov',
      repo: 'VibeCode3-Rust'
    })
  })

  it('rejects non-GitHub remotes instead of deriving garbage URLs', () => {
    expect(() => parseGitHubRemote('https://gitlab.com/a/b.git')).toThrow(/not a GitHub remote/)
  })
})

describe('githubReleaseUrls', () => {
  it('derives the per-release asset base and the stable latest endpoint', () => {
    const urls = githubReleaseUrls({ owner: 'maxkongerskov', repo: 'VibeCode3-Rust', version: '0.2.0' })
    expect(urls.baseUrl).toBe('https://github.com/maxkongerskov/VibeCode3-Rust/releases/download/v0.2.0')
    expect(urls.endpoint).toBe('https://github.com/maxkongerskov/VibeCode3-Rust/releases/latest/download/latest-mac.json')
  })
})

describe('releaseAssets', () => {
  it('fails closed when a required artifact is missing from dist', () => {
    const dist = mkdtempSync(join(tmpdir(), 'publish-test-'))
    expect(() => releaseAssets({ dist, tarName: 'VibeCode3.app.tar.gz', dmgName: 'VibeCode3_0.2.0_aarch64.dmg' })).toThrow(/missing for upload/)
  })

  it('lists required artifacts and includes the optional manifest signature only when present', () => {
    const dist = mkdtempSync(join(tmpdir(), 'publish-test-'))
    for (const name of ['VibeCode3.app.tar.gz', 'VibeCode3.app.tar.gz.sig', 'VibeCode3_0.2.0_aarch64.dmg', 'latest-mac.json']) {
      writeFileSync(join(dist, name), 'x')
    }
    const withoutSig = releaseAssets({ dist, tarName: 'VibeCode3.app.tar.gz', dmgName: 'VibeCode3_0.2.0_aarch64.dmg' })
    expect(withoutSig).toEqual(['VibeCode3.app.tar.gz', 'VibeCode3.app.tar.gz.sig', 'VibeCode3_0.2.0_aarch64.dmg', 'latest-mac.json'])
    writeFileSync(join(dist, 'latest-mac.json.sig'), 'sig')
    const withSig = releaseAssets({ dist, tarName: 'VibeCode3.app.tar.gz', dmgName: 'VibeCode3_0.2.0_aarch64.dmg' })
    expect(withSig).toContain('latest-mac.json.sig')
  })
})
