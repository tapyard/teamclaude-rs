// Who may use the proxy, and what for.
import { scenario, KEY, HOME } from '../harness.mjs';

const OUTSIDE = '198.18.0.99'; // an address of this machine which is not loopback: a client from elsewhere
const keys = (t) => ({
  host: '0.0.0.0',
  clientKeys: [
    { name: 'laptop', key: 'tc-laptop' }, { name: 'agent', key: 'tc-agent', scope: 'inference' }, { name: 'full', key: 'tc-full', scope: 'full' },
    { name: 'typo', key: 'tc-typo', scope: 'inferrence' }, { name: '', key: 'tc-nameless' }, { name: 'laptop', key: 'tc-laptop-2' },
  ],
});
const elsewhere = { host: OUTSIDE, hostHeader: `${OUTSIDE}:3456` };

scenario('auth/remote', { about: 'a client from another machine: no key, wrong key, every place the right one may be in' }, async (t) => {
  t.config({ accounts: [t.oauth('a')], proxy: { host: '0.0.0.0' } });
  await t.start();
  await t.ask('no key', elsewhere);
  await t.ask('wrong key', { ...elsewhere, headers: { 'x-api-key': 'nope' } });
  await t.ask('x-api-key', { ...elsewhere, headers: { 'x-api-key': KEY } });
  await t.ask('bearer', { ...elsewhere, headers: { Authorization: `Bearer ${KEY}` } });
  await t.ask('bearer, other case', { ...elsewhere, headers: { authorization: `bearer ${KEY}` } });
  await t.ask('wrong bearer, right key', { ...elsewhere, headers: { Authorization: 'Bearer client-token', 'x-api-key': KEY } });
  await t.ask('right bearer, wrong key', { ...elsewhere, headers: { Authorization: `Bearer ${KEY}`, 'x-api-key': 'nope' } });
  await t.req('status without', { ...elsewhere, path: '/teamclaude/status' });
  await t.req('unknown path without', { ...elsewhere, path: '/anything' });
  await t.req('client credential path with the key as bearer', { ...elsewhere, path: '/api/oauth/roles', headers: { Authorization: `Bearer ${KEY}` } });
});

scenario('auth/loopback', { about: 'the exemption of this machine, and what ends it' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  await t.ask('no key');
  await t.ask('wrong key', { headers: { 'x-api-key': 'nope' } });
  await t.ask('behind a proxy', { headers: { 'X-Forwarded-For': '1.2.3.4' } });
  await t.ask('behind a proxy, with the key', { headers: { 'X-Forwarded-For': '1.2.3.4', 'x-api-key': KEY } });
  await t.ask('X-Real-IP', { headers: { 'X-Real-IP': '1.2.3.4' } });
  await t.ask('Forwarded', { headers: { Forwarded: 'for=1.2.3.4' } });
  await t.ask('foreign host', { hostHeader: 'evil.example' });
  await t.ask('foreign host, with the key', { hostHeader: 'evil.example', headers: { 'x-api-key': KEY } });
  await t.ask('localhost', { hostHeader: 'localhost:3456' });
  await t.ask('ipv6 name', { hostHeader: '[::1]:3456' });
  await t.ask('web page', { headers: { Origin: 'https://evil.example' } });
  await t.ask('web page, with the key', { headers: { Origin: 'https://evil.example', 'x-api-key': KEY } });
  await t.ask('fetch metadata', { headers: { 'Sec-Fetch-Site': 'cross-site' } });
  await t.ask('fetch metadata, same origin', { headers: { 'Sec-Fetch-Site': 'same-origin' } });
  t.edit((c) => { c.proxy.trustLoopback = false; });
  await t.restart();
  await t.ask('not trusted');
  await t.ask('not trusted, with the key', { headers: { 'x-api-key': KEY } });
});

scenario('auth/open', { about: 'no key configured at all' }, async (t) => {
  t.config({ accounts: [t.oauth('a')], proxy: { host: '0.0.0.0', apiKey: undefined, mcp: 'full', cliproxyApi: 'read' } });
  await t.start();
  await t.ask('from here');
  await t.ask('from elsewhere', elsewhere);
  await t.ask('with some bearer', { headers: { Authorization: 'Bearer mine' } });
  await t.req('mcp from here', { method: 'POST', path: '/teamclaude/mcp', body: { jsonrpc: '2.0', id: 1, method: 'ping' } });
  await t.req('mcp from elsewhere', { ...elsewhere, method: 'POST', path: '/teamclaude/mcp', body: { jsonrpc: '2.0', id: 1, method: 'ping' } });
  await t.req('mcp, foreign host', { hostHeader: 'evil.example', method: 'POST', path: '/teamclaude/mcp', body: { jsonrpc: '2.0', id: 1, method: 'ping' } });
  await t.req('usage api from elsewhere', { ...elsewhere, path: '/v0/management/auth-files' });
  await t.req('removal from elsewhere', { ...elsewhere, method: 'POST', path: '/teamclaude/account-remove', body: { account: 'a' } });
  await t.status();
});

