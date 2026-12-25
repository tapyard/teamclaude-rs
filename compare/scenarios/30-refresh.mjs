// Token refresh: before a request, after a 401, refused, held.
import { scenario, HOME } from '../harness.mjs';

const TOKEN = { host: 'platform.claude.com', path: '/v1/oauth/token' };
const unauthorized = { status: 401, json: { type: 'error', error: { type: 'authentication_error', message: 'Invalid bearer token' } } };
/** The provider refuses the first token of an account and takes the later ones. */
const revoked = (p, label) => p.on({ path: '/v1/messages', account: label }, (rec, q) => (rec.headers.authorization.endsWith(`-${label}-1`) ? unauthorized : q.message(rec)));

scenario('refresh/after-401', { about: '401, refresh, the same request again; the new tokens are saved' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { refreshTokenExpiresAt: t.in('20d') }), t.oauth('b')], extra: { kept: [1, 2] } });
  revoked(p, 'a');
  await t.start();
  await t.ask('ask');
  await t.ask('again');
  await t.ask('stream', { stream: true });
  await t.status();
});

scenario('refresh/before-expired', { about: 'a token past its time is renewed before the request; one expiring soon too' }, async (t) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') }), t.oauth('b', { priority: 1, expiresAt: Date.now() + 120_000 }), t.oauth('c', { priority: 2, expiresAt: 0 }), t.oauth('d', { priority: 3, expiresAt: 'soon' }), t.oauth('e', { priority: 4, expiresAt: Math.floor(Date.now() / 1000) - 5 })] });
  await t.start();
  for (const name of ['a', 'b', 'c', 'd', 'e']) await t.ask(name, { path: `/tc-acct/${name}/v1/messages` });
  await t.status();
});

scenario('refresh/parallel', { about: 'eight requests, one refresh', unordered: true }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') })], stormRamp: { enabled: false } });
  p.on(TOKEN, (rec, q) => ({ ...q.tokens(rec, 'sk-ant-oat01', 'sk-ant-ort01'), before: 'token' }));
  await t.start();
  const all = Array.from({ length: 8 }, (_, i) => t.ask(`request ${i}`, { tag: `t${i}` }));
  await p.reached('token');
  await new Promise((r) => setTimeout(r, 150));
  t.record('requests while the token is renewed', p.requests.length);
  p.open('token');
  await Promise.all(all);
});

scenario('refresh/parallel-401', { about: 'five requests refused at once, one refresh', unordered: true }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')], stormRamp: { enabled: false } });
  p.on({ path: '/v1/messages' }, (rec, q) => (rec.headers.authorization.endsWith('-a-1') ? { ...unauthorized, before: 'all' } : q.message(rec)));
  await t.start();
  const all = Array.from({ length: 5 }, (_, i) => t.ask(`request ${i}`, { tag: `t${i}` }));
  await p.arrived(5);
  p.open('all');
  await Promise.all(all);
});

scenario('refresh/dead-token', { about: 'invalid_grant: the account needs a sign-in, another one serves, no second attempt' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
  p.on({ path: '/v1/messages', account: 'a' }, unauthorized);
  p.on(TOKEN, { status: 400, json: { error: 'invalid_grant', error_description: 'Refresh token expired' } });
  await t.start();
  await t.ask('ask');
  await t.ask('again');
  await t.ask('pinned to it', { path: '/tc-acct/a/v1/messages' });
  await t.status();
  await t.cli('cli status', ['status']);
  await t.restart();
  await t.status('status after a restart');
  t.edit((c) => { Object.assign(c.accounts[0], { accessToken: 'sk-ant-oat01-a-7', refreshToken: 'sk-ant-ort01-a-7' }); });
  p.rules = [];
  await t.post('reload with new tokens', '/teamclaude/reload');
  await t.ask('signed in again');
});

scenario('refresh/dead-token-alone', { about: 'the only account needs a sign-in' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') })] });
  p.on(TOKEN, { status: 401, json: { type: 'error', error: { type: 'invalid_grant', message: 'Refresh token not found or invalid' } } });
  await t.start();
  await t.ask('ask');
  await t.ask('again', { stream: true });
});

scenario('refresh/account-on-hold', { about: 'a hold with an appeal link' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') }), t.oauth('b', { expiresAt: t.in('-1h') })] });
  p.on({ ...TOKEN }, (rec) => ({ status: 403, json: { error: 'access_denied', error_description: 'account_on_hold', error_uri: rec.body.refresh_token.includes('-a-') ? 'https://claude.ai/appeal?x=1' : 'https://evil.example/x' } }));
  await t.start();
  await t.ask('ask');
  await t.status();
});

