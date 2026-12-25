#!/usr/bin/env node
// Runs the scenarios against the Node sample and the Rust port and reports where they differ. See README.md.

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, writeFileSync, writeSync } from 'node:fs';
import { homedir, availableParallelism } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { Allowed, diff, named } from './diff.mjs';
import { loadScenarios } from './harness.mjs';
import { RULES } from './normalize.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const project = resolve(here, '..');

function parse(argv) {
  const o = { rust: join(project, 'target/release/teamrouter'), only: 'both', against: 'rust', scenario: [], jobs: Math.max(1, Math.min(4, availableParallelism() - 2)), repeat: 1, show: 12 };
  const need = (i) => { if (argv[i + 1] === undefined) fail(`${argv[i]} needs a value`); return argv[i + 1]; };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--rust') o.rust = resolve(need(i++));
    else if (a === '--sample') o.sample = resolve(need(i++));
    else if (a === '--only') o.only = need(i++);
    else if (a === '--against') o.against = need(i++);
    else if (a === '--scenario') o.scenario.push(...need(i++).split(','));
    else if (a === '--json') o.json = resolve(need(i++));
    else if (a === '--jobs') o.jobs = Number(need(i++));
    else if (a === '--repeat') o.repeat = Number(need(i++));
    else if (a === '--show') o.show = Number(need(i++));
    else if (a === '--slow') o.slow = true;
    else if (a === '--list') o.list = true;
    else if (a === '--print') o.print = true;
    else if (a === '--rules') o.rules = true;
    else fail(`unknown option ${a}`);
  }
  if (!['node', 'rust', 'both'].includes(o.only)) fail('--only is node, rust or both');
  if (!['node', 'rust'].includes(o.against)) fail('--against is node or rust');
  if (!(o.jobs >= 1) || !(o.repeat >= 1)) fail('--jobs and --repeat are positive numbers');
  return o;
}

function fail(message) { console.error(message); process.exit(2); }

const opts = parse(process.argv.slice(2));
const sample = opts.sample ?? join(project, 'tmp/node');
if (opts.rules) { for (const [name, text] of RULES) console.log(`${name.padEnd(11)} ${text}`); process.exit(0); }
const all = await loadScenarios();
// The slow ones are for whoever asks: by the flag, or by a name of the group.
const asked = (s) => (opts.scenario.length ? opts.scenario.some((g) => named(g, s.name) && (!s.options.slow || opts.slow || g.trim().startsWith('slow'))) : !s.options.slow || opts.slow);
const chosen = opts.list && !opts.scenario.length ? all : all.filter(asked);
if (opts.list) {
  // In one synchronous write: a pipe would lose what console.log had still to send at the exit (scripts/parity.mjs reads this).
  writeSync(1, chosen.map((s) => `${s.name}${s.options.about ? `  — ${s.options.about}` : ''}\n`).join('') + `${chosen.length} scenarios\n`);
  process.exit(0);
}
if (!chosen.length) fail('no scenario matches');
if (!existsSync(join(sample, 'src/index.js'))) fail(`the sample is not at ${sample}; docs/development.md says how to make it`);

const NODE = { name: 'node', cmd: [process.execPath, join(sample, 'src/index.js')] };
const RUST = { name: 'rust', cmd: [opts.rust] };
const sides = opts.only === 'node' ? [NODE] : opts.only === 'rust' ? [RUST] : [NODE, opts.against === 'node' ? { ...NODE, name: 'node again' } : RUST];
if (sides.some((s) => s === RUST) && !existsSync(opts.rust)) fail(`no Rust build at ${opts.rust} (--rust <path>)`);

const allowed = new Allowed(join(here, 'allowed.json'), join(project, 'docs/differences.md'));
const comparesRust = sides.length === 2 && sides[1] === RUST;

// --- the workers --------------------------------------------------------------------------------------------------------------

const queue = [];
const waiting = new Map();
let nextId = 0;

function startWorker() {
  return new Promise((ready, broken) => {
    const child = spawn('unshare', ['--user', '--map-root-user', '--mount', '--net', '--pid', '--fork', '--kill-child', 'sh', join(here, 'ns.sh'),
      String(process.getuid()), String(process.getgid()), homedir(), process.execPath, join(here, 'worker.mjs')], {
      stdio: ['ignore', 'inherit', 'inherit', 'ipc'],
      env: { PATH: process.env.PATH, HOME: '/mnt/home', TC_SAMPLE: sample, LANG: 'C.UTF-8', TZ: 'UTC', NODE_NO_WARNINGS: '1' },
    });
    const worker = { child, job: null };
    const next = () => {
      worker.job = queue.shift() ?? null;
      if (worker.job) child.send(worker.job.message); else child.send({ quit: true }, () => {});
    };
    child.on('message', (m) => {
      if (m.ready) { ready(worker); next(); return; }
      if (m.crash) { const j = worker.job; worker.crash = m.crash; if (!j) console.error(`worker: ${m.crash}`); return; }
      const { settle } = waiting.get(m.id);
      waiting.delete(m.id);
      if (worker.crash) { m.result.error ??= `the harness itself failed: ${worker.crash}`; worker.crash = null; }
      settle(m.result);
      next();
    });
    child.on('exit', (code) => {
      broken(new Error(`a worker could not start (exit ${code}); unprivileged user namespaces are needed`));
      if (!worker.job || !waiting.has(worker.job.message.id)) return;
      waiting.get(worker.job.message.id).settle({ error: `the worker died (exit ${code})`, doc: null, rules: [], escapes: [], ms: 0 });
      waiting.delete(worker.job.message.id);
      if (queue.length) startWorker().catch(() => {});
    });
  });
}

