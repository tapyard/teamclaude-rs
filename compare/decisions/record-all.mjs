// Runs the sample's test files under record.mjs.
//
//   node compare/decisions/record-all.mjs --out <directory> [--sample tmp/node] route-pin session-distribution …
//
// Prints, per file, how many cases were recorded and what kept a case from being replayable.

import { execFile } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

const here = dirname(fileURLToPath(import.meta.url));
const { values, positionals } = parseArgs({ allowPositionals: true, options: { out: { type: 'string', default: 'recorded' }, sample: { type: 'string' } } });
const sample = resolve(values.sample ?? process.env.TC_SAMPLE ?? join(here, '..', '..', 'tmp', 'node'));
const out = resolve(values.out);
mkdirSync(out, { recursive: true });
const home = mkdtempSync(join(tmpdir(), 'record-'));
const record = (/** @type {string} */ name) => new Promise(done => {
  const file = join(out, `${name}.jsonl`);
  execFile(process.execPath, ['--import', join(here, 'record.mjs'), join(sample, 'test', `${name}.test.js`)], {
    cwd: sample, encoding: 'utf8', env: { PATH: process.env.PATH, HOME: home, XDG_CONFIG_HOME: join(home, '.config'), TZ: 'UTC', TC_RECORD: file }, maxBuffer: 1 << 30, timeout: 60_000,
  }, (error, stdout) => {
    const failed = /^# fail (\d+)|^\u2139 fail (\d+)/m.exec(stdout);
    const cases = readFileSync(file, 'utf8').split('\n').filter(Boolean).map(l => JSON.parse(l));
    const flags = [...new Set(cases.flatMap(c => c.flags))];
    console.log(`${name}: ${cases.length} cases, ${error && !failed ? 'did not finish' : `${failed?.[1] ?? failed?.[2]} failed`}, ${cases.filter(c => c.flags.length).length} not replayable${flags.length ? ` (${flags.join('; ')})` : ''}`);
    done(undefined);
  });
});
const waiting = [...positionals];
await Promise.all(Array.from({ length: 4 }, async () => { while (waiting.length) await record(/** @type {string} */ (waiting.shift())); }));
rmSync(home, { recursive: true, force: true });
