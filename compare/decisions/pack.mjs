// Builds tests/fixtures/sample-cases.jsonl.gz: records the sample's tests and keeps the cases that
// src/account_manager/tests/decisions/sample.rs names.
//
//   node compare/decisions/pack.mjs [--sample tmp/node]

import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { gzipSync } from 'node:zlib';

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, '..', '..');
const source = readFileSync(join(root, 'src/account_manager/tests/decisions/sample.rs'), 'utf8');
/** @type {Map<string, Set<number>>} */
const named = new Map();
for (const m of source.matchAll(/replays\(\s*"([\w-]+)\.test\.js",\s*&\[([\d,\s]*)\],?\s*\)/g)) named.set(m[1], new Set(m[2].split(',').filter(x => x.trim()).map(Number)));

const work = mkdtempSync(join(tmpdir(), 'pack-'));
const run = spawnSync(process.execPath, [join(here, 'record-all.mjs'), ...process.argv.slice(2), '--out', work, ...named.keys()], { stdio: 'inherit' });
if (run.status) process.exit(1);
const cases = [];
const lost = [];
for (const [file, lines] of [...named].sort(([a], [b]) => (a < b ? -1 : 1))) {
  const recorded = readFileSync(join(work, `${file}.jsonl`), 'utf8').split('\n').filter(Boolean).map(l => JSON.parse(l)).filter(c => lines.has(c.line));
  for (const { line, title, flags, lines: made } of recorded) {
    if (flags.length) lost.push(`${file}:${line} ${flags.join('; ')}`);
    else if (made.length) cases.push(JSON.stringify({ file: `${file}.test.js`, line, title, lines: made }));
  }
  for (const line of lines) if (!recorded.some(c => c.line === line)) lost.push(`${file}:${line} was not recorded`);
}
rmSync(work, { recursive: true, force: true });
const packed = gzipSync(`${cases.join('\n')}\n`, { level: 9 });
writeFileSync(join(root, 'tests/fixtures/sample-cases.jsonl.gz'), packed);
console.log(`${cases.length} cases of ${named.size} files, ${packed.length} bytes`);
if (lost.length) { console.error(lost.join('\n')); process.exit(1); }
