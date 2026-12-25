#!/usr/bin/env node
// Memory and latency of the Node sample and of the Rust port under the same load.
//
//   node bench/run.mjs [--rust target/x86_64-unknown-linux-musl/release/teamclaude] [--runs 3] [--quick] [--json out.json]
//
// Everything runs in a throwaway network namespace (compare/ns.sh): only loopback, fake accounts, a fake provider. The
// server under test is pinned to one core, as on the server it is meant for; provider and clients use other cores. Each
// run starts a fresh server and goes through the phases below in order, so the memory figures are those of one life:
// idle, small requests, streams, large bodies, and what remains after half a minute of rest.

import http from 'node:http';
import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, '..');
const argv = process.argv.slice(2);
const opt = (name, fallback) => { const i = argv.indexOf(name); return i < 0 ? fallback : argv[i + 1]; };
const has = (name) => argv.includes(name);

const PROVIDER_PORT = 9400;
const SERVER_PORT = 3456;
const quick = has('--quick');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ── The provider: quota headers, a JSON answer or 60 events 5 ms apart ──

function runProvider() {
  const reset = Math.floor(Date.now() / 1000) + 3600;
  const event = (type, data) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`;
  const usage = { input_tokens: 1200, cache_read_input_tokens: 90000, cache_creation_input_tokens: 800, output_tokens: 60 };
  const server = http.createServer((req, res) => {
    let size = 0; let stream = false;
    req.on('data', (c) => { if (!size) stream = c.includes('"stream":true'); size += c.length; });
    req.on('end', async () => {
      const headers = {
        'request-id': `req_${size}`,
        'anthropic-ratelimit-unified-status': 'allowed',
        'anthropic-ratelimit-unified-5h-utilization': '0.21', 'anthropic-ratelimit-unified-5h-reset': String(reset),
        'anthropic-ratelimit-unified-7d-utilization': '0.33', 'anthropic-ratelimit-unified-7d-reset': String(reset + 400000),
      };
      if (!req.url.startsWith('/v1/messages')) { res.writeHead(404, { 'content-type': 'application/json' }); res.end('{}'); return; }
      if (!stream) {
        res.writeHead(200, { ...headers, 'content-type': 'application/json' });
        res.end(JSON.stringify({ id: 'msg_1', type: 'message', role: 'assistant', model: 'claude-sonnet-4-5', content: [{ type: 'text', text: 'ok '.repeat(50) }], stop_reason: 'end_turn', usage }));
        return;
      }
      res.writeHead(200, { ...headers, 'content-type': 'text/event-stream' });
      res.write(event('message_start', { message: { id: 'msg_1', type: 'message', role: 'assistant', model: 'claude-sonnet-4-5', content: [], usage } }));
      res.write(event('content_block_start', { index: 0, content_block: { type: 'text', text: '' } }));
      for (let i = 0; i < 60 && !res.destroyed; i++) {
        res.write(event('content_block_delta', { index: 0, delta: { type: 'text_delta', text: 'some words of the answer '.repeat(3) } }));
        await sleep(5);
      }
      res.write(event('content_block_stop', { index: 0 }));
      res.write(event('message_delta', { delta: { stop_reason: 'end_turn' }, usage }));
      res.end(event('message_stop', {}));
    });
  });
  server.keepAliveTimeout = 120000;
  server.listen(PROVIDER_PORT, '127.0.0.1');
}

// ── The load ──

const agent = new http.Agent({ keepAlive: true, maxSockets: 256 });

/** One request: ms to the head's first body byte and to the end. */
function request(body, session) {
  return new Promise((done, fail) => {
    const started = performance.now(); let first = 0;
    const req = http.request({ host: '127.0.0.1', port: SERVER_PORT, path: '/v1/messages?beta=true', method: 'POST', agent,
      headers: { 'content-type': 'application/json', 'content-length': body.length, 'x-api-key': 'tc-bench', 'anthropic-version': '2023-06-01', 'x-claude-code-session-id': session } }, (res) => {
      res.on('data', () => { first ||= performance.now(); });
      res.on('end', () => (res.statusCode === 200 ? done({ first: first - started, total: performance.now() - started }) : fail(new Error(`status ${res.statusCode}`))));
      res.on('error', fail);
    });
    req.on('error', fail);
    req.end(body);
  });
}

/** A Claude Code request: system, tools and a conversation of tool calls and results of about `bytes`. */
function conversation(bytes, stream) {
  const messages = [{ role: 'user', content: [{ type: 'text', text: 'start' }] }];
  const chunk = 'const value = compute(input); // some source text, "quoted" and escaped\n'.repeat(28);
  for (let i = 0, size = 0; size < bytes; i++, size += chunk.length + 300) {
    messages.push({ role: 'assistant', content: [{ type: 'tool_use', id: `toolu_${i}`, name: 'Read', input: { file_path: `/src/file${i}.ts` } }] });
    messages.push({ role: 'user', content: [{ type: 'tool_result', tool_use_id: `toolu_${i}`, content: chunk }] });
  }
  return Buffer.from(JSON.stringify({ model: 'claude-sonnet-4-5', max_tokens: 4096, stream, system: [{ type: 'text', text: 'You are Claude Code.' }],
    metadata: { user_id: 'user_bench_account__session_00000000-0000-4000-8000-000000000000' }, messages }));
}

const uuid = (n) => `00000000-0000-4000-8000-${String(n).padStart(12, '0')}`;

async function load(total, parallel, body) {
  const times = []; let next = 0;
  await Promise.all(Array.from({ length: parallel }, async (_, lane) => {
    while (next < total) { next++; times.push(await request(body, uuid(lane))); }
  }));
  return times;
}

const percentile = (values, p) => { const v = [...values].sort((a, b) => a - b); return v[Math.min(v.length - 1, Math.floor(v.length * p))]; };

// ── One life of a server ──

function memory(pid) {
  const status = readFileSync(`/proc/${pid}/status`, 'utf8');
  const kb = (name) => +status.match(new RegExp(`^${name}:\\s+(\\d+)`, 'm'))[1] / 1024;
  return { rss: kb('VmRSS'), peak: kb('VmHWM') };
}

function cpuMs(pid) {
  const fields = readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ')[1].split(' ');
  return (+fields[11] + +fields[12]) * 10;
}

async function life(name, command) {
  const dir = `/mnt/bench-${name}-${Date.now()}`;
  mkdirSync(dir, { recursive: true });
  const year = Date.now() + 365 * 86400000;
  const config = {
    proxy: { port: SERVER_PORT, apiKey: 'tc-bench', usageHistory: true },
    upstream: `http://127.0.0.1:${PROVIDER_PORT}`, upstreamProxy: false, distributeSessions: true, autoUpdate: false, stormRamp: { enabled: false },
    accounts: Array.from({ length: 6 }, (_, i) => ({ id: uuid(100 + i), name: `a${i}@example.com`, type: 'oauth', accountUuid: uuid(200 + i), orgUuid: uuid(300 + i),
      accessToken: `fake-access-${i}`, refreshToken: `fake-refresh-${i}`, expiresAt: year })),
  };
  writeFileSync(`${dir}/config.json`, JSON.stringify(config));
  const child = spawn('taskset', ['-c', '0', ...command, 'server', '--headless'], {
    env: { PATH: process.env.PATH, HOME: dir, XDG_CONFIG_HOME: dir, TEAMCLAUDE_CONFIG: `${dir}/config.json`, TEAMCLAUDE_DISABLE_AUTOUPDATE: '1' }, stdio: ['ignore', 'pipe', 'pipe'] });
  let output = ''; for (const s of [child.stdout, child.stderr]) s.on('data', (c) => { output = (output + c).slice(-4000); });
  const started = performance.now();
  for (;;) {
    if (child.exitCode !== null) throw new Error(`${name} did not start:\n${output}`);
    try { const r = await fetch(`http://127.0.0.1:${SERVER_PORT}/teamclaude/status`, { headers: { 'x-api-key': 'tc-bench' } }); if (r.ok) { await r.arrayBuffer(); break; } } catch { /* not yet */ }
    await sleep(5);
  }
  const result = { startMs: performance.now() - started, phases: {} };
  const phase = async (label, total, parallel, body) => {
    const cpu = cpuMs(child.pid); const from = performance.now();
    const times = await load(total, parallel, body);
    const seconds = (performance.now() - from) / 1000;
    result.phases[label] = { requests: total, parallel, p50: percentile(times.map((t) => t.total), 0.5), p95: percentile(times.map((t) => t.total), 0.95),
      p99: percentile(times.map((t) => t.total), 0.99), first50: percentile(times.map((t) => t.first), 0.5), first95: percentile(times.map((t) => t.first), 0.95),
      perSecond: total / seconds, cpuMsPerRequest: (cpuMs(child.pid) - cpu) / total, ...memory(child.pid) };
  };
  try {
    await sleep(quick ? 1000 : 5000);
    result.idle = memory(child.pid);
    const n = quick ? 0.1 : 1;
    const small = conversation(4000, false);
    await load(200 * n, 4, small); // warm both up: JIT, connections
    await phase('small, one at a time', 2000 * n, 1, small);
    await phase('small, 32 in parallel', 10000 * n, 32, small);
    await phase('streams, 100 in parallel', 1000 * n, 100, conversation(60000, true));
    await phase('1 MB body, 16 in parallel', 600 * n, 16, conversation(1_000_000, true));
    await phase('8 MB body, 4 in parallel', 40 * n, 4, conversation(8_000_000, true));
    await sleep(quick ? 1000 : 30000);
    result.after = memory(child.pid);
  } finally {
    child.kill('SIGTERM'); await new Promise((r) => { child.exitCode !== null ? r() : child.once('exit', r); });
  }
  return result;
}

