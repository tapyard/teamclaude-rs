// The imitation of everything the proxy talks to: DNS, the Anthropic, ChatGPT, third-party, npm and GitHub hosts, and the HTTP and
// SOCKS proxies in front of them. It runs inside the namespace ns.sh makes, so the real host names and ports are used and
// nothing has to be redirected in the program under test.
//
// What arrives is recorded exactly; what is answered comes from the first matching rule of the scenario (`on`), or from the default
// answers below, which are those of a healthy provider.

import dgram from 'node:dgram';
import http from 'node:http';
import https from 'node:https';
import net from 'node:net';
import { createHash } from 'node:crypto';

/** Name → address. Every address is on loopback inside the namespace; they differ so that a wrong destination shows. */
export const HOSTS = {
  'api.anthropic.com': '198.18.0.1',
  'platform.claude.com': '198.18.0.2',
  'claude.ai': '198.18.0.3',
  'chatgpt.com': '198.18.0.4',
  'auth.openai.com': '198.18.0.5',
  'ab.chatgpt.com': '198.18.0.6',
  'registry.npmjs.org': '198.18.0.7',
  'api.github.com': '198.18.0.8',
  'github.com': '198.18.0.12',
  'release-assets.githubusercontent.com': '198.18.0.40',
  'index.crates.io': '198.18.0.41',
  'static.crates.io': '198.18.0.42',
  'api.ipify.org': '198.18.0.9',
  'www.callback.net': '198.18.0.10',
  'api.sx.org': '198.18.0.11',
  'backend.test': '198.18.1.1', // a third-party API, plain HTTP and HTTPS
  'relay.test': '198.18.1.2', // another one
  'plain.test': '198.18.1.3', // an unrelated site reached through the forward proxy
  'refused.test': '198.18.1.9', // resolves; the scenario uses a port on it where nothing listens
  'loop.test': '127.0.0.1', // a public name for a loopback address (DNS rebinding)
  'api.deepseek.com': '198.18.1.4',
  'api.z.ai': '198.18.1.5',
  'api.moonshot.ai': '198.18.1.6',
  'api.kimi.com': '198.18.1.7',
  'nano-gpt.com': '198.18.1.8',
  'proxy.test': '198.18.2.1', // HTTP CONNECT proxy, 3128
  'socks.test': '198.18.2.2', // SOCKS4/4a/5/5h proxy, 1080
};

const sha = (buf) => createHash('sha256').update(buf).digest('hex').slice(0, 16);

/** The account a credential belongs to: `sk-ant-oat01-<label>-<generation>`, `sk-ant-api03-<label>`, `codex-at-<label>-<gen>`. */
export function credentialLabel(value) {
  const m = /(?:sk-ant-(?:oat01|ort01|api03|admin01)|codex-(?:at|rt)|sk-third)-([a-z0-9]+?)(?:-(\d+))?$/.exec(String(value ?? ''));
  return m ? { label: m[1], gen: m[2] ? Number(m[2]) : null } : null;
}

export class Provider {
  constructor({ key, cert }) {
    this.tls = { key, cert };
    this.sockets = new Set();
    this.reset();
  }

  /** Forget the previous scenario. */
  reset() {
    this.rules = [];
    this.requests = [];
    this.tunnels = [];
    this.escapes = [];
    this.lookups = [];
    this.gates = new Map();
    this.quota = new Map(); // label → headers added to its successful answers
    this.usage = new Map(); // label → answer of /api/oauth/usage or wham/usage
    this.profiles = new Map(); // label → answer of /api/oauth/profile
    this.generation = new Map(); // label → last generation of its tokens
    this.expiresIn = 28800;
    this.proxyAuth = null;
    this.proxyMode = null;
    this.deaf = false; // the name server says nothing
    this.viaPorts = new Map();
    this.counts = {};
    for (const s of this.sockets) s.destroy();
    this.sockets.clear();
  }