scenario('auth/client-keys', { about: 'per-client keys: attribution, scopes, malformed entries' }, async (t) => {
  t.config({ accounts: [t.oauth('a')], proxy: keys(t) });
  await t.start({ args: ['--activity-log', `${HOME}/activity.log`] });
  const as = (key, o = {}) => ({ ...elsewhere, ...o, headers: { 'x-api-key': key, ...(o.headers || {}) } });
  for (const k of ['tc-laptop', 'tc-laptop-2', 'tc-agent', 'tc-full', 'tc-typo', 'tc-nameless']) await t.ask(`ask as ${k}`, as(k));
  await t.ask('stream as agent', as('tc-agent', { stream: true, session: 's1' }));
  for (const k of ['tc-laptop', 'tc-agent', 'tc-typo']) {
    await t.req(`status as ${k}`, as(k, { path: '/teamclaude/status' }));
    await t.req(`quota as ${k}`, as(k, { path: '/teamclaude/quota' }));
    await t.req(`reload as ${k}`, as(k, { method: 'POST', path: '/teamclaude/reload' }));
    await t.req(`switch as ${k}`, as(k, { method: 'POST', path: '/teamclaude/switch', body: { account: 'a' } }));
    await t.req(`threshold as ${k}`, as(k, { method: 'POST', path: '/teamclaude/threshold', body: { percent: 50 } }));
    await t.req(`mcp as ${k}`, as(k, { method: 'POST', path: '/teamclaude/mcp', body: { jsonrpc: '2.0', id: 1, method: 'tools/list' } }));
    await t.req(`usage api as ${k}`, as(k, { path: '/v0/management/auth-files' }));
    await t.req(`encoded control path as ${k}`, as(k, { path: '/%74eamclaude/status' }));
    await t.req(`advice as ${k}`, as(k, { path: '/teamclaude/session-advice?session=s1' }));
  }
  await t.req('bearer client key', { ...elsewhere, path: '/teamclaude/quota', headers: { Authorization: 'Bearer tc-laptop' } });
  await t.status();
});

scenario('auth/reload-keys', { about: 'keys changed on disk apply on reload' }, async (t) => {
  t.config({ accounts: [t.oauth('a')], proxy: { host: '0.0.0.0', clientKeys: [{ name: 'one', key: 'tc-one' }] } });
  await t.start();
  await t.ask('old key', { ...elsewhere, headers: { 'x-api-key': 'tc-one' } });
  t.edit((c) => { c.proxy.clientKeys = [{ name: 'two', key: 'tc-two', scope: 'inference' }]; c.proxy.apiKey = 'tc-new'; });
  await t.post('reload', '/teamclaude/reload');
  await t.ask('old key after', { ...elsewhere, headers: { 'x-api-key': 'tc-one' } });
  await t.ask('new key after', { ...elsewhere, headers: { 'x-api-key': 'tc-two' } });
  await t.ask('old shared key after', { ...elsewhere, headers: { 'x-api-key': KEY } });
  await t.ask('new shared key after', { ...elsewhere, headers: { 'x-api-key': 'tc-new' } });
});

scenario('auth/weekly-limit', { about: 'weeklyUsd per client key: spent, refused, invalid, seeded from the history' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')], proxy: { usageHistory: true, clientKeys: [
    { name: 'small', key: 'tc-small', weeklyUsd: 0.05 }, { name: 'broken', key: 'tc-broken', weeklyUsd: 'lots' }, { name: 'free', key: 'tc-free' }] } });
  p.on({ path: '/v1/messages' }, (rec, q) => ({ json: { type: 'message', id: 'msg', model: rec.body.model, usage: { input_tokens: 4000, output_tokens: 1000, cache_read_input_tokens: 100, cache_creation_input_tokens: 200 } } }));
  await t.start();
  const as = (label, key, model = 'claude-opus-5') => t.ask(label, { model, headers: { 'x-api-key': key } });
  await as('first', 'tc-small');
  await as('second', 'tc-small');
  await as('third', 'tc-small');
  await as('broken', 'tc-broken');
  await as('free', 'tc-free');
  await as('unknown model', 'tc-free', 'mystery-1');
  await t.status();
  await t.restart();
  await as('after a restart', 'tc-small');
  await t.status('status after a restart');
  await t.cli('client list', ['client', 'list']);
});

scenario('auth/usage-dimensions', { about: 'proxy.usageDimensions: values cleaned, persisted, headers not passed on' }, async (t) => {
  t.config({ accounts: [t.oauth('a')], proxy: { usageDimensions: [{ name: 'project', header: 'x-tc-project' }, { name: 'ref', header: 'x-tc-ref' }, { name: 'x', header: 'authorization' }], sessionDetail: true } });
  await t.start();
  await t.ask('one', { headers: { 'x-tc-project': 'alpha', 'x-tc-ref': 'r1' }, session: 's1' });
  await t.ask('two', { headers: { 'x-tc-project': '  al\tpha  ' }, stream: true, session: 's2' });
  await t.ask('three', { headers: { 'x-tc-ref': 'y'.repeat(300) } });
  await t.ask('none');
  await t.status();
  await t.restart();
  await t.status('status after a restart');
});
