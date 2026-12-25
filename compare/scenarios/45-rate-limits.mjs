// 429 in all its forms, quota that runs out, and what the client is told when nobody can serve.
import { scenario, sleep } from '../harness.mjs';
import { quotaHeaders } from '../provider.mjs';

const M = '/v1/messages';
const limited = (headers = {}, message = 'Rate limited') => ({ status: 429, headers, json: { type: 'error', error: { type: 'rate_limit_error', message } } });
const fast = { TEAMCLAUDE_HEADERLESS_429_RETRY_DELAY_MS: '50' };

scenario('429/quota-5h', { about: 'the 5-hour window rejected: the account rests, the next one serves; then all are spent' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
  const spent = (r5) => limited({ ...quotaHeaders({ status: 'rejected', u5: 1, r5, s5: 'rejected', u7: 0.4, r7: t.sec('4d'), s7: 'allowed' }), 'retry-after': '3600' });
  p.on({ path: M, account: 'a' }, spent(t.sec('2h')));
  await t.start();
  await t.ask('b serves');
  await t.ask('b serves at once');
  await t.status();
  p.on({ path: M, account: 'b' }, spent(t.sec('4h')));
  await t.ask('nobody serves');
  await t.ask('nobody serves, stream', { stream: true });
  await t.status('status when spent');
  await t.cli('cli status', ['status']);
  await t.restart();
  await t.ask('nobody serves after a restart');
});

scenario('429/quota-weekly', { about: 'the weekly window rejected' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
  p.on({ path: M, account: 'a' }, limited({ ...quotaHeaders({ status: 'rejected', u5: 0.2, r5: t.sec('2h'), s5: 'allowed', u7: 1, r7: t.sec('2d'), s7: 'rejected' }), 'retry-after': '172800' }));
  await t.start();
  await t.ask('b serves');
  await t.status();
});

scenario('429/quota-fable', { about: 'the Fable weekly window rejected: only Fable moves' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
  const h = quotaHeaders({ status: 'rejected', u5: 0.1, r5: t.sec('2h'), s5: 'allowed', u7: 0.5, r7: t.sec('2d'), s7: 'allowed', uf: 1, rf: t.sec('2d'), sf: 'rejected' });
  p.on({ path: M, account: 'a' }, (rec, q) => (/fable/.test(rec.body.model) ? limited(h) : q.message(rec)));
  await t.start();
  await t.ask('fable goes to b', { model: 'claude-fable-5' });
  await t.ask('fable again', { model: 'claude-fable-5' });
  await t.ask('opus stays on a');
  p.on({ path: M, account: 'b' }, (rec, q) => (/fable/.test(rec.body.model) ? limited(h) : q.message(rec)));
  await t.ask('fable has nowhere to go', { model: 'claude-fable-5' });
  await t.ask('opus still serves');
  await t.status();
});

scenario('429/short-retry-after', { about: 'a rate limit of one second: the other account at once; alone, the same one after the wait' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
  p.on({ path: M, account: 'a' }, limited({ 'retry-after': '1', 'anthropic-ratelimit-requests-limit': '100' }), 1);
  await t.start();
  await t.ask('hops');
  await t.ask('while a is paused');
  p.on({ path: M, account: 'b' }, limited({ 'retry-after': '1' }), 1);
  await t.ask('waits for b, pinned', { path: '/tc-acct/b/v1/messages' });
  await t.status();
});

scenario('429/both-limited', { about: 'both accounts limited in one request' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  p.on({ path: M }, limited({ 'retry-after': '1' }), 2);
  await t.start();
  await t.ask('ask');
  await t.status();
});

scenario('429/long-retry-after', { about: 'a rate limit longer than the proxy waits' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.on({ path: M }, limited({ 'retry-after': '120' }));
  await t.start({ env: { TEAMCLAUDE_RATE_LIMIT_ABSORB_MAX_SECONDS: '1' } });
  await t.ask('ask');
  await t.ask('ask again', { stream: true });
  await t.status();
});

