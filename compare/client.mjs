// The client side of a scenario: HTTP/1.1 written and read by hand on a socket, so that the status line, every header, the framing and
// the way a connection ends are seen as they are on the wire; plus CONNECT, TLS and HTTP/2 on top of it.

import http2 from 'node:http2';
import net from 'node:net';
import tls from 'node:tls';

const PORT = 3456;

/**
 * What a socket brought after the end of one answer, for the reader of the next: two pipelined answers may arrive in one piece, and
 * the second may come while nobody reads.
 */
const between = new WeakMap();

function collect(sock, bytes) {
  const held = { bytes, onData: (c) => { held.bytes = Buffer.concat([held.bytes, c]); } };
  between.set(sock, held);
  sock.on('data', held.onData);
}

function collected(sock) {
  const held = between.get(sock);
  if (!held) return Buffer.alloc(0);
  between.delete(sock);
  sock.off('data', held.onData);
  return held.bytes;
}

/** Incremental reader of one HTTP/1.1 response from a socket. */
class ResponseReader {
  constructor(sock, { method = 'GET' } = {}) {
    this.sock = sock;
    this.method = method;
    this.buf = Buffer.alloc(0);
    this.body = Buffer.alloc(0);
    this.head = null;
    this.framing = null;
    this.complete = false;
    this.waiters = [];
    this.done = new Promise((r) => { this.finish = r; });
    this.onData = (c) => { this.buf = Buffer.concat([this.buf, c]); try { this.#parse(); } catch (e) { this.error = e.message; this.#end(); } this.#wake(); };
    this.onEnd = () => { this.ended = true; if (this.framing === 'close') this.complete = true; this.#end(); };
    this.onError = (e) => { this.socketError ??= e.code || e.message; };
    const early = collected(sock);
    sock.on('data', this.onData);
    sock.on('end', this.onEnd);
    sock.on('close', this.onEnd);
    sock.on('error', this.onError);
    if (early.length) this.onData(early);
    if (sock.readableEnded || sock.destroyed) this.onEnd();
  }

  #end() {
    if (this.over) return;
    this.over = true;
    this.sock.off('data', this.onData); this.sock.off('end', this.onEnd); this.sock.off('close', this.onEnd);
    if (this.complete && !this.sock.destroyed) collect(this.sock, this.buf);
    this.#wake();
    this.finish(this);
  }

  #wake() { const w = this.waiters; this.waiters = []; for (const f of w) f(); }

  /** Resolves true once `pred(this)` holds, false when the response is over without it. */
  async until(pred, ms = 20_000) {
    const deadline = Date.now() + ms;
    while (!pred(this)) {
      if (this.over || Date.now() > deadline) return false;
      await new Promise((r) => { const t = setTimeout(r, 100); this.waiters.push(() => { clearTimeout(t); r(); }); });
    }
    return true;
  }

  text() { return this.body.toString('utf8'); }

  #parse() {
    if (!this.head) {
      const i = this.buf.indexOf('\r\n\r\n');
      if (i < 0) return;
      const [line, ...rest] = this.buf.toString('latin1', 0, i).split('\r\n');
      const m = /^HTTP\/(\d\.\d) (\d{3}) ?(.*)$/.exec(line);
      if (!m) throw new Error(`not an HTTP response: ${line.slice(0, 80)}`);
      this.buf = this.buf.subarray(i + 4);
      const headers = rest.map((h) => { const c = h.indexOf(':'); return [h.slice(0, c), h.slice(c + 1).trim()]; });
      if (m[2] === '100') { this.continued = true; this.#parse(); return; }
      this.head = { version: m[1], status: Number(m[2]), reason: m[3], headers };
      const get = (n) => headers.find(([k]) => k.toLowerCase() === n)?.[1];
      if (this.head.status === 101) { this.framing = 'upgrade'; }
      else if (this.method === 'HEAD' || this.head.status === 204 || this.head.status === 304) { this.framing = 'none'; }
      else if (/chunked/i.test(get('transfer-encoding') ?? '')) this.framing = 'chunked';
      else if (get('content-length') != null) { this.framing = 'length'; this.left = Number(get('content-length')); }
      else this.framing = 'close';
    }
    if (this.framing === 'none') { this.complete = true; this.#end(); return; }
    if (this.framing === 'length') {
      const take = this.buf.subarray(0, this.left);
      this.body = Buffer.concat([this.body, take]);
      this.left -= take.length;
      this.buf = this.buf.subarray(take.length);
      if (this.left === 0) { this.complete = true; this.#end(); }
      return;
    }
    if (this.framing === 'close' || this.framing === 'upgrade') { this.body = Buffer.concat([this.body, this.buf]); this.buf = Buffer.alloc(0); return; }
    for (;;) {
      const nl = this.buf.indexOf('\r\n');
      if (nl < 0) return;
      const size = parseInt(this.buf.toString('latin1', 0, nl), 16);
      if (Number.isNaN(size)) throw new Error('bad chunk size');
      if (this.buf.length < nl + 2 + size + 2) return;
      this.body = Buffer.concat([this.body, this.buf.subarray(nl + 2, nl + 2 + size)]);
      this.buf = this.buf.subarray(nl + 2 + size + 2);
      if (size === 0) { this.complete = true; this.#end(); return; }
    }
  }
}

export async function connect({ host = '127.0.0.1', port = PORT, localAddress } = {}) {
  const sock = net.connect({ host, port, localAddress });
  sock.setNoDelay(true);
  await new Promise((resolve, reject) => { sock.once('connect', resolve); sock.once('error', reject); });
  sock.on('error', () => {});
  return sock;
}

export function requestText({ method = 'GET', path = '/', headers = {}, body = null, hostHeader = `127.0.0.1:${PORT}` }) {
  const list = Array.isArray(headers) ? headers : Object.entries(headers).filter(([, v]) => v !== null);
  const has = (n) => list.some(([k]) => k.toLowerCase() === n);
  const buf = body == null ? null : Buffer.isBuffer(body) ? body : Buffer.from(typeof body === 'string' ? body : JSON.stringify(body));
  const lines = [`${method} ${path} HTTP/1.1`];
  if (!has('host') && hostHeader != null) lines.push(`Host: ${hostHeader}`);
  if (buf && !has('content-type') && typeof body !== 'string' && !Buffer.isBuffer(body)) lines.push('Content-Type: application/json');
  for (const [k, v] of list) for (const x of [].concat(v)) lines.push(`${k}: ${x}`);
  if (buf && !has('content-length') && !has('transfer-encoding')) lines.push(`Content-Length: ${buf.length}`);
  return Buffer.concat([Buffer.from(`${lines.join('\r\n')}\r\n\r\n`, 'latin1'), buf ?? Buffer.alloc(0)]);
}

/** Send one request and return its reader: `await r.done` for the whole answer, `r.until(...)` to stop on the way. */
export async function open(o = {}) {
  const sock = o.sock ?? await connect(o);
  const reader = new ResponseReader(sock, o);
  sock.write(o.raw != null ? Buffer.from(o.raw, 'latin1') : requestText(o));
  if (o.halfClose) sock.end();
  return reader;
}

export async function request(o = {}) {
  const started = Date.now();
  let r;
  try { r = await open(o); } catch (e) { return { connectError: e.code || e.message, started, ended: Date.now() }; }
  let timedOut = false;
  const timer = setTimeout(() => { timedOut = true; r.sock.destroy(); }, o.timeout ?? 30_000);
  await r.done;
  clearTimeout(timer);
  if (!o.keep) r.sock.destroy();
  return Object.assign(r, { started, ended: Date.now(), timedOut });
}

/** CONNECT through the proxy under test. Returns { status, reader, sock }; `sock` is usable after a 200. */
export async function connectTunnel(target, { headers = {}, host, port, localAddress } = {}) {
  const sock = await connect({ host, port, localAddress });
  const reader = new ResponseReader(sock, { method: 'HEAD' });
  sock.write(requestText({ method: 'CONNECT', path: target, headers, hostHeader: target }));
  const timer = setTimeout(() => sock.destroy(), 15_000);
  await reader.done;
  clearTimeout(timer);
  return { reader, sock, status: reader.head?.status ?? null };
}

export async function startTls(sock, { servername, ca, alpn = ['http/1.1'] }) {
  const t = tls.connect({ socket: sock, servername, ca, ALPNProtocols: alpn });
  await new Promise((resolve, reject) => {
    t.once('secureConnect', resolve);
    t.once('error', reject);
    t.once('close', () => reject(new Error('closed during the TLS handshake')));
  });
  t.on('error', () => {});
  return t;
}

/** One HTTP/2 request over an established TLS socket. */
export async function h2Request(tlsSock, { authority, method = 'GET', path = '/', headers = {}, body = null }) {
  const session = http2.connect(`https://${authority}`, { createConnection: () => tlsSock });
  session.on('error', () => {});
  const started = Date.now();
  const stream = session.request({ ':method': method, ':path': path, ...headers });
  const chunks = [];
  let head = null;
  let error = null;
  stream.on('response', (h) => { head = h; });
  stream.on('data', (c) => chunks.push(c));
  stream.on('error', (e) => { error = e.code || e.message; });
  if (body != null) stream.end(typeof body === 'string' ? body : JSON.stringify(body)); else stream.end();
  await new Promise((r) => stream.once('close', r));
  session.destroy();
  return {
    started, ended: Date.now(), complete: !error, socketError: error ?? undefined, framing: 'h2', body: Buffer.concat(chunks),
    head: head && { status: head[':status'], reason: null, headers: Object.entries(head).filter(([k]) => !k.startsWith(':')).flatMap(([k, v]) => [].concat(v).map((x) => [k, String(x)])) },
  };
}