  async start() {
    this.dns = dgram.createSocket('udp4');
    this.dns.on('message', (msg, from) => this.#answerDns(msg, from));
    await new Promise((r) => this.dns.bind(53, '0.0.0.0', r));

    this.raw = new Map(); // TCP sockets by the port of the other end: the only place where a TLS connection can be reset
    const track = (s) => { this.sockets.add(s); const port = s.remotePort; this.raw.set(port, s); s.on('close', () => { this.sockets.delete(s); if (this.raw.get(port) === s) this.raw.delete(port); }); s.on('error', () => {}); };
    this.servers = [];
    const listen = (server, port) => {
      server.on('connection', (s) => {
        track(s);
        const to = s.localAddress?.replace(/^::ffff:/, '');
        if (!Object.values(HOSTS).includes(to)) this.escapes.push({ kind: 'connect', to: `${to}:${port}` });
      });
      this.servers.push(server);
      return new Promise((resolve, reject) => server.once('error', reject).listen(port, '0.0.0.0', resolve));
    };
    const handler = (scheme, port) => (req, res) => { this.#serve(scheme, port, req, res).catch((e) => { this.requests.push({ harnessError: String(e?.stack || e) }); res.destroy(); }); };
    for (const [scheme, port] of [['https', 443], ['http', 80], ['http', 8080]]) {
      const server = scheme === 'https'
        ? https.createServer({ ...this.tls, ALPNProtocols: ['http/1.1'], keepAliveTimeout: 60_000 }, handler(scheme, port))
        : http.createServer({ keepAliveTimeout: 60_000 }, handler(scheme, port));
      server.on('upgrade', (req, socket, head) => this.#upgrade(scheme, port, req, socket, head));
      server.on('tlsClientError', (err) => { if (err.code !== 'ECONNRESET') this.requests.push({ tlsClientError: err.code || err.message }); });
      await listen(server, port);
    }
    await listen(net.createServer((s) => this.#httpProxy(s)), 3128);
    await listen(net.createServer((s) => this.#socks(s)), 1080);
  }

  /**
   * Answer matching requests with `reply`: an answer (see #send) or a function of the recorded request returning one.
   * `match`: { host, path (string prefix-free, or RegExp), method, account, stream, tag }. Later rules win. `times` limits a rule.
   */
  on(match, reply, times = Infinity) {
    this.rules.unshift({ match, reply, left: times });
    return this;
  }

  open(name) { this.#gate(name).open(); }

  /** Resolves when the named gate has been reached by an answer. */
  reached(name) { return this.#gate(name).reached; }

  #gate(name) {
    let g = this.gates.get(name);
    if (!g) {
      g = {};
      g.passed = new Promise((r) => { g.open = r; });
      g.reached = new Promise((r) => { g.reach = r; });
      this.gates.set(name, g);
    }
    return g;
  }

  /** Resolves when `n` recorded requests satisfy `pred`; false after `ms`. */
  async arrived(n, pred = () => true, ms = 15_000) {
    const until = Date.now() + ms;
    while (this.requests.filter(pred).length < n) {
      if (Date.now() > until) return false;
      await new Promise((r) => setTimeout(r, 10));
    }
    return true;
  }

  // --- HTTP ---------------------------------------------------------------------------------------------------------------

  #record(scheme, port, req, bodyBuf) {
    const host = String(req.headers.host ?? '');
    const headers = {};
    for (let i = 0; i < req.rawHeaders.length; i += 2) {
      const k = req.rawHeaders[i].toLowerCase();
      headers[k] = k in headers ? [].concat(headers[k], req.rawHeaders[i + 1]) : req.rawHeaders[i + 1];
    }
    const text = bodyBuf.toString('utf8');
    let body = null;
    if (bodyBuf.length) {
      try { body = JSON.parse(text); } catch { body = text; }
      if (bodyBuf.length > 20_000) body = { large: bodyBuf.length, sha256: sha(bodyBuf) };
    }
    const cred = credentialLabel(String(headers.authorization ?? '').replace(/^Bearer /i, '')) || credentialLabel(headers['x-api-key']);
    const via = this.viaPorts.get(req.socket.remotePort);
    return {
      to: `${scheme}://${host}${host.includes(':') || [80, 443].includes(port) ? '' : `:${port}`}`,
      ...(via ? { via } : {}),
      method: req.method, path: req.url, account: cred?.label ?? null, headers, body,
      ...(bodyBuf.length && typeof body === 'object' ? { compact: JSON.stringify(body) === text } : {}),
    };
  }

  #match(rule, rec) {
    if (rule.left <= 0) return false;
    const m = rule.match;
    const host = rec.to.replace(/^\w+:\/\//, '').replace(/:\d+$/, '');
    const path = rec.path.split('?')[0];
    if (m.host && m.host !== host) return false;
    if (m.path && !(m.path instanceof RegExp ? m.path.test(rec.path) : m.path === path)) return false;
    if (m.method && m.method !== rec.method) return false;
    if (m.account && m.account !== rec.account) return false;
    if (m.tag && m.tag !== tagOf(rec)) return false;
    if (m.stream != null && m.stream !== (rec.body?.stream === true)) return false;
    return true;
  }

  async #serve(scheme, port, req, res) {
    const chunks = [];
    let aborted = false;
    try { for await (const c of req) chunks.push(c); } catch { aborted = true; }
    const rec = this.#record(scheme, port, req, Buffer.concat(chunks));
    this.requests.push(rec);
    if (aborted) { rec.answered = 'nothing: the request never ended'; return; }
    const rule = this.rules.find((r) => this.#match(r, rec));
    if (rule) rule.left -= 1;
    const spec = rule ? (typeof rule.reply === 'function' ? await rule.reply(rec, this) : rule.reply) : null;
    const answer = spec ?? this.#default(rec);
    rec.answered = answer.hang ? 'nothing' : answer.reset ? 'reset' : answer.status ?? 200;
    await this.#send(req, res, answer, rec);
  }

  /**
   * An answer: { status, reason, headers, json | body | sse, before, reset, hang }.
   * `before` names a gate to wait for before the head; `reset` closes the socket without an answer; `hang` never answers. `sse` is a
   * list of { event, data }, raw strings, { gate }, { sleep } and { cut: true } (close in the middle).
   */
  async #send(req, res, a, rec) {
    if (a.before) { const g = this.#gate(a.before); g.reach(); await g.passed; }
    if (a.delay) await new Promise((r) => setTimeout(r, a.delay));
    if (a.reset) { this.raw.get(req.socket.remotePort)?.resetAndDestroy(); return; }
    if (a.hang) { await new Promise((r) => res.on('close', r)); rec.clientClosed = true; return; }
    const headers = { ...(a.headers || {}) };
    const parts = a.sse ?? a.parts;
    let body = null;
    if (a.json !== undefined) { headers['content-type'] ??= 'application/json'; body = Buffer.from(JSON.stringify(a.json)); }
    else if (a.body !== undefined) body = Buffer.from(a.body);
    if (a.sse) headers['content-type'] ??= 'text/event-stream; charset=utf-8';
    for (const [k, v] of Object.entries(headers)) if (v === null || v === undefined) delete headers[k];
    if (body && a.chunked !== true) headers['content-length'] = String(a.length ?? body.length);
    const flat = Object.entries(headers).flatMap(([k, v]) => (Array.isArray(v) ? v.flatMap((x) => [k, x]) : [k, String(v)]));
    if (a.reason) res.writeHead(a.status ?? 200, a.reason, flat); else res.writeHead(a.status ?? 200, flat);
    if (!parts) { res.end(req.method === 'HEAD' ? undefined : body ?? undefined); return; }
    res.flushHeaders();
    let closed = false;
    res.on('close', () => { closed = !res.writableFinished; });
    for (const p of parts) {
      if (closed) break;
      if (p.gate) { const g = this.#gate(p.gate); g.reach(); await Promise.race([g.passed, new Promise((r) => res.on('close', r))]); continue; }
      if (p.sleep) { await new Promise((r) => setTimeout(r, p.sleep)); continue; }
      if (p.cut) {
        // What was written has to be on the wire before the cut, or the reader may lose it together with the connection.
        for (let i = 0; i < 100 && res.writableLength > 0; i++) await new Promise((r) => setTimeout(r, 10));
        await new Promise((r) => setTimeout(r, 60));
        req.socket.destroy();
        return;
      }
      if (p.untilClosed) { await new Promise((r) => (closed || res.destroyed ? r() : res.on('close', r))); rec.clientClosed = true; return; }
      res.write(typeof p === 'string' ? p : p.raw ?? sseText(p));
    }
    if (closed) rec.clientClosed = true; else res.end();
  }

  #upgrade(scheme, port, req, socket, head) {
    const rec = this.#record(scheme, port, req, Buffer.alloc(0));
    rec.upgrade = true;
    this.requests.push(rec);
    const rule = this.rules.find((r) => this.#match(r, rec));
    const a = rule ? (typeof rule.reply === 'function' ? rule.reply(rec, this) : rule.reply) : null;
    if (a?.status && a.status !== 101) {
      rec.answered = a.status;
      const extra = Object.entries(a.headers || {}).map(([k, v]) => `${k}: ${v}\r\n`).join('');
      socket.end(`HTTP/1.1 ${a.status} ${http.STATUS_CODES[a.status]}\r\n${extra}content-length: ${(a.body ?? '').length}\r\n\r\n${a.body ?? ''}`);
      return;
    }
    rec.answered = 101;
    rec.frames = '';
    const accept = createHash('sha1').update(`${req.headers['sec-websocket-key']}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest('base64');
    const extra = Object.entries(a?.headers || {}).map(([k, v]) => `${k}: ${v}\r\n`).join('');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n${extra}\r\nhello;`);
    const got = (c) => { rec.frames += c.toString('latin1'); socket.write(`echo:${c.toString('latin1')}`); };
    if (head.length) got(head);
    socket.on('data', got);
    socket.on('error', () => {});
  }

  // --- the healthy provider -----------------------------------------------------------------------------------------------

  #default(rec) {
    const host = rec.to.replace(/^\w+:\/\//, '').replace(/:\d+$/, '');
    const path = rec.path.split('?')[0];
    const label = rec.account ?? 'none';
    if (host === 'platform.claude.com' && path === '/v1/oauth/token') return this.tokens(rec, 'sk-ant-oat01', 'sk-ant-ort01');
    if (host === 'auth.openai.com' && path === '/oauth/token') return this.tokens(rec, 'codex-at', 'codex-rt');
    if (path === '/v1/oauth/token') return this.tokens(rec, 'sk-ant-oat01', 'sk-ant-ort01');
    if (path === '/api/oauth/profile') return { json: this.profiles.get(label) ?? profileOf(label) };
    if (path === '/api/oauth/usage') return { json: this.usage.get(label) ?? { five_hour: null, seven_day: null } };
    if (path === '/backend-api/wham/usage') return { json: this.usage.get(label) ?? { plan_type: 'plus' } };
    if (path === '/backend-api/wham/rate-limit-reset-credits') return { json: { available_count: 0, credits: [] } };
    if (path.endsWith('/v1/messages') && rec.method === 'POST') return this.message(rec);
    if (path.endsWith('/v1/messages/count_tokens')) return { headers: this.#head(rec), json: { input_tokens: 42 } };
    if (path === '/v1/models') return { headers: this.#head(rec), json: { data: [{ type: 'model', id: 'claude-opus-5', display_name: 'Claude Opus 5' }], has_more: false, first_id: 'claude-opus-5', last_id: 'claude-opus-5' } };
    if (path.startsWith('/backend-api/codex/responses')) return this.codexResponse(rec);
    if (host === 'registry.npmjs.org') return { json: { name: '@karpeleslab/teamclaude', 'dist-tags': { latest: '1.1.34' } } };
    if (host === 'api.ipify.org') return { headers: { 'content-type': 'text/plain' }, body: '203.0.113.7' };
    return { status: 404, headers: this.#head(rec), json: { type: 'error', error: { type: 'not_found_error', message: `fake provider: no answer for ${rec.method} ${rec.path}` } } };
  }

  #head(rec) {
    return { 'request-id': `req_${idOf(rec, this)}`, ...(this.quota.get(rec.account) || {}) };
  }

  /** The default completion, `over` merged over the answer. */
  message(rec, over = {}) {
    const id = idOf(rec, this);
    const model = rec.body?.model ?? 'unknown';
    const usage = { input_tokens: 11, cache_creation_input_tokens: 3, cache_read_input_tokens: 7, output_tokens: 5 };
    const text = `served by ${rec.account}`;
    if (rec.body?.stream !== true) {
      return { headers: this.#head(rec), json: { id: `msg_${id}`, type: 'message', role: 'assistant', model, content: [{ type: 'text', text }], stop_reason: 'end_turn', stop_sequence: null, usage }, ...over };
    }
    return { headers: this.#head(rec), sse: messageEvents({ id: `msg_${id}`, model, text, usage }), ...over };
  }

  codexResponse(rec, over = {}) {
    const id = idOf(rec, this);
    const model = rec.body?.model ?? 'unknown';
    const usage = { input_tokens: 21, input_tokens_details: { cached_tokens: 8 }, output_tokens: 9, output_tokens_details: { reasoning_tokens: 2 }, total_tokens: 30 };
    const response = { id: `resp_${id}`, object: 'response', model, status: 'in_progress' };
    const done = { ...response, status: 'completed', output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: `served by ${rec.account}` }] }], usage };
    if (rec.body?.stream !== true) return { headers: this.#head(rec), json: done, ...over };
    return {
      headers: this.#head(rec),
      sse: [
        { event: 'response.created', data: { type: 'response.created', response } },
        { event: 'response.output_text.delta', data: { type: 'response.output_text.delta', delta: `served by ${rec.account}` } },
        { event: 'response.completed', data: { type: 'response.completed', response: done } },
      ],
      ...over,
    };
  }

  /** The token endpoint: the next generation of the account the refresh token names. */
  tokens(rec, at, rt) {
    const body = typeof rec.body === 'string' ? Object.fromEntries(new URLSearchParams(rec.body)) : rec.body ?? {};
    const was = credentialLabel(body.refresh_token);
    const label = was?.label ?? 'new';
    const gen = Math.max(this.generation.get(label) ?? 0, was?.gen ?? 0) + 1;
    this.generation.set(label, gen);
    rec.account = label;
    return { json: { token_type: 'Bearer', access_token: `${at}-${label}-${gen}`, expires_in: this.expiresIn, refresh_token: `${rt}-${label}-${gen}`, scope: 'user:inference user:profile' } };
  }

  // --- DNS ----------------------------------------------------------------------------------------------------------------

  #answerDns(msg, from) {
    if (this.deaf) return;
    const labels = [];
    let at = 12;
    while (at < msg.length && msg[at] !== 0) { labels.push(msg.toString('latin1', at + 1, at + 1 + msg[at])); at += msg[at] + 1; }
    const type = msg.readUInt16BE(at + 1);
    const name = labels.join('.').toLowerCase();
    const ip = HOSTS[name];
    const question = msg.subarray(12, at + 5);
    const head = Buffer.alloc(12);
    msg.copy(head, 0, 0, 2);
    head.writeUInt16BE(ip ? 0x8180 : 0x8183, 2);
    head.writeUInt16BE(1, 4);
    let answer = Buffer.alloc(0);
    if (ip && type === 1) {
      head.writeUInt16BE(1, 6);
      answer = Buffer.concat([Buffer.from([0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 1, 0, 4]), Buffer.from(ip.split('.').map(Number))]);
    }
    if (type === 1 || !ip) this.lookups.push(name);
    if (!ip && !name.endsWith('.invalid') && !this.escapes.some((e) => e.to === name)) this.escapes.push({ kind: 'lookup', to: name });
    this.dns.send(Buffer.concat([head, question, answer]), from.port, from.address);
  }

  // --- outgoing proxies ----------------------------------------------------------------------------------------------------

  #connectOn(target, port, record, ready, failed) {
    const ip = net.isIP(target) ? target : HOSTS[target];
    if (!ip) { failed(); return; }
    let connected = false;
    const up = net.connect({ host: ip, port });
    up.once('connect', () => { connected = true; this.viaPorts.set(up.localPort, record.via); ready(up); });
    up.on('error', () => { if (!connected) failed(); });
    this.sockets.add(up);
    up.on('close', () => this.sockets.delete(up));
  }

  #join(a, b) {
    a.pipe(b); b.pipe(a);
    a.on('close', () => b.destroy()); b.on('close', () => a.destroy());
    a.on('error', () => b.destroy()); b.on('error', () => a.destroy());
  }

  #httpProxy(sock) {
    let buf = Buffer.alloc(0);
    const onData = (c) => {
      buf = Buffer.concat([buf, c]);
      const end = buf.indexOf('\r\n\r\n');
      if (end < 0) return;
      sock.off('data', onData);
      sock.pause();
      const [line, ...rest] = buf.toString('latin1', 0, end).split('\r\n');
      const auth = rest.find((h) => /^proxy-authorization:/i.test(h))?.split(':').slice(1).join(':').trim();
      const [method, target] = line.split(' ');
      const user = auth ? Buffer.from(auth.replace(/^Basic /i, ''), 'base64').toString() : null;
      const rec = { via: 'http', method, target, auth: user, headers: rest.map((h) => h.toLowerCase()).filter((h) => !h.startsWith('proxy-authorization')).sort() };
      this.tunnels.push(rec);
      if (this.proxyMode === 'refuse' || (this.proxyAuth && this.proxyAuth !== user)) { rec.answer = 407; sock.end('HTTP/1.1 407 Proxy Authentication Required\r\n\r\n'); return; }
      const i = target.lastIndexOf(':');
      this.#connectOn(target.slice(0, i).replace(/^\[|\]$/g, ''), Number(target.slice(i + 1)), rec, (up) => {
        rec.answer = 200;
        sock.write('HTTP/1.1 200 Connection established\r\n\r\n');
        const left = buf.subarray(end + 4);
        if (left.length) up.write(left);
        this.#join(sock, up);
        sock.resume();
      }, () => { rec.answer = 502; sock.end('HTTP/1.1 502 Bad Gateway\r\n\r\n'); });
    };
    sock.on('data', onData);
  }

  #socks(sock) {
    let buf = Buffer.alloc(0);
    let wake = () => {};
    const onData = (c) => { buf = Buffer.concat([buf, c]); wake(); };
    sock.on('data', onData);
    const take = async (n) => {
      while (buf.length < n) await new Promise((r, x) => { wake = r; sock.once('close', () => x(new Error('closed'))); });
      const out = buf.subarray(0, n); buf = buf.subarray(n); return out;
    };
    const cstring = async () => { let s = ''; for (;;) { const [b] = await take(1); if (!b) return s; s += String.fromCharCode(b); } };
    const go = (rec, target, port, ok, no) => this.#connectOn(target, port, rec, (up) => {
      rec.answer = 'ok';
      sock.off('data', onData);
      sock.write(ok);
      if (buf.length) up.write(buf);
      this.#join(sock, up);
    }, () => { rec.answer = 'refused'; sock.end(no); });
    (async () => {
      const [version] = await take(1);
      if (version === 4) {
        await take(1);
        const port = (await take(2)).readUInt16BE();
        const ip = await take(4);
        const user = await cstring();
        const named = ip[0] === 0 && ip[1] === 0 && ip[2] === 0 && ip[3] !== 0;
        const target = named ? await cstring() : [...ip].join('.');
        const rec = { via: named ? 'socks4a' : 'socks4', target: `${target}:${port}`, auth: user || null };
        this.tunnels.push(rec);
        go(rec, target, port, Buffer.from([0, 0x5a, 0, 0, 0, 0, 0, 0]), Buffer.from([0, 0x5b, 0, 0, 0, 0, 0, 0]));
        return;
      }
      const [n] = await take(1);
      const methods = [...await take(n)];
      let auth = null;
      const rec = { via: 'socks5', methods };
      this.tunnels.push(rec);
      if (this.proxyAuth) {
        if (!methods.includes(2)) { rec.answer = 'no method'; sock.end(Buffer.from([5, 0xff])); return; }
        sock.write(Buffer.from([5, 2]));
        await take(1);
        const user = (await take((await take(1))[0])).toString();
        const pass = (await take((await take(1))[0])).toString();
        auth = `${user}:${pass}`;
        rec.auth = auth;
        if (auth !== this.proxyAuth) { rec.answer = 'bad credentials'; sock.end(Buffer.from([1, 1])); return; }
        sock.write(Buffer.from([1, 0]));
      } else sock.write(Buffer.from([5, 0]));
      const [, , , atyp] = await take(4);
      const target = atyp === 3 ? (await take((await take(1))[0])).toString() : atyp === 1 ? [...await take(4)].join('.') : (await take(16)).toString('hex');
      const port = (await take(2)).readUInt16BE();
      rec.target = `${target}:${port}`;
      rec.atyp = atyp;
      go(rec, target, port, Buffer.from([5, 0, 0, 1, 0, 0, 0, 0, 0, 0]), Buffer.from([5, 5, 0, 1, 0, 0, 0, 0, 0, 0]));
    })().catch(() => sock.destroy());
  }
}