scenario('429/no-headers', { about: 'a 429 about the request: retried once, then told to the client' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.on({ path: M }, limited({}, 'This request would exceed your limit'));
  await t.start({ env: fast });
  await t.ask('alone');
  t.edit((c) => { c.accounts.push(t.oauth('b')); });
  await t.post('second account', '/teamclaude/reload');
  await t.ask('follows the request to b');
  p.on({ path: M, account: 'a' }, limited(), 1);
  p.on({ path: M, account: 'b' }, (rec, q) => q.message(rec));
  await t.ask('b serves');
  await t.status();
});

scenario('429/should-not-retry', { about: 'x-should-retry: false goes straight to the client' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  p.on({ path: M }, limited({ 'x-should-retry': 'false', 'retry-after': '30' }));
  await t.start({ env: fast });
  await t.ask('ask');
  await t.status();
});

scenario('429/odd-retry-after', { about: 'Retry-After as a date, zero, negative, nonsense' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start({ env: { ...fast, TEAMCLAUDE_RATE_LIMIT_ABSORB_MAX_SECONDS: '2' } });
  for (const value of ['0', '-5', 'soon', 'Fri, 31 Dec 2999 23:59:59 GMT', '1.9']) {
    p.on({ path: M }, limited({ 'retry-after': value }), 1);
    await t.ask(value);
  }
});

scenario('429/redeem-nothing', { about: 'autoRedeemResets with nothing to redeem' }, async (t, p) => {
  t.config({ autoRedeemResets: true, accounts: [t.oauth('a')] });
  p.on({ path: M }, limited({ ...quotaHeaders({ status: 'rejected', u5: 0.2, r5: t.sec('2h'), s5: 'allowed', u7: 1, r7: t.sec('2d'), s7: 'rejected' }), 'retry-after': '172800' }));
  p.usage.set('a', { five_hour: { utilization: 20, resets_at: t.iso('2h') }, seven_day: { utilization: 100, resets_at: t.iso('2d') }, cedar_ember: { eligible: true, at_limit: true, exhausted: ['seven_day'], grants: [] } });
  await t.start();
  await t.ask('ask');
  await t.ask('asked while it is known to be spent');
  await t.status();
});

scenario('exhausted/messages', { about: 'who is told what when no account can serve' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { disabled: true }), t.oauth('b', { cordoned: true })], routes: [{ name: 'nowhere', match: ['claude-sonnet-*'], accounts: ['ghost'] }] });
  await t.start();
  await t.ask('disabled and cordoned');
  await t.ask('a route to nobody', { model: 'claude-sonnet-5' });
  t.edit((c) => { delete c.accounts[1].cordoned; c.accounts[1].disabled = true; });
  await t.post('reload', '/teamclaude/reload');
  await t.ask('all disabled');
  await t.req('codex without a codex account', { method: 'POST', path: '/backend-api/codex/responses', body: { model: 'gpt-5' } });
});

scenario('exhausted/hold', { about: 'holdSeconds: the request waits for a window that opens', timeout: 40_000 }, async (t, p) => {
  t.config({ holdSeconds: 6, accounts: [t.oauth('a')] });
  const week = t.sec('4d');
  p.on({ path: M }, async () => {
    await sleep(1000 - (Date.now() % 1000)); // answer at the start of a second, so that "retry in 4s" does not depend on when that was
    return limited({ ...quotaHeaders({ status: 'rejected', u5: 1, r5: Math.floor(Date.now() / 1000) + 4, s5: 'rejected', u7: 0.1, r7: week, s7: 'allowed' }), 'retry-after': '2' });
  }, 1);
  await t.start();
  await t.ask('held, then served');
});