function submit(name, side) {
  const id = nextId++;
  return new Promise((settle) => { waiting.set(id, { settle }); queue.push({ message: { id, name, side } }); });
}

// --- the report ------------------------------------------------------------------------------------------------------------------

const short = (v) => { const s = typeof v === 'string' ? v : JSON.stringify(v) ?? 'nothing'; return s.length > 300 ? `${s.slice(0, 300)}… (${s.length} characters)` : s; };

function describe(d) {
  const [l, r] = sides.map((s) => s.name);
  if (d.kind === 'missing') return `${d.path}\n      only ${l}: ${short(d.left)}`;
  if (d.kind === 'extra') return `${d.path}\n      only ${r}: ${short(d.right)}`;
  return `${d.path}${d.kind === 'order' ? ' (order of keys)' : ''}\n      ${l}: ${short(d.left)}\n      ${r}: ${short(d.right)}`;
}

/** Signs that the scenario itself did not go as written, which two equal runs would hide. */
function suspicious(doc) {
  const out = [];
  for (const [label, v] of Object.entries(doc?.steps ?? {})) {
    if (/^never |did not start$|^the server died/.test(label) || v === 'never ended') out.push(label);
    else if (v && typeof v === 'object' && (v.timedOut || v.noAnswer && !v.expected)) out.push(`${label}: ${v.timedOut ? 'timed out' : 'no answer'}`);
  }
  for (const r of doc?.requests ?? []) if (r.harnessError || r.tlsClientError) out.push(JSON.stringify(r));
  return out;
}

/** The record for reading: everything that fits on a line stays on one. */
function printed(v, indent = '') {
  const flat = JSON.stringify(v);
  if (v === null || typeof v !== 'object' || flat.length + indent.length <= 170) return flat;
  const list = Array.isArray(v);
  const rows = Object.entries(v).map(([k, x]) => `${indent}  ${list ? '' : `${k}: `}${printed(x, `${indent}  `)}`);
  return `${list ? '[' : '{'}\n${rows.join('\n')}\n${indent}${list ? ']' : '}'}`;
}

const started = Date.now();
const report = { sides: sides.map((s) => ({ name: s.name, cmd: s.cmd })), rounds: [] };
let failed = false;

for (let round = 1; round <= opts.repeat; round++) {
  const began = Date.now();
  // They go first, so that the others run beside them.
  const results = [...chosen].sort((a, b) => Number(!!b.options.slow) - Number(!!a.options.slow)).map((s) => ({ s, runs: sides.map((side) => submit(s.name, side)) }));
  // The slow ones mostly wait: let all of them wait at the same time.
  const workers = Math.min(Math.max(opts.jobs, 2 * chosen.filter((s) => s.options.slow).length), queue.length);
  await Promise.all(Array.from({ length: workers }, startWorker)).catch((e) => fail(e.message));
  const rows = [];
  for (const { s, runs } of results) {
    const done = await Promise.all(runs);
    const row = { scenario: s.name, ms: done.map((d) => d.ms), errors: [], escapes: [], differences: [], allowed: [] };
    done.forEach((d, i) => {
      if (d.error) row.errors.push(`${sides[i].name}: ${d.error}`);
      for (const e of d.escapes) row.escapes.push(`${sides[i].name} tried to ${e.kind === 'lookup' ? 'look up' : 'connect to'} ${e.to}`);
    });
    if (done.length === 2 && done.every((d) => d.doc)) {
      const docs = done.map((d) => d.doc);
      ({ allowed: row.allowed, rest: row.differences } = allowed.split(s.name, diff(...docs), docs));
    }
    if (sides.length === 1 || opts.json) row.records = done.map((d) => d.doc);
    row.suspicious = [...new Set(done.flatMap((d) => suspicious(d.doc)))].filter((x) => !(s.options.expected ?? []).some((e) => x.includes(e)));
    row.rules = [...new Set(done.flatMap((d) => d.rules))];
    rows.push(row);
    const bad = row.errors.length || row.escapes.length || row.differences.length;
    if (bad) failed = true;
    console.log(`${bad ? 'DIFF' : 'ok  '} ${s.name}${row.allowed.length ? ` (${row.allowed.length} allowed)` : ''}  ${row.ms.map((m) => `${(m / 1000).toFixed(1)}s`).join(' / ')}`);
    for (const e of [...row.errors, ...row.escapes]) console.log(`    ! ${e.split('\n').slice(0, 4).join('\n      ')}`);
    for (const x of row.suspicious) console.log(`    ? ${short(x)}`);
    if (opts.print) for (const d of done) console.log(printed(d.doc));
    for (const d of row.differences.slice(0, opts.show)) console.log(`    ${describe(d)}`);
    if (row.differences.length > opts.show) console.log(`    … ${row.differences.length - opts.show} more (--show, --json)`);
  }
  report.rounds.push({ ms: Date.now() - began, rows });
  const n = rows.filter((r) => r.errors.length || r.escapes.length || r.differences.length).length;
  console.log(`${opts.repeat > 1 ? `round ${round}: ` : ''}${rows.length - n} of ${rows.length} scenarios ${sides.length === 1 ? 'ran' : 'agree'}, ${n} do not, ${((Date.now() - began) / 1000).toFixed(0)} s`);
}

if (comparesRust && !opts.scenario.length) {
  for (const e of allowed.unused()) { failed = true; console.log(`unused entry in allowed.json: ${JSON.stringify({ row: e.row, scenario: e.scenario, path: e.path })}`); }
}
if (comparesRust) for (const p of allowed.problems) { failed = true; console.log(p); }
if (opts.json) { mkdirSync(dirname(opts.json), { recursive: true }); writeFileSync(opts.json, JSON.stringify({ ...report, ms: Date.now() - started, ok: !failed }, null, 1)); }
process.exit(failed ? 1 : 0);
