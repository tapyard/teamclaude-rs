// Requests that succeed: what reaches the provider and what comes back.
import { gzipSync } from 'node:zlib';
import { scenario, client, KEY, PORT, HOME } from '../harness.mjs';
import { messageEvents } from '../provider.mjs';

const healthy = (t, label, over = {}) => t.quota(label, { status: 'allowed', u5: 0.12, r5: t.sec('2h'), s5: 'allowed', u7: 0.34, r7: t.sec('3d'), s7: 'allowed', ...over });

scenario('relay/json', { about: 'a completion, a token count, a list and a 404 passed through' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  healthy(t, 'a');
  await t.start();
  await t.ask('plain');
  await t.req('count tokens', { method: 'POST', path: '/v1/messages/count_tokens', body: { model: 'claude-opus-5', messages: [] } });
  await t.req('models', { path: '/v1/models?limit=5' });
  await t.req('unknown path', { path: '/v1/nothing/here?x=1&y=%20z' });
  await t.status();
});

scenario('relay/sse', { about: 'a streamed completion and its usage' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  healthy(t, 'a');
  await t.start();
  await t.ask('stream', { stream: true, session: 'sess-1' });
  await t.ask('beta query', { stream: true, path: '/v1/messages?beta=true', headers: { 'anthropic-beta': 'x,y' } });
  await t.status();
});

scenario('relay/sse-incremental', { about: 'events reach the client while the provider is still sending' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  const [first, ...rest] = messageEvents({ id: 'msg_inc' });
  p.on({ path: '/v1/messages' }, { sse: [first, { gate: 'rest' }, ...rest] });
  await t.start();
  const r = await client.open(t.asking({ stream: true, session: 'sess-1' }));
  t.record('first event arrived before the second was sent', await r.until((x) => x.text().includes('message_start')));
  t.record('nothing more yet', !r.text().includes('content_block'));
  t.record('in flight', (await t.peek()).sessions);
  p.open('rest');
  await r.done;
  t.record('whole stream', r.text().split('\n'));
});

scenario('relay/sse-odd-framing', { about: 'streams split at awkward places, CRLF, comments, very long lines, no final newline' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  const text = messageEvents({ id: 'msg_split', text: 'héllo wörld ✓' }).map((e) => `event: ${e.event}\ndata: ${JSON.stringify(e.data)}\n\n`).join('');
  const bytes = Buffer.from(text);
  const pieces = [];
  for (let i = 0; i < bytes.length; i += 7) pieces.push({ raw: bytes.subarray(i, i + 7) });
  p.on({ path: '/v1/messages', tag: 'bytes' }, { sse: pieces });
  p.on({ path: '/v1/messages', tag: 'crlf' }, { sse: [text.replaceAll('\n', '\r\n')] });
  p.on({ path: '/v1/messages', tag: 'comments' }, { sse: [': keep-alive\n\n', text, ': bye'] });
  p.on({ path: '/v1/messages', tag: 'no newline' }, { sse: [text.trimEnd()] });
  p.on({ path: '/v1/messages', tag: 'long line' }, { sse: [`data: {"type":"ping","pad":"${'x'.repeat(1_100_000)}"}\n\n`, text] });
  p.on({ path: '/v1/messages', tag: 'empty' }, { sse: [] });
  await t.start();
  for (const tag of ['bytes', 'crlf', 'comments', 'no newline', 'long line', 'empty']) await t.ask(tag, { stream: true, tag, session: `s-${tag.replace(' ', '-')}` });
  await t.status();
});

scenario('relay/stream-without-type', { about: 'a stream whose answer names no content type' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.on({ path: '/v1/messages', tag: 'asked' }, { parts: messageEvents({ id: 'msg_a' }) });
  p.on({ path: '/v1/messages', tag: 'not asked' }, { body: '{"type":"message","id":"msg_b","usage":{"input_tokens":3,"output_tokens":4}}' });
  await t.start();
  await t.ask('asked', { stream: true, tag: 'asked' });
  await t.ask('not asked', { tag: 'not asked' });
  await t.status();
});