scenario('refresh/refused-by-something-else', { about: 'a 403 page which does not name the token: kept, held for 30 s' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') })] });
  p.on(TOKEN, { status: 403, body: '<html>Blocked</html>', headers: { 'content-type': 'text/html' } });
  await t.start();
  await t.ask('ask');
  await t.ask('held');
  await t.status();
});

scenario('refresh/rate-limited', { about: 'the token endpoint answers 429 with and without Retry-After' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') }), t.oauth('b', { priority: 1, expiresAt: t.in('-1h') })] });
  p.on(TOKEN, (rec) => ({ status: 429, json: { error: 'rate_limited' }, headers: rec.body.refresh_token.includes('-a-') ? { 'retry-after': '600' } : {} }));
  await t.start();
  await t.ask('ask');
  await t.ask('again');
  await t.status();
});

scenario('refresh/server-errors', { about: '5xx is tried three times, then the current token serves if it still can' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: Date.now() + 100_000 })] });
  p.on(TOKEN, { status: 503, body: 'down' });
  await t.start();
  await t.ask('ask');
  p.rules = [];
  p.on(TOKEN, { status: 500, body: 'once' }, 1);
  await t.ask('recovers');
});

scenario('refresh/odd-answers', { about: 'token answers without a rotation, without an expiry, without a token' }, async (t, p) => {
  t.config({ accounts: ['a', 'b', 'c', 'd'].map((n, i) => t.oauth(n, { priority: i, expiresAt: t.in('-1h') })) });
  p.on(TOKEN, (rec) => {
    const who = /-([a-d])-1$/.exec(rec.body.refresh_token)?.[1];
    return { json: { a: { access_token: 'sk-ant-oat01-a-2' }, b: { access_token: 'sk-ant-oat01-b-2', refresh_token: 'sk-ant-ort01-b-2', expires_at: t.sec('5h'), refresh_token_expires_in: 2592000 }, c: { token_type: 'Bearer' }, d: { access_token: 'sk-ant-oat01-d-2', refresh_token: '', expires_in: 'x' } }[who] };
  });
  await t.start();
  for (const name of ['a', 'b', 'c', 'd']) await t.ask(name, { path: `/tc-acct/${name}/v1/messages` });
  await t.status();
});

scenario('refresh/replaced-on-disk', { about: 'a sign-in saved while the refresh runs wins over its result' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') })] });
  p.on(TOKEN, (rec, q) => ({ ...q.tokens(rec, 'sk-ant-oat01', 'sk-ant-ort01'), before: 'token' }));
  await t.start();
  const asked = t.ask('ask');
  await p.reached('token');
  t.edit((c) => { Object.assign(c.accounts[0], { accessToken: 'sk-ant-oat01-a-9', refreshToken: 'sk-ant-ort01-a-9', expiresAt: t.in('8h') }); });
  p.open('token');
  await asked;
  await t.ask('again');
});

scenario('refresh/long-lived', { about: 'a long-lived token is never renewed; a 401 on it sidelines the account' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { longLived: true, refreshToken: undefined, expiresAt: t.in('300d') }), t.oauth('b', { priority: 1 })] });
  await t.start();
  await t.ask('serves');
  p.on({ path: '/v1/messages', account: 'a' }, unauthorized);
  await t.ask('refused');
  await t.status();
});

scenario('refresh/config-not-writable', { about: 'the renewed token cannot be saved: it serves, and the save is retried' }, async (t, p) => {
  const { chmodSync } = await import('node:fs');
  const dir = `${HOME}/.config`;
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') })] });
  await t.start();
  chmodSync(dir, 0o500);
  try {
    await t.ask('ask');
    chmodSync(dir, 0o700);
    await t.logged(/Saved refreshed token/);
  } finally { chmodSync(dir, 0o700); }
  await t.ask('again');
});

scenario('refresh/lock-held', { about: 'a dead process left the config lock; a live one holds it' }, async (t) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') })] });
  t.write(`${t.configPath}.lock`, JSON.stringify({ pid: 4_000_000, at: Date.now(), token: 'x' }));
  await t.start({ env: { TEAMCLAUDE_CONFIG_LOCK_WAIT_MS: '300' } });
  await t.ask('over a dead lock');
  t.write(`${t.configPath}.lock`, JSON.stringify({ pid: process.pid, at: Date.now(), token: 'y' }));
  await t.cli('priority under a held lock', ['priority', 'a', '3'], { env: { TEAMCLAUDE_CONFIG_LOCK_WAIT_MS: '300' } });
});
