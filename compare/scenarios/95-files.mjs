// Starts, restarts, and the files the two versions hand to each other.
import { readFileSync, writeFileSync } from 'node:fs';
import { scenario, HOME, KEY, ROOT } from '../harness.mjs';
import { quotaHeaders } from '../provider.mjs';

const M = '/v1/messages';

scenario('start/refusals', { about: 'configs a server does not start with, a port in use, one it may not use' }, async (t) => {
  t.config({ accounts: [] });
  await t.start({ label: 'no accounts' });
  t.config({ accounts: [{ name: 'a', type: 'oauth' }, { name: 'b', type: 'apikey' }] });
  await t.start({ label: 'accounts without credentials' });
  t.config({ accounts: [t.oauth('a')], adaptiveDistribution: { minReserve: 0.5, maxReserve: 0.1 } });
  await t.start({ label: 'a bad adaptive block' });
  t.config({ accounts: [t.oauth('a')], adaptiveDistribution: { nonsense: 1 } });
  await t.start({ label: 'an unknown adaptive field' });
  t.write(t.configPath, '{ nope');
  await t.start({ label: 'broken json' });
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  await t.cli('port in use', ['server', '--headless']);
});

scenario('start/first-config', { about: 'account ids made on the first start and kept, unknown fields kept, a state file that is broken' }, async (t) => {
  const { id: _1, ...a } = t.oauth('a');
  const { id: _2, ...k } = t.key('k');
  t.write(t.configPath, JSON.stringify({ zebra: 1, accounts: [{ ...a, note: 'mine' }, k, { ...k, name: 'k2', id: 'dup' }, { ...k, name: 'k3', id: 'dup' }], proxy: { apiKey: KEY, port: 3456, custom: { deep: [1, { x: null }] } }, alpha: 'ünï' }));
  t.write(t.statePath, 'not json');
  await t.start();
  await t.ask('ask');
  t.record('config after the start', t.readJson());
  await t.restart();
  await t.ask('ask again');
});

scenario('start/odd-values', { about: 'config values of the wrong kind and what is said about them' }, async (t) => {
  t.config({ proxy: { drainTimeoutSeconds: 'soon', maxBodyBytes: 'x', usageDimensions: 'x', clientKeys: 'x', mcp: 1 }, switchThreshold: 'high', stormRamp: { startConc: -1, pollMs: 1, enabled: 'yes', what: 1 }, sessionTitles: 7, routes: 'x', streamFailover: { hops: -1, retries: 99 }, eventLogging: 5, autoRedeemMaxShare: 7, autoRedeemMinDaysToReset: -1, autoRedeemMaxPerDay: 'x', expiryRouting: 'x',
    accounts: [t.oauth('a', { maxUsage: 'x', switchThreshold: 5, allowExtraUsage: 'yes', routing: 'nope://x' }), t.key('k', { allowExtraUsage: true, preferExtraUsage: true, routing: 'http://127.0.0.1:3456' }), t.oauth('m', { models: ['claude-haiku-5'] })] });
  await t.start();
  await t.ask('ask');
  await t.ask('haiku', { model: 'claude-haiku-5' });
  await t.status();
});

scenario('start/priority-not-a-number', { about: 'a priority that is no number' }, async (t) => {
  t.config({ accounts: [t.oauth('a', { priority: 'high' }), t.oauth('b', { priority: '3' }), t.oauth('c', { priority: 5 })] });
  await t.start();
  await t.ask('ask');
});

scenario('start/blocked-models-not-a-list', { about: 'blockedModels as a string' }, async (t) => {
  t.config({ blockedModels: 'x', accounts: [t.oauth('a')] });
  await t.start();
  await t.ask('ask');
  await t.post('reload', '/teamclaude/reload');
  await t.ask('ask after a reload');
});

scenario('start/open-files', { about: 'a low soft limit of open files is raised to the hard one' }, async (t) => {
  writeFileSync(`${ROOT}/frugal`, '#!/bin/sh\nulimit -Sn 512\nexec "$@"\n');
  t.config({ accounts: [t.oauth('a')] });
  await t.start({ cmd: ['/bin/sh', `${ROOT}/frugal`, ...t.side.cmd] });
  t.record('limits', readFileSync(`/proc/${t.server.pid}/limits`, 'utf8').split('\n').filter((l) => /open files/.test(l)));
});