scenario('relay/request-headers', { about: 'which of the client\'s headers reach the provider' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.key('k', { priority: 5 })], proxy: { usageDimensions: [{ name: 'project', header: 'X-My-Project' }, { name: 'bad name!', header: 'x-kept' }] } });
  await t.start();
  const headers = {
    Authorization: 'Bearer client-own-token', 'X-Api-Key': 'client-own-key', 'User-Agent': 'claude-cli/2.1.300 (external, cli)', 'X-App': 'cli', 'anthropic-beta': 'a,b', Accept: 'application/json',
    'Accept-Encoding': 'gzip, br', 'Accept-Language': 'ru', Connection: 'keep-alive, X-Hop', 'X-Hop': 'dropped?', 'Keep-Alive': 'timeout=5', TE: 'trailers', 'Proxy-Authorization': 'Basic eDp5',
    'X-Forwarded-For': '203.0.113.9', 'X-Forwarded-Proto': 'https', 'X-Real-IP': '203.0.113.9', Forwarded: 'for=1.2.3.4', Via: '1.1 nginx', Cookie: 'a=b', 'X-Custom': 'Ünï', 'X-Empty': '',
    'X-My-Project': 'alpha', 'x-kept': 'yes', Origin: '', 'X-Request-Id': 'client-req-1',
  };
  const { 'X-Forwarded-For': _a, 'X-Real-IP': _b, Forwarded: _c, ...local } = headers;
  await t.ask('oauth account', { headers: { ...local, 'x-api-key': null } });
  await t.ask('forwarded without a key', { headers });
  await t.ask('forwarded with the key', { headers: { ...headers, 'X-Api-Key': KEY } });
  await t.req('repeated headers', { ...t.asking(), headers: [['X-Multi', 'one'], ['X-Multi', 'two'], ['Content-Type', 'application/json; charset=utf-8'], ['anthropic-beta', 'one'], ['anthropic-beta', 'two']] });
  await t.post('switch', '/teamclaude/switch', { account: 'k' });
  await t.ask('api key account', { headers: { ...local, 'x-api-key': null } });
  await t.status();
});

scenario('relay/response-headers', { about: 'which of the provider\'s headers reach the client' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.on({ path: '/v1/messages' }, (rec) => ({
    json: { ok: true }, headers: {
      'request-id': 'req_up', 'x-teamclaude-request-id': 'forged', 'set-cookie': ['a=1; Path=/', 'b=2'], vary: ['Accept', 'Origin'], server: 'cloudflare', 'cf-ray': 'abc', 'proxy-connection': 'x', 'keep-alive': 'timeout=3',
      'http2-settings': 'x', upgrade: 'h2c', te: 'x', 'content-type': 'application/json; charset=utf-8', 'x-should-retry': 'true', 'retry-after': '7', 'anthropic-organization-id': 'org', etag: '"1"', 'x-empty': '', location: '/x',
      ...(rec.headers['x-tag'] === 'gzip' ? { 'content-encoding': 'gzip' } : {}),
    },
    ...(rec.headers['x-tag'] === 'gzip' ? { json: undefined, body: gzipSync('{"zipped":true}') } : {}),
  }));
  await t.start();
  await t.ask('all kinds');
  await t.ask('compressed although not asked for', { tag: 'gzip' });
});

scenario('relay/overage-headers', { about: 'stripOverageHeaders on every kind of answer' }, async (t, p) => {
  const over = { 'anthropic-ratelimit-unified-overage-status': 'allowed', 'anthropic-ratelimit-unified-overage-reset': '1', 'anthropic-ratelimit-unified-overage-disabled-reason': 'x', 'anthropic-ratelimit-unified-upgrade-paths': 'max', 'anthropic-ratelimit-unified-status': 'allowed' };
  t.config({ stripOverageHeaders: true, accounts: [t.oauth('a')] });
  p.on({ path: '/v1/messages' }, (rec, q) => q.message(rec, { headers: over }));
  p.on({ path: '/api/oauth/claude_cli/roles' }, { json: {}, headers: over });
  await t.start();
  await t.ask('stripped');
  await t.ask('stripped stream', { stream: true });
  await t.req('stripped relay', { path: '/api/oauth/claude_cli/roles', headers: { authorization: 'Bearer client-own-token' } });
  t.edit((c) => { c.stripOverageHeaders = false; });
  await t.post('reload', '/teamclaude/reload');
  await t.ask('kept');
});

scenario('relay/correlation-ids', { about: 'X-Request-Id accepted, replaced and returned' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start({ args: ['--log-to', `${HOME}/logs`] });
  await t.ask('accepted', { headers: { 'X-Request-Id': 'abc-1.2:3_4' } });
  await t.ask('too odd', { headers: { 'X-Request-Id': 'a b' } });
  await t.ask('too long', { headers: { 'X-Request-Id': 'x'.repeat(129) } });
  await t.ask('refused request keeps it', { path: '/v1/../x', headers: { 'X-Request-Id': 'dots' } });
});

