// What a scenario is written against: a fresh home, the program under test in it, the fake providers around it, and the record of
// everything that came out.

import { spawn } from 'node:child_process';
import { chmodSync, closeSync, existsSync, mkdirSync, openSync, readFileSync, readdirSync, realpathSync, rmSync, statSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import { dirname, join, relative } from 'node:path';
import { createHash } from 'node:crypto';
import { DatabaseSync } from 'node:sqlite';
import * as client from './client.mjs';
import { Normalizer, duration, renamed } from './normalize.mjs';
import { codexHeaders, quotaHeaders } from './provider.mjs';

export const PORT = 3456;
export const KEY = 'tc-proxy-key';
const ROOT = realpathSync('/mnt'); // the tmpfs of ns.sh; some systems keep the directory behind a link
export const HOME = `${ROOT}/home`;
const PAD = 30_000; // chosen moments fall on a half minute, so that "resets in 2h 1m" is the same at any time within the run

const registry = [];

/**
 * Define a scenario. `options`: `unordered` (requests run in parallel: requests and log lines are compared as sets; 'requests': only the
 * program itself asks for several things at once, so just what reaches the provider is), `fresh` (starts without a config; see
 * `renamed` in normalize.mjs),
 * `timeout` (ms, 60 s by default), `about` (one line for --list), `slow` (minutes; runs only when asked for).
 */
export function scenario(name, options, run) {
  if (typeof options === 'function') { run = options; options = {}; }
  if (registry.some((s) => s.name === name)) throw new Error(`duplicate scenario ${name}`);
  registry.push({ name, options, run });
}

export async function loadScenarios() {
  const dir = new URL('./scenarios/', import.meta.url);
  for (const f of readdirSync(dir).filter((n) => n.endsWith('.mjs')).sort()) await import(new URL(f, dir));
  return registry;
}

const idOf = (label) => label.replace(/[^0-9a-f]/g, (c) => (c.charCodeAt(0) % 16).toString(16)).padStart(12, '0').slice(-12);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sha = (b) => createHash('sha256').update(b).digest('hex').slice(0, 16);

export function writeFakes(node) {
  const bin = `${ROOT}/bin`;
  mkdirSync(bin, { recursive: true });
  const put = (name, text) => { writeFileSync(join(bin, name), text); chmodSync(join(bin, name), 0o755); };
  const call = (name) => `#!/bin/sh\nprintf '%s' "${name}" >> ${ROOT}/calls\nfor a in "$@"; do printf ' [%s]' "$a" >> ${ROOT}/calls; done\nprintf '\\n' >> ${ROOT}/calls\n`;
  put('systemctl', `${call('systemctl')}case "$*" in *is-active*) if [ -e ${ROOT}/unit-active ]; then echo active; else echo inactive; exit 3; fi;; esac\n`);
  put('loginctl', call('loginctl'));
  put('xdg-open', call('xdg-open'));
  put('npm', `${call('npm')}case "$*" in "root -g") echo ${ROOT}/npm;; esac\n`);
  // Claude Code: notes how it was started, and with FAKE_CLAUDE_ASK (or as the warmer starts it) sends one request where it is told to.
  put('claude', `#!${node}
const { appendFileSync } = require('node:fs');
const names = ['ANTHROPIC_BASE_URL', 'ANTHROPIC_API_KEY', 'HTTPS_PROXY', 'HTTP_PROXY', 'https_proxy', 'http_proxy', 'NO_PROXY', 'no_proxy', 'NODE_EXTRA_CA_CERTS', 'API_TIMEOUT_MS', 'TC_ACCT'];
const env = Object.fromEntries(names.filter((n) => process.env[n] !== undefined).map((n) => [n, process.env[n]]));
appendFileSync('${ROOT}/calls', 'claude ' + JSON.stringify({ args: process.argv.slice(2), env }) + '\\n');
const code = Number(process.env.FAKE_CLAUDE_EXIT || 0);
if (process.env.ANTHROPIC_BASE_URL && (process.argv.includes('--bare') || process.env.FAKE_CLAUDE_ASK)) {
  fetch(process.env.ANTHROPIC_BASE_URL + '/v1/messages', { method: 'POST', headers: { 'content-type': 'application/json', 'x-api-key': process.env.ANTHROPIC_API_KEY || '' }, body: JSON.stringify({ model: 'claude-haiku-5', max_tokens: 1, messages: [{ role: 'user', content: 'hi' }] }) })
    .then((r) => r.text()).then(() => process.exit(code), () => process.exit(7));
} else process.exit(code);
`);
}

export class Scene {
  /** @param {{ cmd: string[] }} side  the command of the implementation */
  constructor(def, side, provider, tools) {
    this.name = def.name;
    this.options = def.options;
    this.side = side;
    this.provider = provider;
    this.p = provider;
    this.tools = tools;
    /** The Node sample, whichever version is under test: for the scenarios where the two take turns on the same files. */
    this.node = tools.node;
    this.steps = {};
    this.logs = [];
    this.children = new Set();
    this.server = null;
    this.startedAt = Date.now();
    this.anchors = new Map();
    this.phases = [{ start: this.startedAt, end: Infinity }];
    this.booted = 0;
    /** The steps and logs the sample made in a scenario where the two take turns: `step <label>`, `log <n>`. */
    this.bySample = new Set();
    this.env = {
      PATH: `${ROOT}/bin`, HOME, USER: 'tc', LOGNAME: 'tc', SHELL: '/bin/bash', LANG: 'C.UTF-8', TZ: 'UTC', TERM: 'dumb', TMPDIR: `${ROOT}/tmp`,
      TEAMCLAUDE_DISABLE_AUTOUPDATE: '1', NODE_EXTRA_CA_CERTS: tools.caPath, SSL_CERT_FILE: tools.caPath, NODE_NO_WARNINGS: '1',
    };
    for (const d of ['home', 'tmp', 'out']) { rmSync(`${ROOT}/${d}`, { recursive: true, force: true }); mkdirSync(`${ROOT}/${d}`, { recursive: true }); }
    rmSync(`${ROOT}/calls`, { force: true });
    rmSync(`${ROOT}/unit-active`, { force: true });
    provider.reset();
  }

  // --- time ---------------------------------------------------------------------------------------------------------------

  /** The moment `offset` from the start of the scenario ('2h', '-10m'), in ms. The normaliser knows it by that name. */
  in(offset) {
    const at = Math.ceil(this.startedAt / 1000) * 1000 + duration(offset) + PAD;
    this.anchors.set(at, offset.startsWith('-') ? offset : `+${offset.replace(/^\+/, '')}`);
    return at;
  }
  /** The same in epoch seconds, as quota headers carry it. */
  sec(offset) { return this.in(offset) / 1000; }
  /** The same as an ISO string. */
  iso(offset) { return new Date(this.in(offset)).toISOString(); }
  /** Start a new phase: what happens from here on is told apart from what happened before. */
  mark() { const now = Date.now(); this.phases.at(-1).end = now; this.phases.push({ start: now, end: Infinity }); }

  // --- accounts and files -----------------------------------------------------------------------------------------------------

  oauth(label, over = {}) {
    return {
      id: `00000000-0000-4000-8000-${idOf(label)}`, name: label, type: 'oauth',
      accountUuid: `aaaaaaaa-0000-4000-8000-${idOf(label)}`, orgUuid: `bbbbbbbb-0000-4000-8000-${idOf(label)}`, orgName: `Org ${label}`,
      rateLimitTier: 'default_claude_max_20x', hasClaudeMax: true, hasClaudePro: false,
      accessToken: `sk-ant-oat01-${label}-1`, refreshToken: `sk-ant-ort01-${label}-1`, expiresAt: this.in('8h'), ...over,
    };
  }
  key(label, over = {}) { return { id: `00000000-0000-4000-8000-${idOf(label)}`, name: label, type: 'apikey', apiKey: `sk-ant-api03-${label}`, ...over }; }
  codex(label, over = {}) {
    return { id: `00000000-0000-4000-8000-${idOf(label)}`, name: label, type: 'oauth', provider: 'codex', accountId: `acct-${label}`, userId: `user-${label}`, accessToken: `codex-at-${label}-1`, refreshToken: `codex-rt-${label}-1`, expiresAt: this.in('8h'), ...over };
  }

  get configPath() { return `${HOME}/.config/teamclaude.json`; }
  get statePath() { return `${HOME}/.config/teamclaude.state.json`; }

  /** Write the config: the port and a proxy key, then `cfg` over it. */
  config(cfg = {}) {
    const { proxy, ...rest } = cfg;
    this.write(this.configPath, JSON.stringify({ proxy: { port: PORT, apiKey: KEY, ...proxy }, ...rest }, null, 2) + '\n', 0o600);
  }
  write(path, content, mode = 0o600) {
    const at = path.startsWith('~') ? HOME + path.slice(1) : path;
    mkdirSync(dirname(at), { recursive: true });
    writeFileSync(at, typeof content === 'string' || Buffer.isBuffer(content) ? content : JSON.stringify(content, null, 2) + '\n', { mode });
  }
  /** A text file of the home, for a record in the middle of a scenario; null when it is not there. */
  files(name) { try { return this.execText(readFileSync(join(HOME, name), 'utf8')).split('\n'); } catch { return null; } }
  /** The files below a directory of the home, with their permissions. */
  listing(name) {
    const out = {};
    const walk = (dir) => { for (const e of readdirSync(dir, { withFileTypes: true }).sort((a, b) => (a.name < b.name ? -1 : 1))) { const at = join(dir, e.name); if (e.isDirectory()) walk(at); else out[relative(HOME, at)] = (statSync(at).mode & 0o777).toString(8); } };
    walk(join(HOME, name));
    return out;
  }
  readJson(path = this.configPath) { return JSON.parse(readFileSync(path.startsWith('~') ? HOME + path.slice(1) : path, 'utf8')); }
  /** Change the config on disk, as an editor would. */
  edit(change) { const c = this.readJson(); change(c); this.write(this.configPath, c); }

  /** The answers of an account carry these quota headers from now on. */
  quota(label, q) { this.p.quota.set(label, quotaHeaders(q)); }
  codexQuota(label, q) { this.p.quota.set(label, codexHeaders(q)); }

  // --- the program under test ----------------------------------------------------------------------------------------------------

  #spawn(cmd, args, opts) {
    const child = spawn(cmd[0], [...cmd.slice(1), ...args], { detached: true, cwd: HOME, ...opts });
    this.children.add(child);
    child.exited = new Promise((r) => {
      child.once('error', (e) => r({ code: null, signal: null, error: e.code || e.message }));
      child.once('close', (code, signal) => r({ code, signal }));
    });
    child.exited.then(() => this.children.delete(child));
    return child;
  }

  /** Start the server and wait until it listens. A server which exits instead is recorded as the step `label`. */
  async start({ args = [], env = {}, label = null, cmd = this.side.cmd, port = PORT } = {}) {
    if (this.booted++) this.mark();
    const file = `${ROOT}/out/server-${this.logs.length}.log`;
    this.logs.push(file);
    if (cmd === this.node.cmd) this.bySample.add(`log ${this.logs.length - 1}`);
    // One descriptor for both streams keeps their order.
    const fd = openSync(file, 'a');
    const child = this.#spawn(cmd, ['server', '--headless', ...args], { env: { ...this.env, ...env }, stdio: ['ignore', fd, fd] });
    closeSync(fd);
    let gone = null;
    child.exited.then((x) => { gone = x; });
    const until = Date.now() + 30_000;
    for (;;) {
      if (gone) { this.record(label ?? 'server did not start', gone); return false; }
      if (await listening(port)) break;
      if (Date.now() > until) throw new Error('the server neither listens nor exits');
      await sleep(15);
    }
    this.server = child;
    const which = this.logs.length;
    child.exited.then((how) => { if (this.server === child && !child.stopping) { this.server = null; this.steps[`the server died (run ${which})`] = how; } });
    if (label) this.record(label, 'listening');
    return true;
  }

  /** Stop the server and record how it went. */
  async stop({ signal = 'SIGTERM', label = `exit ${this.logs.length}`, wait = true } = {}) {
    const child = this.server;
    if (!child) return;
    child.stopping = true;
    try { process.kill(child.pid, signal); } catch (e) { if (e.code !== 'ESRCH') throw e; } // gone already; its exit is recorded below
    if (!wait) return;
    let timedOut = false;
    const timer = setTimeout(() => { timedOut = true; kill(child); }, 40_000);
    const how = await child.exited;
    clearTimeout(timer);
    this.server = null;
    this.record(label, timedOut ? { ...how, timedOut } : how);
  }

  async restart(options) { await this.stop(); return this.start(options); }

  logText() { return this.logs.map((f) => readFileSync(f, 'utf8')).join(''); }

  /** Wait for a log line. A wait that fails is recorded, not thrown: it is a difference between the two versions. */
  async logged(re, ms = 15_000) {
    const until = Date.now() + ms;
    while (!re.test(this.logText())) {
      if (Date.now() > until) { this.steps[`never logged ${re}`] = true; return false; }
      await sleep(20);
    }
    return true;
  }

  async until(what, check, ms = 15_000) {
    const until = Date.now() + ms;
    for (;;) {
      if (await check()) return true;
      if (Date.now() > until) { this.steps[`never happened: ${what}`] = true; return false; }
      await sleep(25);
    }
  }

  /** Run a command of the program and record its exit code and output. */
  async cli(label, args, { env = {}, input = null, cmd = this.side.cmd, timeout = 40_000, quiet = false } = {}) {
    const step = quiet ? null : this.#place(label);
    if (cmd === this.node.cmd) this.bySample.add(`step ${step}`);
    const child = this.#spawn(cmd, args, { env: { ...this.env, ...env }, stdio: ['pipe', 'pipe', 'pipe'] });
    const out = [];
    const err = [];
    child.stdout.on('data', (c) => out.push(c));
    child.stderr.on('data', (c) => err.push(c));
    child.stdin.on('error', () => {});
    if (input !== undefined) child.stdin.end(input ?? '');
    const timer = setTimeout(() => { child.timedOut = true; kill(child); }, timeout);
    const how = await child.exited;
    clearTimeout(timer);
    const stdout = this.execText(Buffer.concat(out).toString('utf8'));
    const stderr = this.execText(Buffer.concat(err).toString('utf8'));
    const result = { ...how, ...(child.timedOut ? { timedOut: true } : {}), ...streamOf('stdout', stdout), ...streamOf('stderr', stderr) };
    if (step) this.steps[step] = result;
    return { ...how, stdout, stderr };
  }

  /**
   * A command which asks: `talk(say, output)` writes to its stdin and waits for its output. `output(re)` resolves with the match in
   * what came on either stream since the last one; when the command ends without it, the rest of the dialog is dropped.
   */
  async cliDialog(label, args, talk, { env = {}, timeout = 20_000 } = {}) {
    const child = this.#spawn(this.side.cmd, args, { env: { ...this.env, ...env }, stdio: ['pipe', 'pipe', 'pipe'] });
    const seenBy = { stdout: '', stderr: '' };
    let fresh = '';
    child.stdout.on('data', (c) => { seenBy.stdout += c; fresh += c; });
    child.stderr.on('data', (c) => { seenBy.stderr += c; fresh += c; });
    child.stdin.on('error', () => {});
    let how = null;
    child.exited.then((x) => { how = x; });
    const timer = setTimeout(() => { child.timedOut = true; kill(child); }, timeout);
    const ended = Symbol('ended');
    const output = async (re) => {
      for (;;) {
        const m = re.exec(fresh);
        if (m) { fresh = fresh.slice(m.index + m[0].length); return m; }
        if (how) throw ended;
        await sleep(15);
      }
    };
    try { await talk((text) => child.stdin.write(text), output); } catch (e) { if (e !== ended) throw e; }
    await child.exited;
    clearTimeout(timer);
    this.record(label, { ...how, ...(child.timedOut ? { timedOut: true } : {}), ...streamOf('stdout', this.execText(seenBy.stdout)), ...streamOf('stderr', this.execText(seenBy.stderr)) });
  }

  /** The path of the program itself reads `<exec>` in both versions. */
  execText(s) {
    let out = s;
    for (const command of [this.side.cmd, this.node.cmd]) {
      const cmd = command.map((c) => { try { return existsSync(c) ? realpathSync(c) : c; } catch { return c; } });
      const entry = command.at(-1);
      if (command.length > 1) {
        out = out.replaceAll(`"${cmd[0]}" "${entry}"`, '"<exec>"').replaceAll(cmd[0], '<runtime>').replaceAll(dirname(cmd[0]), '<exec dir>');
      }
      out = out.replaceAll(entry, '<exec>').replaceAll(cmd.at(-1), '<exec>').replaceAll(dirname(entry), '<exec dir>');
    }
    return out.replace(/(<exec dir>:)+/g, '<exec dir>:');
  }

  // --- requests --------------------------------------------------------------------------------------------------------------------

  /** Keep `value` as the step `label`; a label used again gets a number. */
  record(label, value) {
    this.steps[this.#place(label)] = value;
    return value;
  }

  /** Steps that run side by side keep the order in which they were begun. */
  #place(label) {
    let name = label;
    for (let n = 2; name in this.steps; n++) name = `${label} (${n})`;
    this.steps[name] = 'never ended';
    return name;
  }

  /** One request to the proxy, recorded under `label`. Options of client.request; `auth: true` sends the proxy key. */
  async req(label, o = {}) {
    const headers = { ...(o.auth ? { 'x-api-key': KEY } : {}), ...(o.tag ? { 'x-tag': o.tag } : {}), ...(o.headers || {}) };
    const step = this.#place(label);
    const r = await client.request({ ...o, headers });
    this.steps[step] = seen(r);
    return Object.assign(r, { json: () => { try { return JSON.parse(r.text()); } catch { return null; } } });
  }

  /** POST /v1/messages. `o.body` is merged over a small request; `o.session` names a Claude Code session. */
  ask(label, o = {}) { return this.req(label, this.asking(o)); }
  asking(o = {}) {
    const { body, session, model = 'claude-opus-5', stream, text = 'hi', ...rest } = o;
    return {
      method: 'POST', path: '/v1/messages', ...rest,
      headers: { 'anthropic-version': '2023-06-01', ...(session ? { 'x-claude-code-session-id': session } : {}), ...(o.headers || {}) },
      body: typeof body === 'string' || Buffer.isBuffer(body) ? body : { model, max_tokens: 16, ...(stream ? { stream: true } : {}), messages: [{ role: 'user', content: text }], ...(body || {}) },
    };
  }

  /** Read a control endpoint and record the answer. */
  get(label, path, o = {}) { return this.req(label, { path, auth: true, ...o }); }
  post(label, path, body, o = {}) { return this.req(label, { method: 'POST', path, auth: true, body, ...o }); }
  status(label = 'status') { return this.get(label, '/teamclaude/status'); }

  /** The status document, for a scenario's own use. */
  async peek(path = '/teamclaude/status') {
    const r = await client.request({ path, headers: { 'x-api-key': KEY } });
    try { return JSON.parse(r.text()); } catch { return null; }
  }

  // --- the record -----------------------------------------------------------------------------------------------------------------

  async finish(error) {
    if (this.server) { try { await this.stop(); } catch (e) { error ??= e; } }
    for (const c of this.children) kill(c);
    this.phases.at(-1).end = Date.now();
    await sleep(5);
    const doc = {
      steps: this.steps,
      requests: this.p.requests.map(cleanRequest),
      ...(this.p.tunnels.length ? { tunnels: this.p.tunnels } : {}),
      ...(existsSync(`${ROOT}/calls`) ? { calls: this.execText(readFileSync(`${ROOT}/calls`, 'utf8')).trimEnd().split('\n').map(jsonTail) } : {}),
      log: this.logs.map((f) => logLines(this.execText(readFileSync(f, 'utf8')))),
      files: this.#files(),
    };
    if (this.options.unordered) {
      const key = (r) => `${r.headers?.['x-tag'] ?? ''}|${r.path}|${r.account}|${JSON.stringify(r.body)}`;
      doc.requests.sort((a, b) => (key(a) < key(b) ? -1 : 1));
    }
    const n = new Normalizer({ start: this.startedAt, phases: this.phases, anchors: this.anchors }, { parallel: this.options.unordered === true });
    let out = n.value(doc);
    const sample = this.side.name.startsWith('node');
    const before = JSON.stringify(out);
    out = renamed(out, (kind, name) => sample || this.bySample.has(`${kind} ${name}`), this.options.fresh);
    if (JSON.stringify(out) !== before) n.fired.add('name');
    if (this.options.unordered === true) out.log = out.log.map((l) => l.sort());
    const escapes = this.p.escapes.filter((e) => !(this.options.unknownHosts || []).includes(e.to));
    return { doc: out, rules: [...n.fired], escapes, error: error ? String(error.stack || error) : null, ms: Date.now() - this.startedAt };
  }

  #files() {
    const out = {};
    const walk = (dir) => {
      for (const e of readdirSync(dir, { withFileTypes: true }).sort((a, b) => (a.name < b.name ? -1 : 1))) {
        const at = join(dir, e.name);
        if (e.isDirectory()) { walk(at); continue; }
        const name = relative(ROOT, at).replace(/\d{8}_\d{6}\.\d{3}_/, '<stamp>_').replace(/corrupt-\d+/, 'corrupt-<now>');
        out[name] = { mode: (statSync(at).mode & 0o777).toString(8), ...this.#content(at) };
      }
    };
    walk(HOME);
    walk(`${ROOT}/tmp`);
    return out;
  }

  #content(path) {
    if (/\.(db)(\.corrupt-\d+)?$/.test(path)) return dumpDb(path);
    const buf = readFileSync(path);
    if (/teamclaude-(ca|leaf)\.(pem|key)$/.test(path)) return { pem: buf.toString().match(/-----BEGIN [^-]+-----/g) };
    const text = this.execText(buf.toString('utf8'));
    if (path.endsWith('.json')) return parsed(text);
    if (buf.length > 200_000) return { large: buf.length, sha256: sha(buf) };
    const lines = text.split('\n').map((l) => l.replace(/^\d\d:\d\d:\d\d {2}/, '<clock>  '));
    return { text: path.endsWith('-crash.log') ? withoutStacks(lines) : lines };
  }
}