scenario('exhausted/hold-runs-out', { about: 'holdSeconds spent without an account' }, async (t, p) => {
  t.config({ holdSeconds: 2, accounts: [t.oauth('a')] });
  p.on({ path: M }, limited({ ...quotaHeaders({ status: 'rejected', u5: 1, r5: t.sec('1h'), s5: 'rejected' }), 'retry-after': '3600' }));
  await t.start();
  await t.ask('held in vain');
});

scenario('threshold/switch', { about: 'an account that reaches the threshold is left before it is spent' }, async (t, p) => {
  t.config({ switchThreshold: 0.8, accounts: [t.oauth('a'), t.oauth('b'), t.oauth('c', { switchThreshold: 0.5 })] });
  t.quota('a', { status: 'allowed', u5: 0.79, r5: t.sec('2h'), u7: 0.3, r7: t.sec('3d') });
  t.quota('b', { status: 'allowed', u5: 0.1, r5: t.sec('3h'), u7: 0.3, r7: t.sec('4d') });
  t.quota('c', { status: 'allowed', u5: 0.6, r5: t.sec('1h'), u7: 0.3, r7: t.sec('5d') });
  await t.start();
  await t.ask('a at 79%');
  t.quota('a', { status: 'allowed', u5: 0.8, r5: t.sec('2h'), u7: 0.3, r7: t.sec('3d') });
  await t.ask('a reaches 80%');
  await t.ask('someone else');
  await t.ask('and again');
  t.quota('b', { status: 'allowed', u5: 0.81, r5: t.sec('3h'), u7: 0.3, r7: t.sec('4d') });
  t.quota('c', { status: 'allowed', u5: 0.51, r5: t.sec('1h'), u7: 0.3, r7: t.sec('5d') });
  await t.ask('next');
  await t.ask('after');
  await t.ask('last');
  await t.status();
});