scenario('start/environment', { about: 'TEAMCLAUDE_HOST, a proxy.host, TEAMROUTER_ names, --activity-log, --log-to' }, async (t) => {
  t.config({ proxy: { host: '0.0.0.0' }, accounts: [t.oauth('a')] });
  await t.start({ env: { TEAMCLAUDE_HOST: '127.0.0.1' }, args: ['--activity-log', `${HOME}/activity.log`, '--log-to', `${HOME}/logs/deep`] });
  await t.req('not reachable from elsewhere', { host: '198.18.0.99', path: '/teamclaude/quota', auth: true });
  await t.ask('ask', { session: 'abcdef-123', headers: { 'x-api-key': KEY }, body: { output_config: { effort: 'high' }, thinking: { type: 'adaptive' } } });
  await t.ask('stream', { stream: true });
  await t.ask('refused', { path: '/v1/../x' });
  await t.restart({ env: { TEAMROUTER_HOST: '0.0.0.0', TEAMCLAUDE_HOST: '127.0.0.1' }, args: ['--no-tui'] });
  await t.req('reachable from elsewhere', { host: '198.18.0.99', path: '/teamclaude/quota', auth: true });
});

scenario('restart/state', { about: 'quota, holds, refusals, client usage and errors over a restart' }, async (t, p) => {
  t.config({ proxy: { clientKeys: [{ name: 'laptop', key: 'tc-laptop' }], usageDimensions: [{ name: 'project', header: 'x-project' }] }, distributeSessions: 'adaptive', accounts: [t.oauth('a'), t.oauth('b'), t.oauth('c'), t.codex('x')] });
  t.quota('a', { status: 'allowed', u5: 0.3, r5: t.sec('2h'), u7: 0.4, r7: t.sec('4d'), uf: 0.6, rf: t.sec('4d') });
  p.on({ path: M, account: 'b' }, { status: 429, headers: { ...quotaHeaders({ status: 'rejected', u5: 1, r5: t.sec('3h'), s5: 'rejected', u7: 0.2, r7: t.sec('5d'), s7: 'allowed' }), 'retry-after': '3600' }, json: { type: 'error', error: { type: 'rate_limit_error', message: 'x' } } });
  p.on({ path: M, account: 'c' }, { status: 401, json: {} });
  p.on({ path: '/v1/oauth/token' }, { status: 400, json: { error: 'invalid_grant' } });
  t.codexQuota('x', { five: [12, t.sec('3h')], week: [34, t.sec('5d')], plan: 'pro' });
  await t.start();
  await t.ask('a', { path: `/tc-acct/a${M}`, model: 'claude-fable-5', session: 's1', headers: { 'x-api-key': 'tc-laptop', 'x-project': 'alpha' } });
  await t.ask('b', { path: `/tc-acct/b${M}` });
  await t.ask('c', { path: `/tc-acct/c${M}` });
  await t.req('x', { method: 'POST', path: '/backend-api/codex/responses', body: { model: 'gpt-5', stream: true } });
  await t.status('status before');
  await t.restart();
  await t.status('status after');
  await t.ask('ask', { session: 's2' });
  await t.restart({ args: [] });
  await t.status('status after another one');
});

/** One version works on the files another one left. In the reference run every turn is the sample's. */
const turns = (order) => async (t, p) => {
  const cmd = { node: t.node.cmd, tested: t.side.cmd };
  t.config({ distributeSessions: true, persistSessionAffinity: true, unknownTop: { z: 1, a: [1.5, null, 'é'] }, proxy: { usageHistory: true, usageHistorySessions: true, clientKeys: [{ name: 'laptop', key: 'tc-laptop', note: 'kept', other: 1 }], usageDimensions: [{ name: 'project', header: 'x-project' }] },
    accounts: [t.oauth('a', { unknownField: true, expiresAt: t.in('-1h') }), t.oauth('b'), t.key('k', { priority: 3, credit: { amount: 20, cycleStart: '2026-01-15' } }), t.codex('x')] });
  t.quota('a', { status: 'allowed', u5: 0.3, r5: t.sec('2h'), u7: 0.4, r7: t.sec('4d'), uf: 0.6, rf: t.sec('4d') });
  t.quota('b', { status: 'allowed', u5: 0.1, r5: t.sec('3h'), u7: 0.2, r7: t.sec('5d') });
  t.codexQuota('x', { five: [12, t.sec('3h')], week: [34, t.sec('5d')], plan: 'pro' });
  for (const [i, who] of order.entries()) {
    await t.start({ cmd: cmd[who] });
    await t.status(`turn ${i + 1}, status at the start`);
    for (const s of ['s1', 's2', 's3']) await t.ask(`turn ${i + 1}, ${s}`, { session: s, text: `conversation ${s}`, headers: { 'x-api-key': 'tc-laptop', 'x-project': `p${i}` } });
    await t.ask(`turn ${i + 1}, key`, { path: `/tc-acct/k${M}` });
    await t.req(`turn ${i + 1}, codex`, { method: 'POST', path: '/backend-api/codex/responses', body: { model: 'gpt-5', stream: true } });
    await t.cli(`turn ${i + 1}, an edit`, ['priority', 'b', String(i)], { cmd: cmd[who] });
    await t.get(`turn ${i + 1}, usage`, '/teamclaude/usage?window=24h');
    await t.stop();
    t.record(`turn ${i + 1}, files`, { config: t.readJson(), state: t.readJson(t.statePath) });
  }
};
scenario('files/node-tested-node', { about: 'config, state and usage history: the sample writes, the version under test goes on, the sample reads again' }, turns(['node', 'tested', 'node']));
scenario('files/tested-node-tested', { about: 'the same the other way round' }, turns(['tested', 'node', 'tested']));

