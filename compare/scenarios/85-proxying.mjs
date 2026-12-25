// The forward proxy with its MITM, WebSockets, and the proxies on the way out.
import { readFileSync } from 'node:fs';
import { X509Certificate } from 'node:crypto';
import { scenario, client, HOME, KEY, seen } from '../harness.mjs';

const ca = () => readFileSync(`${HOME}/.config/teamclaude-ca.pem`, 'utf8');
const basic = (user, pass = '') => ({ 'Proxy-Authorization': `Basic ${Buffer.from(`${user}:${pass}`).toString('base64')}` });

/** CONNECT, TLS with the proxy's own CA, one request inside. */
async function through(t, label, host, o = {}) {
  const { connect = {}, alpn, port = 443, ...rest } = o;
  const c = await client.connectTunnel(`${host}:${port}`, { headers: connect });
  if (c.status !== 200) return t.record(label, { connect: seen(c.reader) });
  try {
    const tls = await client.startTls(c.sock, { servername: host, ca: rest.ca ?? ca(), alpn });
    if (alpn?.[0] === 'h2') {
      const r = await client.h2Request(tls, { authority: host, ...rest });
      return t.record(label, { alpn: tls.alpnProtocol, ...seen(r) });
    }
    return t.record(label, { alpn: tls.alpnProtocol, ...seen(await client.request({ sock: tls, hostHeader: host, ...rest })) });
  } catch (e) { return t.record(label, { tls: e.code || e.message }); } finally { c.sock.destroy(); }
}

const message = { method: 'POST', path: '/v1/messages', body: { model: 'claude-opus-5', max_tokens: 1, messages: [{ role: 'user', content: 'hi' }] } };

scenario('mitm/anthropic', { about: 'CONNECT api.anthropic.com: HTTP/1.1 and HTTP/2, streams, the client\'s login on its own paths' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  // The certificates are made for the first CONNECT; TLS to learn the CA comes after it.
  const first = await client.connectTunnel('api.anthropic.com:443');
  t.record('first connect', first.status);
  first.sock.destroy();
  await t.until('the CA is written', () => { try { return !!ca(); } catch { return false; } });
  const cert = new X509Certificate(ca());
  const leaf = new X509Certificate(readFileSync(`${HOME}/.config/teamclaude-leaf.pem`));
  t.record('certificates', { subject: cert.subject, issuer: cert.issuer, ca: cert.ca, leaf: leaf.subject, names: leaf.subjectAltName, signed: leaf.verify(cert.publicKey), days: Math.round((new Date(cert.validTo) - new Date(cert.validFrom)) / 86_400_000), leafDays: Math.round((new Date(leaf.validTo) - new Date(leaf.validFrom)) / 86_400_000) });
  await through(t, 'http/1.1', 'api.anthropic.com', message);
  await through(t, 'h2', 'api.anthropic.com', { ...message, alpn: ['h2'], headers: { 'content-type': 'application/json' } });
  await through(t, 'h2 stream', 'api.anthropic.com', { ...message, body: { ...message.body, stream: true }, alpn: ['h2', 'http/1.1'], headers: { 'content-type': 'application/json', 'x-claude-code-session-id': 's1' } });
  await through(t, 'client login path', 'api.anthropic.com', { path: '/api/oauth/roles', headers: { Authorization: 'Bearer client-own' } });
  await through(t, 'usage is answered here', 'api.anthropic.com', { path: '/api/oauth/usage' });
  await through(t, 'control plane is not served inside', 'api.anthropic.com', { path: '/teamclaude/status' });
  await through(t, 'test host', 'www.example.org', { path: '/hello' });
  await through(t, 'h2 head request', 'api.anthropic.com', { method: 'HEAD', path: '/v1/models', alpn: ['h2'] });
  await through(t, 'h2 refused path', 'api.anthropic.com', { path: '/v1/../x', alpn: ['h2'] });
  await t.status();
});