function kill(child) { try { process.kill(-child.pid, 'SIGKILL'); } catch { /* gone */ } }

function listening(port) {
  return new Promise((resolve) => {
    const s = net.connect({ host: '127.0.0.1', port });
    s.once('connect', () => { s.destroy(); resolve(true); });
    s.once('error', () => resolve(false));
  });
}

/** JSON with a note of how it was printed: 'compact', 'pretty' (two spaces) or, when it is neither, the text itself. */
export function parsed(text) {
  let json;
  try { json = JSON.parse(text); } catch { return { text: text.split('\n') }; }
  const body = text.replace(/\n$/, '');
  const format = body === JSON.stringify(json) ? 'compact' : body === JSON.stringify(json, null, 2) ? 'pretty' : `other: ${text}`;
  return { json, format: text === body ? format : `${format}, newline` };
}

function streamOf(name, text) {
  if (!text) return {};
  if (/^\s*[[{]/.test(text)) { const p = parsed(text); if (p.json) return { [name]: p }; }
  return { [name]: withoutStacks(text.split('\n')) };
}

/**
 * The frames of a stack are Node's own; the message above them is the program's. An error printed as an object has its fields behind
 * the last frame, `{ … }` over several lines: they are the inspector's too.
 */
function withoutStacks(lines) {
  let inFields = false;
  return lines.filter((l) => {
    if (inFields) { inFields = l !== '}'; return false; }
    if (!/^ {4}at /.test(l)) return true;
    inFields = l.endsWith(' {');
    return false;
  });
}

function logLines(text) {
  const lines = text.split('\n');
  if (lines.at(-1) === '') lines.pop();
  // With --activity-log on a descriptor of ours the lines begin with the time of day.
  return withoutStacks(lines).map((l) => l.replace(/^\d\d:\d\d:\d\d {2}/, '<clock>  '));
}

function jsonTail(line) {
  const m = /^(claude) (\{.*\})$/.exec(line);
  return m ? { [m[1]]: JSON.parse(m[2]) } : line;
}

export function cleanRequest(r) {
  if (!r.headers) return r;
  const { headers, compact, ...rest } = r;
  const h = {};
  for (const k of Object.keys(headers).sort()) {
    if (k === 'connection' && String(headers[k]).toLowerCase() === 'keep-alive') continue;
    if (k === 'content-length') continue;
    h[k] = headers[k];
  }
  return { ...rest, headers: h, ...(compact === false ? { format: 'not compact' } : {}) };
}

/** What a client saw of an answer. */
export function seen(r) {
  if (r.connectError) return { connectError: r.connectError };
  const out = {};
  if (r.head) {
    out.status = r.head.status;
    if (r.head.reason !== null) out.reason = r.head.reason;
    const headers = {};
    for (const [name, value] of [...r.head.headers].sort((a, b) => (a[0].toLowerCase() < b[0].toLowerCase() ? -1 : 1))) {
      const k = name.toLowerCase();
      if (k === 'date' || k === 'transfer-encoding') continue;
      if (k === 'content-length') { if (r.complete && r.framing === 'length' && Number(value) !== r.body.length) headers[k] = `${value}, but ${r.body.length} came`; continue; }
      if (k === 'connection' && value.toLowerCase() === 'keep-alive') continue;
      headers[k] = k in headers ? [].concat(headers[k], value) : value;
    }
    out.headers = headers;
    out.framing = r.framing;
  } else out.noAnswer = true;
  if (r.body?.length) Object.assign(out, bodyOf(r.body, out.headers?.['content-type']));
  if (r.timedOut) out.timedOut = true;
  else if (r.head && !r.complete && r.framing !== 'upgrade') out.truncated = true;
  if (r.socketError && r.socketError !== 'EPIPE' && !r.complete) out.socketError = r.socketError;
  if (r.error) out.error = r.error;
  return out;
}

function bodyOf(buf, type = '') {
  if (buf.length > 60_000) return { body: { large: buf.length, sha256: sha(buf) } };
  const text = buf.toString('utf8');
  if (/event-stream/.test(type) || /^(event|data): /.test(text)) return { stream: text.split('\n') };
  if (/^\s*[[{"]/.test(text)) { const p = parsed(text); if (p.json !== undefined) return p; }
  return { body: text.split('\n') };
}

function dumpDb(path) {
  let db;
  try {
    db = new DatabaseSync(path, { readOnly: true });
    const schema = db.prepare("SELECT type, name, sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name").all().map((r) => ({ ...r }));
    const tables = {};
    for (const { type, name } of schema) if (type === 'table') tables[name] = db.prepare(`SELECT * FROM "${name}"`).all().map((r) => ({ ...r }));
    return { version: db.prepare('PRAGMA user_version').get().user_version, schema: schema.map((s) => ({ ...s, sql: s.sql?.replace(/\s+/g, ' ') })), tables };
  } catch (e) { return { unreadable: e.message }; } finally { db?.close(); }
}

export { client, sleep, ROOT };
