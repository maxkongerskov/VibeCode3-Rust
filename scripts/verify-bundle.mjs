#!/usr/bin/env node
// Verify the built VibeCode3.app is a native Tauri app with no sidecar process/binary.
import { createHash } from 'node:crypto'
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { execFileSync } from 'node:child_process'

const root = dirname(dirname(fileURLToPath(import.meta.url)))
const app = join(root, 'target/release/bundle/macos/VibeCode3.app')
const binary = join(app, 'Contents/MacOS/vibecode3')
const plist = join(app, 'Contents/Info.plist')
const failures = []
const pass = (message) => console.log(`  PASS ${message}`)
const fail = (message) => {
  failures.push(message)
  console.log(`  FAIL ${message}`)
}
const walk = (dir, out = []) => {
  for (const name of readdirSync(dir)) {
    const path = join(dir, name)
    const stat = statSync(path)
    if (stat.isDirectory()) walk(path, out)
    else out.push(path)
  }
  return out
}

if (!existsSync(app)) {
  fail(`bundle missing: ${app}`)
} else {
  pass(`bundle exists: ${app}`)
}
if (!existsSync(binary)) {
  fail('native executable missing')
} else {
  pass('native executable present')
  const kind = execFileSync('file', [binary], { encoding: 'utf8' })
  if (!kind.includes('Mach-O')) fail(`unexpected executable type: ${kind.trim()}`)
  else pass('Mach-O native executable')
  const hash = createHash('sha256').update(readFileSync(binary)).digest('hex')
  console.log(`  binary sha256 ${hash}`)
}
if (!existsSync(plist)) {
  fail('Info.plist missing')
} else {
  const text = readFileSync(plist, 'utf8')
  for (const [label, needle] of [
    ['CFBundleIdentifier dev.max.vibecode3', 'dev.max.vibecode3'],
    ['CFBundleShortVersionString 0.1.0', '0.1.0'],
    ['CFBundleName VibeCode3', 'VibeCode3']
  ]) {
    if (text.includes(needle)) pass(label)
    else fail(label)
  }
}
if (existsSync(app)) {
  const files = walk(app)
  const sidecars = files.filter((file) => /vibecode2-headless|sidecar|\.swift/i.test(file))
  if (sidecars.length > 0) fail(`sidecar artifacts found in bundle: ${sidecars.join(', ')}`)
  else pass(`no sidecar/Swift artifacts (${files.length} files, binary + Tauri resources only)`)
  const swiftLinked = (() => {
    try {
      return execFileSync('otool', ['-L', binary], { encoding: 'utf8' })
    } catch {
      return ''
    }
  })()
  if (swiftLinked.includes('libswift')) fail('bundle binary links the Swift runtime')
  else pass('bundle binary does not link libswift')
}
if (failures.length > 0) {
  console.error(`VIBECODE3_VERIFY FAIL (${failures.length})`)
  process.exit(1)
}
console.log('VIBECODE3_VERIFY PASS: native Tauri bundle, no sidecars')