scenario('mitm/http1-only', { about: 'mitm.http1Only', expected: ['both offered'] }, async (t) => {
  t.config({ mitm: { http1Only: true }, accounts: [t.oauth('a')] });
  await t.start();
  (await client.connectTunnel('api.anthropic.com:443')).sock.destroy();
  await t.until('the CA is written', () => { try { return !!ca(); } catch { return false; } });
  await through(t, 'both offered', 'api.anthropic.com', { ...message, alpn: ['http/1.1', 'h2'] });
});

scenario('mitm/auth-and-pins', { about: 'Proxy-Authorization: the key, a client key, pins, unknown ones; clients from elsewhere' }, async (t) => {
  t.config({ proxy: { host: '0.0.0.0', clientKeys: [{ name: 'laptop', key: 'tc-laptop' }] }, accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start({ args: ['--activity-log', `${HOME}/activity.log`] });
  (await client.connectTunnel('api.anthropic.com:443')).sock.destroy();
  await t.until('the CA is written', () => { try { return !!ca(); } catch { return false; } });
  const go = (label, connect, o = {}) => through(t, label, 'api.anthropic.com', { ...message, connect, ...o });
  await go('pin', basic('b', KEY));
  await go('pin without a key', basic('b'));
  await go('key only', basic(KEY));
  await go('client key', basic('tc-laptop'));
  await go('pin with a client key', basic('b', 'tc-laptop'));
  await go('unknown pin', basic('nobody', KEY));
  await go('bearer', { 'Proxy-Authorization': `Bearer ${KEY}` });
  await go('the key inside as well', {}, { headers: { Authorization: `Bearer ${KEY}` } });
  const far = async (label, headers) => { const c = await client.connectTunnel('api.anthropic.com:443', { host: '198.18.0.99', headers }); t.record(label, seen(c.reader)); c.sock.destroy(); };
  await far('from elsewhere, no key', {});
  await far('from elsewhere, wrong key', basic('nope'));
  await far('from elsewhere, right key', basic(KEY));
  await t.status();
});

scenario('mitm/tunnels', { about: 'other hosts are tunnelled untouched; loopback and the proxy itself are refused' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  const provider = t.tools.caPath && readFileSync(t.tools.caPath, 'utf8');
  await through(t, 'a tunnelled site', 'plain.test', { path: '/page', ca: provider });
  await through(t, 'chatgpt.com without a codex account', 'chatgpt.com', { path: '/backend-api/me', ca: provider });
  for (const target of ['127.0.0.1:80', 'localhost:80', '127.0.0.1:3456', '[::1]:80', '169.254.169.254:80', '0.0.0.0:80', 'loop.test:80', 'refused.test:81', 'plain.test:99999', 'plain.test', 'http://x', '']) {
    const c = await client.connectTunnel(target, {});
    t.record(`connect ${target || 'nothing'}`, seen(c.reader));
    c.sock.destroy();
  }
});

scenario('mitm/codex', { about: 'chatgpt.com with a Codex account: responses from the pool, the rest on the client\'s login' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.codex('x')] });
  await t.start();
  (await client.connectTunnel('chatgpt.com:443')).sock.destroy();
  await t.until('the CA is written', () => { try { return !!ca(); } catch { return false; } });
  await through(t, 'responses', 'chatgpt.com', { method: 'POST', path: '/backend-api/codex/responses', body: { model: 'gpt-5', stream: true } });
  await through(t, 'another path', 'chatgpt.com', { path: '/backend-api/me', headers: { Authorization: 'Bearer client-own' } });
  await through(t, 'websocket', 'chatgpt.com', { path: '/backend-api/codex/responses', headers: { Connection: 'Upgrade', Upgrade: 'websocket', 'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==' } }); // gitleaks:allow (sample key of RFC 6455)
  t.edit((c) => { c.proxy.terminalOnly = true; });
  await t.restart();
  await through(t, 'terminalOnly tunnels it', 'chatgpt.com', { path: '/backend-api/me', ca: readFileSync(t.tools.caPath, 'utf8') });
});