scenario('relay/methods', { about: 'other methods, empty answers, redirects' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.on({ path: '/v1/files/1', method: 'DELETE' }, { status: 204 });
  p.on({ path: '/v1/files/1', method: 'HEAD' }, { status: 200, headers: { 'x-size': '10', 'content-length': '10' } });
  p.on({ path: '/v1/files/1', method: 'PUT' }, (rec) => ({ json: { got: rec.body } }));
  p.on({ path: '/v1/files/1', method: 'OPTIONS' }, { status: 200, headers: { allow: 'GET' }, body: '' });
  p.on({ path: '/v1/moved' }, { status: 307, headers: { location: 'https://api.anthropic.com/v1/elsewhere' }, json: { moved: true } });
  p.on({ path: '/v1/notmodified' }, { status: 304, headers: { etag: '"x"' } });
  p.on({ path: '/v1/odd' }, { status: 299, reason: 'Odd Success', body: 'text', headers: { 'content-type': 'text/plain' } });
  await t.start();
  await t.req('delete', { method: 'DELETE', path: '/v1/files/1' });
  await t.req('head', { method: 'HEAD', path: '/v1/files/1' });
  await t.req('put', { method: 'PUT', path: '/v1/files/1', body: { a: [1, 2.5, 'x'] } });
  await t.req('options', { method: 'OPTIONS', path: '/v1/files/1' });
  await t.req('redirect', { path: '/v1/moved' });
  await t.req('not modified', { path: '/v1/notmodified' });
  await t.req('odd status', { path: '/v1/odd' });
});

scenario('relay/get-with-body', { about: 'a GET that carries a body', expected: ['get with a body'] }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  await t.req('get with a body', { method: 'GET', path: '/v1/models', body: '{"x":1}', timeout: 1500 });
  await t.req('get with an empty body', { method: 'GET', path: '/v1/models', headers: { 'content-length': '0' } });
});

scenario('relay/request-body', { about: 'bodies: chunked, binary, not JSON, unusual JSON kept byte for byte' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  const chunked = '{"model":"claude-opus-5","messages":[]}';
  await t.req('chunked', { raw: `POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:${PORT}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n${chunked.slice(0, 5)}\r\n${(chunked.length - 5).toString(16)}\r\n${chunked.slice(5)}\r\n0\r\n\r\n`, method: 'POST' });
  await t.ask('spaces and order kept', { body: '{ "messages" : [],\n "b":1.0, "a": 1e3, "model" :"claude-opus-5", "dup":1, "dup":2, "u":"\\u00e9\\/" }' });
  await t.ask('not json', { body: 'model=claude' });
  await t.ask('empty', { body: '' });
  await t.ask('model is not a string', { body: { model: 42 } });
  await t.ask('nested model first', { body: '{"metadata":{"model":"inner"},"messages":[{"model":"x"}],"model":"claude-sonnet-5"}' });
  await t.ask('binary', { body: Buffer.from([0, 255, 1, 254, 10, 13]), headers: { 'content-type': 'application/octet-stream' } });
  await t.status();
});

scenario('relay/bad-requests', { about: 'requests that the parser refuses: 400, and the connection closes' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  const head = 'Host: 127.0.0.1\r\nContent-Type: application/json\r\n';
  const post = (lines, body = '') => `POST /v1/messages HTTP/1.1\r\n${head}${lines}\r\n${body}`;
  for (const [label, raw] of Object.entries({
    'method in lower case': `get /v1/models HTTP/1.1\r\n${head}\r\n`,
    'unknown method': `FETCH /v1/models HTTP/1.1\r\n${head}\r\n`,
    'length and chunks': post('Content-Length: 5\r\nTransfer-Encoding: chunked\r\n', '0\r\n\r\n'),
    'chunks and length': post('Transfer-Encoding: chunked\r\nContent-Length: 5\r\n', '0\r\n\r\n'),
    'two equal lengths': post('Content-Length: 2\r\nContent-Length: 2\r\n', '{}'),
    'two lengths': post('Content-Length: 2\r\nContent-Length: 3\r\n', '{} '),
    'length that is none': post('Content-Length: x\r\n'),
    'bare LF after the request line': `GET /v1/models HTTP/1.1\n${head}\r\n`,
    'bare LF after a header': `GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\n\r\n`,
    'chunk size that is none': post('Transfer-Encoding: chunked\r\n', 'zz\r\n{}\r\n0\r\n\r\n'),
    'chunk longer than said': post('Transfer-Encoding: chunked\r\n', '1\r\n{}\r\n0\r\n\r\n'),
  })) {
    // The two write such an answer differently (Node adds no length); what it says and what follows it are the same.
    const r = await client.request({ raw, timeout: 5000 });
    t.record(label, { status: r.head?.status ?? null, body: r.text(), timedOut: r.timedOut });
  }
  await t.ask('and a good one');
  await t.status();
});