scenario('threshold/per-bucket', { about: 'thresholds per bucket and per model family' }, async (t) => {
  t.config({ switchThreshold: { default: 0.9, unified7d: 0.5, unified7dFable: 0.3 }, accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
  t.quota('a', { status: 'allowed', u5: 0.7, r5: t.sec('2h'), u7: 0.2, r7: t.sec('3d'), uf: 0.35, rf: t.sec('3d') });
  t.quota('b', { status: 'allowed', u5: 0.1, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d'), uf: 0.1, rf: t.sec('3d') });
  await t.start();
  await t.ask('teach a', { model: 'claude-fable-5' });
  await t.ask('fable leaves', { model: 'claude-fable-5' });
  await t.ask('opus stays');
  t.quota('a', { status: 'allowed', u5: 0.7, r5: t.sec('2h'), u7: 0.55, r7: t.sec('3d') });
  await t.ask('weekly over 50%');
  await t.ask('opus leaves');
  await t.status();
});

scenario('threshold/api-key-limits', { about: 'token and request limits of an API key' }, async (t) => {
  t.config({ switchThreshold: 0.9, accounts: [t.key('k'), t.oauth('b', { priority: 5 })] });
  const h = (tokens, requests) => ({ 'anthropic-ratelimit-tokens-limit': '1000', 'anthropic-ratelimit-tokens-remaining': String(tokens), 'anthropic-ratelimit-tokens-reset': t.iso('1h'), 'anthropic-ratelimit-requests-limit': '50', 'anthropic-ratelimit-requests-remaining': String(requests), 'anthropic-ratelimit-requests-reset': t.iso('1h') });
  t.p.quota.set('k', h(500, 40));
  await t.start();
  await t.ask('half used');
  t.p.quota.set('k', h(50, 40));
  await t.ask('tokens nearly gone');
  await t.ask('b serves');
  await t.status();
});

scenario('threshold/max-usage', { about: 'maxUsage and allowExtraUsage: a hard cap, and spending past the threshold' }, async (t) => {
  t.config({ switchThreshold: 0.9, accounts: [t.oauth('a', { maxUsage: 0.5 }), t.oauth('b', { priority: 1, allowExtraUsage: true }), t.oauth('c', { priority: 2, maxUsage: { unified5h: 0.95, default: 0.99 } })] });
  t.quota('a', { status: 'allowed', u5: 0.55, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d') });
  t.quota('b', { status: 'allowed', u5: 0.93, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d') });
  t.quota('c', { status: 'allowed', u5: 0.96, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d') });
  await t.start();
  for (let i = 1; i <= 6; i++) await t.ask(`ask ${i}`);
  await t.ask('pinned over its cap', { path: '/tc-acct/a/v1/messages' });
  t.quota('b', { status: 'allowed', u5: 1, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d') });
  await t.ask('ask 7');
  await t.ask('ask 8');
  await t.status();
});

scenario('threshold/window-over', { about: 'a window whose reset has passed counts as empty', timeout: 30_000 }, async (t) => {
  t.config({ switchThreshold: 0.5, accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
  const soon = Math.floor(Date.now() / 1000) + 2;
  t.quota('a', { status: 'allowed', u5: 0.9, r5: soon, u7: 0.1, r7: t.sec('3d') });
  await t.start();
  await t.ask('teach a');
  t.p.quota.delete('a');
  await sleep(Math.max(0, soon * 1000 - Date.now()) + 300);
  t.mark();
  await sleep(5); // the phases overlap by a millisecond
  await t.ask('a again');
  await t.status();
});

scenario('storm/ramp', { about: 'after a switch the new account is loaded gradually', unordered: true }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')], stormRamp: { startConc: 1, stepConc: 1, stepMs: 60_000, windowMs: 120_000, pollMs: 5 } });
  t.quota('a', { status: 'allowed', u5: 0.99, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d') });
  await t.start();
  await t.ask('fills a');
  p.on({ path: M }, (rec, q) => ({ ...q.message(rec), before: `go-${rec.headers['x-tag']}` }));
  const asks = [1, 2, 3].map((i) => t.ask(`ask ${i}`, { tag: `t${i}` }));
  await p.arrived(2);
  await sleep(300);
  t.record('at the provider with one slot', p.requests.length - 1);
  for (const i of [1, 2, 3]) p.open(`go-t${i}`);
  await Promise.all(asks);
});

scenario('storm/window-over', { about: 'the window of the ramp ends between two requests: after a switch, and after a pause' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')], stormRamp: { startConc: 1, stepConc: 1, stepMs: 100, windowMs: 400, pollMs: 5 } });
  t.quota('a', { status: 'allowed', u5: 0.99, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d') });
  await t.start();
  await t.ask('fills a');
  await t.ask('switches to b');
  await sleep(700);
  await t.ask('b after its window');
  await t.ask('b again');
  p.on({ path: M, account: 'b' }, limited({ 'retry-after': '1', 'anthropic-ratelimit-requests-limit': '100' }), 1);
  await t.ask('waits b out');
  await sleep(700);
  await t.ask('b after the ramp of the pause');
  await t.status();
});

scenario('queue/full', { about: 'the per-origin queue: over it a 503', unordered: true }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')], stormRamp: { enabled: false } });
  p.on({ path: M }, (rec, q) => ({ ...q.message(rec), before: 'go' }));
  await t.start({ env: { TEAMCLAUDE_UPSTREAM_MAX_SOCKETS: '2', TEAMCLAUDE_UPSTREAM_MAX_QUEUE: '1' } });
  const asks = [];
  for (const i of [1, 2]) asks.push(t.ask(`sent ${i}`, { tag: `s${i}` }));
  await p.arrived(2);
  asks.push(t.ask('queued', { tag: 'q' }));
  await t.until('the queue holds one', async () => (await t.peek()).upstreamPool.queued === 1);
  await t.get('status', '/teamclaude/status');
  await t.ask('refused', { tag: 'r' });
  p.open('go');
  await Promise.all(asks);
});