async function main() {
  const provider = spawn('taskset', ['-c', '4-7', process.execPath, fileURLToPath(import.meta.url), '--role', 'provider'], { stdio: 'inherit' });
  const versions = { node: [process.execPath, `${process.env.TC_SAMPLE}/src/index.js`], rust: [opt('--rust')] };
  const runs = +opt('--runs', '3'); const all = { node: [], rust: [] };
  try {
    for (let i = 0; i < runs; i++) for (const name of i % 2 ? ['rust', 'node'] : ['node', 'rust']) {
      all[name].push(await life(name, versions[name]));
      console.error(`${name}, run ${i + 1}: idle ${all[name].at(-1).idle.rss.toFixed(0)} MB, after ${all[name].at(-1).after.rss.toFixed(0)} MB, peak ${all[name].at(-1).after.peak.toFixed(0)} MB`);
    }
  } finally { provider.kill(); }
  const middle = (name, pick) => percentile(all[name].map(pick), 0.5);
  const row = (title, pick, digits = 1) => `| ${title} | ${middle('node', pick).toFixed(digits)} | ${middle('rust', pick).toFixed(digits)} | ${(middle('node', pick) / middle('rust', pick)).toFixed(1)}× |`;
  const out = ['| Memory, MB | Node | Rust | |', '|---|---:|---:|---:|', row('idle after start', (r) => r.idle.rss)];
  for (const label of Object.keys(all.node[0].phases)) out.push(row(`RSS after: ${label}`, (r) => r.phases[label].rss));
  out.push(row('after 30 s of rest', (r) => r.after.rss), row('peak of the whole run', (r) => r.after.peak), '', '| Time | Node | Rust | |', '|---|---:|---:|---:|', row('start to first answer, ms', (r) => r.startMs, 0));
  for (const label of Object.keys(all.node[0].phases)) {
    const streams = !label.startsWith('small'); const p = (k) => (r) => r.phases[label][k];
    out.push(row(`${label}: ${streams ? 'first byte' : 'whole answer'} p50, ms`, p(streams ? 'first50' : 'p50'), 2), row(`${label}: ${streams ? 'first byte p95' : 'p95'}, ms`, p(streams ? 'first95' : 'p95'), 2), row(`${label}: CPU per request, ms`, p('cpuMsPerRequest'), 2));
  }
  console.log(out.join('\n'));
  writeFileSync(opt('--json'), JSON.stringify(all, null, 1));
  process.exit(0);
}

if (opt('--role') === 'provider') runProvider();
else if (opt('--role') === 'main') await main();
else {
  const rust = resolve(opt('--rust', join(root, 'target/x86_64-unknown-linux-musl/release/teamclaude')));
  if (!existsSync(rust)) { console.error(`no binary at ${rust}; build it with scripts/build-release.sh`); process.exit(2); }
  const json = resolve(opt('--json', join(root, 'tmp/bench.json')));
  const child = spawn('unshare', ['--user', '--map-root-user', '--mount', '--net', '--pid', '--fork', '--kill-child', 'sh',
    join(root, 'compare/ns.sh'), String(process.getuid()), String(process.getgid()), process.env.HOME,
    process.execPath, fileURLToPath(import.meta.url), '--role', 'main', '--rust', rust, '--runs', opt('--runs', '3'), '--json', json, ...(quick ? ['--quick'] : [])],
  { stdio: 'inherit', env: { PATH: process.env.PATH, HOME: process.env.HOME, LANG: 'C.UTF-8', TC_SAMPLE: resolve(opt('--sample', join(root, 'tmp/node'))) } });
  child.on('exit', (code) => process.exit(code ?? 1));
}