scenario('relay/expect-continue', { about: 'Expect: 100-continue' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  const body = JSON.stringify(t.asking().body);
  const sock = await client.connect();
  const r = await client.open({ sock, method: 'POST', raw: `POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nExpect: 100-continue\r\nContent-Type: application/json\r\nContent-Length: ${body.length}\r\n\r\n` });
  t.record('told to continue', await r.until((x) => x.continued, 5000));
  sock.write(body);
  await r.done;
  t.record('answer', { status: r.head?.status, body: r.text() });
  sock.destroy();
});

scenario('relay/body-limit', { about: 'proxy.maxBodyBytes: 413, the limit off, a body of several megabytes' }, async (t) => {
  t.config({ accounts: [t.oauth('a')], proxy: { maxBodyBytes: 2000 } });
  await t.start();
  await t.ask('just under', { text: 'x'.repeat(1700) });
  await t.ask('over', { text: 'x'.repeat(4000) });
  await t.req('over, token relay', { method: 'POST', path: '/v1/oauth/token', body: { pad: 'x'.repeat(4000) } });
  t.edit((c) => { c.proxy.maxBodyBytes = 0; });
  await t.restart();
  await t.ask('no limit', { text: 'y'.repeat(6_000_000) });
  await t.status();
});

scenario('relay/large-answers', { about: 'answers over the size the proxy holds' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  const big = { type: 'message', id: 'msg_big', pad: 'z'.repeat(40_000), usage: { input_tokens: 5, output_tokens: 6 } };
  p.on({ path: '/v1/messages' }, { json: big });
  p.on({ path: '/v1/oauth/token' }, { json: big });
  await t.start({ env: { TEAMCLAUDE_UPSTREAM_MAX_HELD_BYTES: '20000' } });
  await t.ask('relayed as it arrives');
  await t.req('token relay', { method: 'POST', path: '/v1/oauth/token', body: {} });
  await t.status();
});

scenario('relay/keep-alive', { about: 'several requests on one connection, pipelined ones too, and Connection: close' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  const sock = await client.connect();
  await t.ask('first', { sock, keep: true });
  await t.ask('second', { sock, keep: true, stream: true });
  await t.req('third', { sock, keep: true, path: '/v1/models', headers: { Connection: 'close' } });
  t.record('closed by the server', await Promise.race([new Promise((r) => { if (sock.destroyed || sock.readableEnded) r(true); sock.once('close', () => r(true)); sock.once('end', () => r(true)); }), new Promise((r) => setTimeout(() => r(false), 3000))]));
  const one = `GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\n`;
  const two = await client.open({ raw: `${one}\r\n${one}Connection: close\r\n\r\n`, method: 'GET' });
  await two.done;
  const rest = await client.request({ sock: two.sock, raw: '', method: 'GET' });
  t.record('pipelined', [two.head?.status, rest.head?.status ?? null]);
  await t.req('HTTP/1.0', { raw: 'GET /v1/models HTTP/1.0\r\n\r\n' });
  await t.req('no host', { raw: 'GET /v1/models HTTP/1.1\r\n\r\n' });
  await t.req('garbage', { raw: 'HELLO THERE\r\n\r\n' });
  await t.req('header too large', { raw: `GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Big: ${'x'.repeat(20_000)}\r\n\r\n` });
});