scenario('forward/http', { about: 'absolute-form requests: relayed, loopback refused' }, async (t) => {
  t.config({ accounts: [t.oauth('a')], stripOverageHeaders: true });
  t.p.on({ host: 'plain.test' }, (rec) => ({ json: { path: rec.path, body: rec.body }, headers: { 'x-site': '1', 'anthropic-ratelimit-unified-overage-status': 'x', 'keep-alive': 'timeout=9' } }));
  await t.start();
  await t.req('get', { path: 'http://plain.test/a?b=1', hostHeader: 'plain.test', headers: { 'x-api-key': 'mine', 'Proxy-Connection': 'keep-alive', 'X-Forwarded-For': null } });
  await t.req('post, with the proxy key', { method: 'POST', path: 'http://plain.test/p', hostHeader: 'plain.test', auth: true, body: { a: 1 } });
  for (const url of ['http://127.0.0.1/', 'http://localhost:3456/teamclaude/status', 'http://loop.test/', 'http://[::1]/', 'http://refused.test:81/', 'http://', 'https://plain.test/tls']) await t.req(url, { path: url, hostHeader: 'x' });
});

const upgrade = { Connection: 'Upgrade', Upgrade: 'websocket', 'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==', 'Sec-WebSocket-Version': '13' }; // gitleaks:allow (sample key of RFC 6455)

scenario('websocket/relay', { about: 'an upgrade relayed with its frames; refusals' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')], proxy: { clientKeys: [{ name: 'laptop', key: 'tc-laptop' }] } });
  await t.start();
  const r = await client.open({ path: '/v1/session_ingress/ws/1?x=1', headers: { ...upgrade, 'x-api-key': 'tc-laptop', Authorization: 'Bearer client-own', 'X-Forwarded-Host': 'x' } });
  await r.until((x) => x.text().includes('hello;'));
  r.sock.write('ping');
  await r.until((x) => x.text().includes('echo:ping'));
  r.sock.write('bye');
  await r.until((x) => x.text().includes('echo:bye'));
  t.record('head and frames', { ...seen(r), frames: r.text() });
  r.sock.destroy();
  await t.logged(/closed/);
  p.on({ path: '/ws/refused' }, { status: 403, body: 'no', headers: { 'x-why': 'because' } });
  await t.req('refused by the provider', { path: '/ws/refused', headers: upgrade });
  await t.req('web page', { path: '/ws', headers: { ...upgrade, Origin: 'https://evil.example' } });
  await t.req('foreign host', { path: '/ws', hostHeader: 'evil.example', headers: upgrade });
  await t.req('not a path', { path: '//evil.example/ws', headers: upgrade });
  await t.req('management api', { path: '/v0/management/x', headers: upgrade });
  await t.status();
});

const via = (t, routing, over = {}) => ({ accounts: [t.oauth('a', { routing, expiresAt: t.in('-1h') }), t.oauth('b', { priority: 1 })], ...over });

for (const [name, routing, auth] of [['http', 'http://proxy.test:3128', null], ['http-auth', 'http://us%40er:p%3Ass@proxy.test:3128', 'us@er:p:ss'], ['socks4', 'socks4://ident@socks.test:1080', null], ['socks4a', 'socks4a://socks.test:1080', null], ['socks5', 'socks5://socks.test', null], ['socks5h-auth', 'socks5h://u:p@socks.test:1080', 'u:p']]) {
  scenario(`egress/account-${name}`, { about: `accounts[].routing ${routing}: every connection of the account, and of no other`, unordered: true }, async (t, p) => {
    t.config(via(t, routing));
    p.proxyAuth = auth;
    p.usage.set('a', { five_hour: { utilization: 1, resets_at: t.iso('2h') }, seven_day: { utilization: 2, resets_at: t.iso('4d') } });
    await t.start();
    await t.ask('through the proxy');
    await t.ask('b goes direct', { path: '/tc-acct/b/v1/messages' });
    await t.post('probe', '/teamclaude/probe');
    await t.status();
    await t.cli('accounts', ['accounts']);
  });
}

scenario('egress/account-proxy-down', { about: 'the account\'s proxy refuses, rejects the password, is not there: the next account serves' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { routing: 'http://proxy.test:3128' }), t.oauth('s', { routing: 'socks5h://u:wrong@socks.test:1080' }), t.oauth('n', { routing: 'socks5h://refused.test:81' }), t.oauth('b', { priority: 1 })] });
  p.proxyMode = 'refuse';
  p.proxyAuth = 'u:right';
  await t.start();
  await t.ask('b serves');
  await t.ask('pinned to a', { path: '/tc-acct/a/v1/messages' });
  await t.status();
  t.edit((c) => { c.accounts.pop(); });
  await t.post('without b', '/teamclaude/reload');
  await t.ask('nobody');
  p.proxyMode = null;
});

