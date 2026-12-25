// Writes what the sample's AccountManager decides, for the Rust port to repeat.
//
//   node compare/decisions/trace.mjs --seeds 1-500 --out trace.jsonl [--sample tmp/node]
//
// One line per operation: {"op", …arguments, "out", "log", "state": what it changed}, after one line per pool. See README.md.

import { createWriteStream, existsSync } from 'node:fs';
import { createGzip } from 'node:zlib';
import { once } from 'node:events';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { mock } from 'node:test';
import { parseArgs } from 'node:util';
import { apply } from './ops.mjs';
import { delta, stateOf } from './state.mjs';
import { generator } from './generate.mjs';

process.env.TZ = 'UTC';
for (const name of Object.keys(process.env)) if (/^TEAM(CLAUDE|ROUTER)_/.test(name)) delete process.env[name];

const { values } = parseArgs({ options: {
  seeds: { type: 'string', default: '1-100' }, out: { type: 'string', default: 'trace.jsonl' }, sample: { type: 'string' },
} });
const root = join(dirname(fileURLToPath(import.meta.url)), '..', '..');
const sampleDir = resolve(values.sample ?? process.env.TC_SAMPLE ?? join(root, 'tmp', 'node'));
if (!existsSync(join(sampleDir, 'src', 'account-manager.js'))) throw new Error(`no sample in ${sampleDir}`);
const load = (/** @type {string} */ file) => import(pathToFileURL(join(sampleDir, 'src', file)).href);
const { AccountManager } = await load('account-manager.js');
const { normalizeUsagePayload } = await load('oauth.js');
const { normalizeCodexUsagePayload } = await load('codex-usage.js');
const sample = { normalizeUsagePayload, normalizeCodexUsagePayload };

const [from, to = from] = values.seeds.split('-').map(Number);
const file = createWriteStream(resolve(values.out));
const out = values.out.endsWith('.gz') ? createGzip({ level: 9 }) : file;
if (out !== file) out.pipe(file);
/** @type {string[]} */
let printed = [];
for (const kind of /** @type {const} */ (['log', 'warn', 'error'])) console[kind] = (...args) => void printed.push(args.join(' '));
const taken = () => { const lines = printed; printed = []; return lines; };

mock.timers.enable({ apis: ['Date'], now: 0 });
let now = 0;
for (let seed = from; seed <= to; seed++) {
  const { first, play } = generator(seed);
  const clock = (/** @type {number} */ t) => { now = t; mock.timers.setTime(t); };
  clock(first.now);
  const make = (/** @type {any} */ given) => {
    const { switchThreshold, ...options } = given.settings;
    const am = new AccountManager(given.accounts, switchThreshold, options);
    am.accounts.forEach((/** @type {any} */ a, /** @type {number} */ i) => Object.defineProperty(a, 'entry', { value: given.accounts[i], enumerable: false }));
    const add = am.addAccount.bind(am);
    am.addAccount = (/** @type {any} */ e) => { const i = add(e); Object.defineProperty(am.accounts[i], 'entry', { value: e, enumerable: false }); return i; };
    return am;
  };
  /** @type {any} */
  const env = { am: make(first), make, sample, carried: null, clock };
  let state = stateOf(env.am);
  const lines = [JSON.stringify({ seed, ...first, log: taken(), state: delta({}, state) })];
  const run = (/** @type {any} */ op) => {
    // The operation as it was given: nothing it is handed may be changed by the sample.
    const given = JSON.stringify(op);
    let result;
    try {
      result = apply(env, JSON.parse(given));
    } catch (error) {
      throw new Error(`seed ${seed}, operation ${lines.length}: ${given}`, { cause: error });
    }
    const now = stateOf(env.am);
    lines.push(JSON.stringify({ ...op, out: result ?? null, log: taken(), state: delta(state, now) }));
    state = now;
    return result ?? null;
  };
  play(() => env.am, () => now, run);
  if (!out.write(`${lines.join('\n')}\n`)) await once(out, 'drain');
}
out.end();
await once(file, 'finish');
process.stderr.write(`seeds ${from}-${to}\n`);
