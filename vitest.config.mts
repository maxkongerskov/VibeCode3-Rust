import { resolve } from 'node:path'
import { defineConfig } from 'vitest/config'

// The module test suite ported from VibeCode2: pure modules, fake-bridge controllers,
// node fs+git project tests and the scripted OpenAI-compatible mock backend. Tests that
// need the Electron main process, preload, Swift sidecar or live models stay in VibeCode2.
export default defineConfig({
  resolve: { alias: { '@modules': resolve(import.meta.dirname, 'src/modules') } },
  test: { include: ['tests/**/*.test.ts'], environment: 'node', testTimeout: 30_000, hookTimeout: 30_000 }
})
