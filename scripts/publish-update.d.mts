// Type surface for scripts/publish-update.mjs (the script itself is plain
// ESM JavaScript; tests import these helpers, so they get declarations).
export interface UpdateManifestPlatform {
  signature: string
  url: string
}

export interface UpdateManifest {
  version: string
  pub_date: string
  notes?: string
  platforms: Record<string, UpdateManifestPlatform>
  dmg?: { file: string; size: number; sha256: string }
  updaterArtifact?: { file: string; size: number; sha256: string }
  signing?: string
  releasedAt?: string
}

export function platformKeys(arch: string): string[]
export function sha256File(path: string): string
export function classifySigningOutput(codesignOutput: string): 'developer-id' | 'ad-hoc' | 'unknown'
export function buildUpdateManifest(options: {
  version: string
  arch: string
  baseUrl: string
  tarName: string
  signature: string
  notes?: string
  releasedAt: string
  extra?: Record<string, unknown>
}): UpdateManifest
export function signingEnvironment(env?: Record<string, string | undefined>): Record<string, string | undefined>