scenario('files/two-writers', { about: 'both versions change one config at the same time: nothing is lost', unordered: true }, async (t) => {
  t.config({ accounts: Array.from({ length: 6 }, (_, i) => t.key(`k${i}`)) });
  await Promise.all(Array.from({ length: 6 }, (_, i) => t.cli(`priority of k${i}`, ['priority', `k${i}`, String(i + 1)], { cmd: i % 2 ? t.node.cmd : t.side.cmd })));
  t.record('priorities', t.readJson().accounts.map((a) => a.priority));
});

// --- the names -------------------------------------------------------------------------------------------------------------------

/** Everything an installation keeps, under names that both versions give it. */
scenario('names/old-installation', { about: 'a full installation of the sample: the version under test uses every file where it is, then the sample goes on' }, async (t) => {
  const dir = '.config';
  await t.cli('import', ['import', '--json', JSON.stringify({ accessToken: 'sk-ant-oat01-a-1', refreshToken: 'sk-ant-ort01-a-1', expiresAt: t.in('8h') })], { cmd: t.node.cmd });
  t.edit((c) => { Object.assign(c.proxy, { port: 3456, apiKey: 'tc-proxy-key', usageHistory: true }); c.accounts.push(t.key('k', { priority: 3 })); });
  t.write(`~/${dir}/teamclaude.callback.json`, { access_token: 'cb-at-1', refresh_token: 'cb-rt-1', expires_in: 360000, client_id: 'cb', obtained_at: t.in('-10m'), signed_in_at: t.in('-10m') });
  t.write(`~/${dir}/update-check.json`, { checkedAt: 1, latest: '1.1.34' });
  t.write(`~/${dir}/teamclaude-local-ai/images/kept.txt`, 'kept');
  t.write(`~/${dir}/teamclaude-crash.log`, 'an old crash\n');
  const listed = () => Object.keys(t.listing(dir));
  const ca = () => t.files(`${dir}/teamclaude-ca.pem`)?.join('\n');
  let before = null;
  for (const [turn, cmd] of [['the sample', t.node.cmd], ['the version under test', t.side.cmd], ['the sample again', t.node.cmd]]) {
    await t.start({ cmd });
    await t.ask(`${turn}: a request`, { session: 's1', text: turn });
    await t.cli(`${turn}: env`, ['env'], { cmd });
    await t.cli(`${turn}: priority`, ['priority', 'k', '4'], { cmd });
    await t.stop();
    // The certificate that clients were given stays the same, too.
    t.record(`${turn}: files`, { listed: listed(), 'same CA': before === null || before === ca() });
    before = ca();
  }
});

scenario('names/new-installation', { fresh: true, about: 'a config the version under test made, which the sample finds and goes on with' }, async (t) => {
  await t.cli('import', ['import', '--json', JSON.stringify({ accessToken: 'sk-ant-oat01-a-1', refreshToken: 'sk-ant-ort01-a-1', expiresAt: t.in('8h') })]);
  for (const [turn, cmd] of [['the version under test', t.side.cmd], ['the sample', t.node.cmd], ['the version under test again', t.side.cmd]]) {
    await t.start({ cmd });
    await t.ask(`${turn}: a request`, { session: 's1', text: turn });
    await t.cli(`${turn}: accounts`, ['accounts'], { cmd });
    await t.stop();
  }
});

scenario('names/both-configs', { about: 'teamrouter.json beside teamclaude.json: both versions take the first' }, async (t) => {
  t.config({ accounts: [t.key('old')] });
  t.write('~/.config/teamrouter.json', { proxy: { port: 3456, apiKey: 'tc-proxy-key' }, accounts: [t.key('new')] });
  await t.start();
  await t.ask('ask');
  await t.cli('accounts', ['accounts']);
  await t.cli('accounts, the sample', ['accounts'], { cmd: t.node.cmd });
});