export function sseText({ event, data }) {
  return `${event ? `event: ${event}\n` : ''}data: ${typeof data === 'string' ? data : JSON.stringify(data)}\n\n`;
}

export function messageEvents({ id = 'msg_x', model = 'claude-opus-5', text = 'hello', usage = { input_tokens: 11, output_tokens: 5 } } = {}) {
  return [
    { event: 'message_start', data: { type: 'message_start', message: { id, type: 'message', role: 'assistant', model, content: [], stop_reason: null, stop_sequence: null, usage: { ...usage, output_tokens: 1 } } } },
    { event: 'content_block_start', data: { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } } },
    { event: 'ping', data: { type: 'ping' } },
    { event: 'content_block_delta', data: { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } } },
    { event: 'content_block_stop', data: { type: 'content_block_stop', index: 0 } },
    { event: 'message_delta', data: { type: 'message_delta', delta: { stop_reason: 'end_turn', stop_sequence: null }, usage: { output_tokens: usage.output_tokens } } },
    { event: 'message_stop', data: { type: 'message_stop' } },
  ];
}

export function profileOf(label, over = {}) {
  return {
    account: { uuid: `aaaaaaaa-0000-4000-8000-${label.padStart(12, '0').replace(/[^0-9a-f]/g, 'e').slice(-12)}`, email: `${label}@example.test`, display_name: label.toUpperCase(), has_claude_max: true, has_claude_pro: false },
    organization: { uuid: `bbbbbbbb-0000-4000-8000-${label.padStart(12, '0').replace(/[^0-9a-f]/g, 'e').slice(-12)}`, name: `Org ${label}`, organization_type: 'claude_max', rate_limit_tier: 'default_claude_max_20x', seat_tier: null },
    ...over,
  };
}

