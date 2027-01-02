#!/usr/bin/env node
// Canary for docs/deviations — adoption queue item 6 (§13 of ARCHITECTURE.md).
//
// Every deliberate behavioral difference from the Swift/TS porting sources is
// a file in docs/deviations/ whose citation lines must stay true. This script
// fails when a cited file is missing or its anchor text has drifted — so the
// ledger cannot silently rot while §12 still asserts it.
//
// Citation line grammar (inside each deviation file):
//   - rust: <repo-relative path> : `<anchor that must appear in the file>`
//   - ts:   <repo-relative path> : `<anchor>`
//   - spec:  <repo-relative doc path> : `<anchor>`
//   - swift: <path relative to the VibeCoder checkout> : `<anchor>`
//
// Swift cites resolve against $VIBECODER_HOME (default ~/Vibecoder) and are
// skipped with a notice when that checkout is absent (e.g. GitHub CI).
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import { homedir } from 'node:os';

const repoRoot = join(new URL('..', import.meta.url).pathname);
const dir = join(repoRoot, 'docs', 'deviations');
const swiftRoot = process.env.VIBECODER_HOME || join(homedir(), 'Vibecoder');
const swiftAvailable = existsSync(swiftRoot);

const files = readdirSync(dir)
  .filter((f) => f.endsWith('.md') && f !== 'README.md')
  .sort();

const readme = readFileSync(join(dir, 'README.md'), 'utf8');
const citeRe = /^- (rust|ts|swift|spec): ([^:]+) : `(.+)`\s*$/;

let checked = 0;
let skippedSwift = 0;
const failures = [];

for (const file of files) {
  const text = readFileSync(join(dir, file), 'utf8');
  if (!readme.includes(file)) {
    failures.push(`${file}: not listed in docs/deviations/README.md index`);
  }
  const cites = text
    .split('\n')
    .map((l) => l.match(citeRe))
    .filter(Boolean);
  if (!cites.some((m) => m[1] === 'rust' || m[1] === 'ts')) {
    failures.push(`${file}: needs at least one rust or ts citation`);
  }
  for (const [, kind, relPath, anchor] of cites) {
    if (kind === 'swift' && !swiftAvailable) {
      skippedSwift++;
      continue;
    }
    const base = kind === 'swift' ? swiftRoot : repoRoot;
    const abs = join(base, relPath);
    checked++;
    if (!existsSync(abs)) {
      failures.push(`${file}: cited file missing: ${relPath}`);
      continue;
    }
    if (!readFileSync(abs, 'utf8').includes(anchor)) {
      failures.push(`${file}: anchor not found in ${relPath}:\n  "${anchor}"`);
    }
  }
}

if (!swiftAvailable && skippedSwift > 0) {
  console.log(
    `[deviations] skipped ${skippedSwift} swift cite(s) — no checkout at ${swiftRoot}`
  );
}
console.log(
  `[deviations] ${files.length} entries, ${checked} citation(s) verified`
);
if (failures.length > 0) {
  console.error('[deviations] FAILED:');
  for (const f of failures) console.error('  ' + f);
  process.exit(1);
}
console.log('[deviations] OK — every citation is still true');