scenario('egress/codex-resets-routed', { about: 'reset credits of a routed Codex account' }, async (t) => {
  t.config({ accounts: [t.codex('x', { routing: 'http://proxy.test:3128' })] });
  await t.start();
  await t.post('read', '/teamclaude/resets/read', { account: 'x' });
  await t.post('probe', '/teamclaude/probe');
});

scenario('egress/fleet-proxy', { about: 'upstreamProxy, noProxy, the environment, itself' }, async (t) => {
  t.config({ upstreamProxy: 'http://u:p@proxy.test:3128', noProxy: 'relay.test', accounts: [t.oauth('a', { expiresAt: t.in('-1h') }), t.key('k', { upstream: 'https://relay.test', priority: 1 }), t.key('z', { upstream: 'http://backend.test/x', priority: 2 })] });
  await t.start();
  await t.ask('through the proxy');
  await t.ask('noProxy', { path: '/tc-acct/k/v1/messages' });
  await t.ask('plain http', { path: '/tc-acct/z/v1/messages' });
  await t.req('client credential path', { path: '/api/oauth/roles', headers: { Authorization: 'Bearer client-own' } });
  t.edit((c) => { delete c.upstreamProxy; delete c.noProxy; });
  await t.stop();
  await t.start({ env: { HTTPS_PROXY: 'proxy.test:3128', NO_PROXY: '.test' } });
  await t.ask('from the environment');
  await t.stop();
  await t.start({ env: { ALL_PROXY: 'http://127.0.0.1:3456' } });
  await t.ask('itself is ignored');
  await t.stop();
  t.edit((c) => { c.upstreamProxy = false; });
  await t.start({ env: { HTTPS_PROXY: 'http://proxy.test:3128' } });
  await t.ask('switched off');
  await t.stop();
  t.edit((c) => { c.upstreamProxy = 'https://proxy.test'; });
  await t.start({ label: 'a proxy over TLS is refused' });
});

scenario('egress/pin', { about: 'egress.pin: requests are held while the exit address is another one' }, async (t, p) => {
  t.config({ egress: { pin: ['203.0.113.7'], ttlSeconds: 0, holdSeconds: 1 }, accounts: [t.oauth('a')] });
  await t.start();
  await t.ask('right address');
  p.on({ host: 'api.ipify.org' }, { body: '198.51.100.1' });
  await t.ask('wrong address');
  p.on({ host: 'api.ipify.org' }, { status: 200, body: '' });
  await t.ask('no answer lets it through');
});

scenario('egress/sx', { about: 'the sx.org residential proxy: provisioning, always, on 429' }, async (t, p) => {
  t.config({ sx: { apiKey: 'sx-key', mode: 'always' }, accounts: [t.oauth('a')] });
  p.on({ host: 'api.sx.org', path: '/v2/proxy/ports' }, { json: { success: true, message: { proxies: [{ status: 0 }, { status: 1, login: 'l', password: 'p', proxy: 'proxy.test:3128', id: 7 }] } } });
  await t.start();
  await t.ask('always');
  t.edit((c) => { c.sx.mode = '429'; });
  await t.post('reload', '/teamclaude/reload');
  await t.ask('direct until a 429');
  p.on({ path: '/v1/messages' }, { status: 429, headers: { 'retry-after': '3' }, json: { type: 'error', error: { type: 'rate_limit_error', message: 'x' } } }, 1);
  await t.ask('a 429 goes out by the proxy');
  t.edit((c) => { delete c.sx; });
  await t.post('reload without sx', '/teamclaude/reload');
  p.on({ host: 'api.sx.org' }, { status: 500, body: 'x' });
  t.edit((c) => { c.sx = { apiKey: 'other', mode: 'always' }; });
  await t.post('provisioning fails', '/teamclaude/reload');
  await t.ask('direct');
});