/** The scenario's name for a request: what makes the answers of parallel requests independent of the order they arrive in. */
export function tagOf(rec) {
  const h = rec.headers['x-tag'];
  return typeof h === 'string' ? h : null;
}

function idOf(rec, p) {
  const tag = tagOf(rec);
  if (tag) return tag;
  p.counts[rec.path] = (p.counts[rec.path] ?? 0) + 1;
  return `${p.requests.indexOf(rec) + 1}`;
}

/** Anthropic's unified quota headers. `q`: { u5, r5, s5, u7, r7, s7, uf, rf, sf, status, ... } with resets in epoch seconds. */
export function quotaHeaders(q) {
  const h = {};
  const p = 'anthropic-ratelimit-unified-';
  for (const [w, u, r, s] of [['5h', 'u5', 'r5', 's5'], ['7d', 'u7', 'r7', 's7'], ['7d_oi', 'uf', 'rf', 'sf'], ['7d_sonnet', 'us', 'rs', 'ss']]) {
    if (q[u] != null) h[`${p}${w}-utilization`] = String(q[u]);
    if (q[r] != null) h[`${p}${w}-reset`] = String(q[r]);
    if (q[s] != null) h[`${p}${w}-status`] = q[s];
  }
  if (q.status) h[`${p}status`] = q.status;
  return h;
}

/** Codex's quota headers: `{ five: [percent, resetAtSeconds], week: [...], plan, extra: { slug: { name, week } } }`. */
export function codexHeaders(q) {
  const h = {};
  const put = (prefix, position, minutes, w) => {
    if (!w) return;
    h[`${prefix}${position}-used-percent`] = String(w[0]);
    h[`${prefix}${position}-window-minutes`] = String(minutes);
    h[`${prefix}${position}-reset-at`] = String(w[1]);
  };
  put('x-codex-', 'primary', 300, q.five);
  put('x-codex-', 'secondary', 10080, q.week);
  for (const [slug, e] of Object.entries(q.extra || {})) {
    h[`x-codex-${slug}-limit-name`] = e.name;
    put(`x-codex-${slug}-`, 'primary', 300, e.five);
    put(`x-codex-${slug}-`, 'secondary', 10080, e.week);
  }
  if (q.plan) h['x-codex-plan-type'] = q.plan;
  if (q.active) h['x-codex-active-limit'] = q.active;
  return h;
}