scenario('relay/client-credential-paths', { about: 'paths that go out on the client\'s own login' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  const echo = (rec) => ({ json: { path: rec.path, auth: rec.headers.authorization ?? null }, headers: { 'x-teamclaude-request-id': 'forged', 'content-encoding': 'identity', 'x-up': '1' } });
  for (const re of [/^\/api\//, /^\/v1\/(code|mcp_servers|environments|sessions|privacy-consents)/, /^\/v2\//, /^\/mcp-registry/]) p.on({ path: re }, echo);
  await t.start();
  const headers = { Authorization: 'Bearer client-own-token', 'X-Forwarded-Host': 'x', 'Accept-Encoding': 'gzip', Cookie: 'c=1' };
  for (const path of ['/api/oauth/profile', '/api/oauth/claude_cli/roles?x=1', '/v1/code/sessions', '/v2/session_ingress/x', '/v1/mcp_servers', '/api/claude_cli/bootstrap', '/api/claude_code/policy_limits', '/mcp-registry/v0/servers', '/api/other']) await t.req(path, { path, headers });
  await t.req('with a body', { method: 'POST', path: '/v1/code/sessions', headers, body: { a: 1 } });
  await t.req('with the proxy key as well', { path: '/v1/sessions/1', headers: { ...headers, 'x-api-key': KEY } });
  await t.req('encoded path', { path: '/api/%6fauth/x', headers });
  await t.req('stream', { path: '/v1/code/events', headers });
  t.edit((c) => { c.proxy.controlPlane = 'pool'; });
  await t.post('reload', '/teamclaude/reload');
  await t.req('control plane from the pool', { path: '/api/claude_cli/bootstrap', headers });
  p.on({ path: '/v1/code/broken' }, { reset: true });
  await t.req('unreachable', { path: '/v1/code/broken', headers });
});

scenario('relay/token-endpoint', { about: 'POST /v1/oauth/token is relayed without any account' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  const body = { grant_type: 'refresh_token', refresh_token: 'sk-ant-ort01-client-4' };
  await t.req('ok', { method: 'POST', path: '/v1/oauth/token', body, headers: { 'User-Agent': 'axios/1', Authorization: 'Bearer x', Cookie: 'no' } });
  p.on({ path: '/v1/oauth/token' }, { status: 400, json: { error: 'invalid_grant' }, headers: { 'x-up': '1' } }, 1);
  await t.req('refused', { method: 'POST', path: '/v1/oauth/token', body });
  p.on({ path: '/v1/oauth/token' }, { reset: true }, 1);
  await t.req('unreachable', { method: 'POST', path: '/v1/oauth/token', body });
  await t.req('get is not special', { path: '/v1/oauth/token' });
});

scenario('relay/event-logging', { about: 'eventLogging hide, block, show' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.on({ path: '/api/event_logging/batch' }, { json: { ok: 1 } });
  await t.start({ args: ['--activity-log', `${HOME}/activity.log`] });
  const send = (label) => t.req(label, { method: 'POST', path: '/api/event_logging/batch', body: { events: [] } });
  await send('hide');
  for (const mode of ['block', 'show', 'nonsense']) {
    t.edit((c) => { c.eventLogging = mode; });
    await t.post(`reload ${mode}`, '/teamclaude/reload');
    await send(mode);
  }
});

scenario('relay/pool-usage-endpoint', { about: '/api/oauth/usage answered from the pool, with and without readings' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { rateLimitTier: 'default_claude_ai', hasClaudeMax: false, hasClaudePro: true }), t.key('k', { priority: 9 })] });
  healthy(t, 'a', { uf: 0.5, rf: t.sec('4d'), us: 0.2, rs: t.sec('4d') });
  healthy(t, 'b', { u5: 0.8, u7: 0.9, r7: t.sec('1d') });
  await t.start();
  await t.req('nothing known', { path: '/api/oauth/usage' });
  await t.ask('teach a', { model: 'claude-fable-5' });
  await t.post('switch', '/teamclaude/switch', { account: 'b' });
  await t.ask('teach b');
  await t.req('known', { path: '/api/oauth/usage' });
  await t.req('with a query', { path: '/api/oauth/usage?cedar_ember=1', headers: { authorization: 'Bearer x' } });
  await t.get('quota', '/teamclaude/quota');
});

scenario('relay/quota-header-options', { about: 'synthesizeQuotaHeaders and poolQuotaHeaders' }, async (t, p) => {
  t.config({ poolQuotaHeaders: true, synthesizeQuotaHeaders: true, accounts: [t.oauth('a'), t.oauth('b')] });
  healthy(t, 'a', { u5: 0.9, u7: 0.8, s5: 'allowed_warning', status: 'allowed_warning' });
  healthy(t, 'b', { u5: 0.1, u7: 0.2, r7: t.sec('5d') });
  p.on({ path: '/v1/messages', tag: 'more' }, (rec, q) => { const m = q.message(rec); return { ...m, headers: { ...m.headers, 'anthropic-ratelimit-unified-grace-status': 'x', 'anthropic-ratelimit-unified-5h-surpassed-threshold': '0.9' } }; });
  await t.start();
  await t.ask('one account known');
  await t.post('switch to b', '/teamclaude/switch', { account: 'b' });
  await t.ask('teach b');
  await t.post('switch to a', '/teamclaude/switch', { account: 'a' });
  await t.ask('both known', { tag: 'more' });
  await t.ask('both known, fable', { model: 'claude-fable-5' });
  await t.ask('pinned request keeps its own', { path: '/tc-acct/a/v1/messages' });
  t.edit((c) => { delete c.poolQuotaHeaders; });
  await t.post('reload', '/teamclaude/reload');
  await t.ask('off again');
});
