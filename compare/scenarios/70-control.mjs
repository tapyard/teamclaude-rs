// The control API under /teamclaude/.
import { utimesSync } from 'node:fs';
import { scenario, HOME, KEY } from '../harness.mjs';

scenario('control/status', { about: 'status, quota and forecasts with a varied pool' }, async (t) => {
  t.config({ switchThreshold: { default: 0.9, unified7d: 0.95 }, routes: [{ name: 'f', match: ['*fable*'], accounts: ['a'] }], quotaProbeSeconds: 0, accounts: [
    t.oauth('a', { displayOrder: 2, maxUsage: 0.9 }), t.oauth('b', { rateLimitTier: undefined, hasClaudeMax: false, hasClaudePro: true, priority: 3 }), t.key('k', { priority: 9, credit: { amount: 200, currency: 'USD', cycleStart: '2026-11-02' } }),
    t.codex('x'), t.oauth('off', { disabled: true, orgName: undefined }), t.key('z', { upstream: 'http://backend.test/anthropic', modelMap: { 'claude-opus-5': 'big' } })] });
  t.quota('a', { status: 'allowed', u5: 0.4, r5: t.sec('2h'), u7: 0.5, r7: t.sec('4d'), uf: 0.2, rf: t.sec('4d'), us: 0.3, rs: t.sec('4d') });
  await t.start();
  await t.status('fresh');
  await t.ask('ask', { model: 'claude-fable-5' });
  await t.ask('ask the key', { path: '/tc-acct/k/v1/messages' });
  await t.status('after');
  await t.get('quota', '/teamclaude/quota');
  await t.get('renamed path', '/teamrouter/quota');
  await t.get('with a query', '/teamclaude/status?x=1');
  await t.cli('cli status', ['status']);
});

scenario('control/errors', { about: 'bad bodies, unknown names, wrong methods, unknown routes' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  for (const path of ['switch', 'priority', 'disable', 'account-cordon', 'account-remove', 'account-release', 'threshold', 'session-pin']) {
    await t.post(`${path}: not json`, `/teamclaude/${path}`, '{oops');
    await t.post(`${path}: empty`, `/teamclaude/${path}`, {});
    await t.post(`${path}: null`, `/teamclaude/${path}`, 'null');
    await t.post(`${path}: unknown account`, `/teamclaude/${path}`, { account: 'nobody', priority: 1, disabled: true, cordoned: true, percent: 500, sessionId: 's' });
    await t.post(`${path}: wrong types`, `/teamclaude/${path}`, { account: 'a', priority: 'x', disabled: 'yes', cordoned: 1, percent: 'x', sessionId: 7 });
    await t.post(`${path}: too large`, `/teamclaude/${path}`, { account: 'x'.repeat(70_000) });
    await t.get(`${path}: GET`, `/teamclaude/${path}`);
  }
  for (const path of ['/teamclaude', '/teamclaude/', '/teamclaude/nope', '/teamrouter/nope', '/teamclaude/status/', '/teamclaude//status', '/teamclaude/%73tatus', '/teamclaudex', '/v0/management/x']) await t.get(`route ${path}`, path);
  await t.post('status by POST', '/teamclaude/status', {});
  await t.req('status by HEAD', { method: 'HEAD', path: '/teamclaude/status', auth: true });
});

scenario('control/cross-origin', { about: 'a web page cannot reach the control plane; host names are checked' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start();
  const evil = { Origin: 'https://evil.example' };
  await t.post('POST with an origin, with the key', '/teamclaude/switch', { account: 'b' }, { headers: evil });
  await t.post('POST from the same origin', '/teamclaude/switch', { account: 'b' }, { headers: { ...evil, 'Sec-Fetch-Site': 'same-origin' } });
  await t.post('POST cross-site', '/teamclaude/reload', null, { headers: { 'Sec-Fetch-Site': 'cross-site' } });
  await t.req('GET with an origin, no key', { path: '/teamclaude/status', headers: evil });
  await t.req('GET with an origin, with the key', { path: '/teamclaude/quota', headers: { ...evil, 'x-api-key': KEY } });
  await t.req('foreign host, no key', { path: '/teamclaude/quota', hostHeader: 'rebind.example:3456' });
  await t.req('foreign host, with the key', { path: '/teamclaude/quota', hostHeader: 'rebind.example:3456', headers: { 'x-api-key': KEY } });
  await t.req('preflight', { method: 'OPTIONS', path: '/teamclaude/switch', headers: { ...evil, 'Access-Control-Request-Method': 'POST' } });
});

scenario('control/reload', { about: 'everything a reload picks up from the config' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start();
  await t.post('nothing changed', '/teamclaude/reload');
  t.edit((c) => {
    c.accounts[0].name = 'renamed'; c.accounts[0].priority = 4; c.accounts[0].maxUsage = 0.7; c.accounts[0].unknownField = { kept: true };
    c.accounts.splice(1, 1); c.accounts.push(t.oauth('c'), t.key('k', { priority: 2 }));
    Object.assign(c, { switchThreshold: 0.5, distributeSessions: 'load', routes: [{ name: 'r', match: ['*'], accounts: ['c'] }], blockedModels: ['nope-*'], autoRedeemResets: true, autoRedeemMaxShare: 0.5, expiryRouting: { enabled: true }, sessionAdvice: { enabled: true, ask: true }, streamFailover: { hops: 0 }, quotaBarPercent: true, unknownTop: [1] });
  });
  await t.post('much changed', '/teamclaude/reload');
  await t.status();
  await t.ask('served by c');
  t.edit((c) => { c.adaptiveDistribution = { burnAlpha: 'x' }; c.accounts[0].id = undefined; });
  await t.post('a bad block', '/teamclaude/reload');
  t.write(t.configPath, '{ broken');
  await t.post('broken file', '/teamclaude/reload');
  await t.ask('still serves');
  t.write(t.configPath, JSON.stringify({ proxy: { port: 3456, apiKey: KEY }, accounts: [] }));
  await t.post('no accounts', '/teamclaude/reload');
  await t.ask('nobody');
});

scenario('control/remove-account', { about: 'removal over the control API' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b'), t.oauth('dup1', { name: 'twin (X)', orgName: 'X' }), t.oauth('dup2', { name: 'twin (Y)', orgName: 'Y' })] });
  await t.start();
  await t.post('ambiguous', '/teamclaude/account-remove', { account: 'twin' });
  await t.post('by organisation', '/teamclaude/account-remove', { account: 'twin', org: 'Y' });
  await t.post('a', '/teamclaude/account-remove', { account: ' a ' });
  await t.ask('b serves');
  await t.status();
});

scenario('control/threshold', { about: 'the threshold set over the control API' }, async (t) => {
  t.config({ switchThreshold: { default: 0.9, unified7d: 0.5 }, accounts: [t.oauth('a')] });
  await t.start();
  await t.post('number', '/teamclaude/threshold', { percent: 87.65 });
  await t.post('string', '/teamclaude/threshold', { percent: '90' });
  for (const percent of [0, 0.9, 100.1, null, 'x', [], true]) await t.post(`refused ${JSON.stringify(percent)}`, '/teamclaude/threshold', { percent });
  await t.status();
});

scenario('control/drain', { about: 'drain and undrain; SIGTERM with drainTimeoutSeconds' }, async (t, p) => {
  t.config({ proxy: { drainTimeoutSeconds: 10 }, accounts: [t.oauth('a')] });
  await t.start();
  await t.post('drain', '/teamclaude/drain');
  await t.ask('refused');
  await t.get('status answers', '/teamclaude/quota');
  await t.post('undrain', '/teamclaude/undrain');
  await t.ask('served');
  p.on({ path: '/v1/messages' }, (rec, q) => ({ ...q.message(rec), before: 'finish' }));
  const last = t.ask('in flight at the end', { stream: true });
  await p.reached('finish');
  await t.stop({ wait: false });
  await t.logged(/Draining: refusing/);
  await t.ask('a new connection during the drain');
  p.open('finish');
  await last;
  await t.stop({ signal: 0 });
});

scenario('control/shutdown', { about: 'SIGTERM, SIGINT and SIGHUP with a request in flight and no drain', expected: ['cut'] }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  for (const signal of ['SIGTERM', 'SIGINT', 'SIGHUP']) {
    await t.start();
    p.on({ path: '/v1/messages' }, { hang: true }, 1);
    const n = p.requests.length;
    const last = t.ask(`cut by ${signal}`);
    await p.arrived(n + 1);
    await t.stop({ signal, label: signal });
    await last;
  }
});

scenario('control/logs', { about: 'logDir: what a request log holds, redaction, truncation, levels' }, async (t) => {
  t.config({ logDir: `${HOME}/logs`, logMaxBodyBytes: 200, accounts: [t.oauth('a'), t.key('k', { modelMap: { 'claude-opus-5': 'mapped' } })] });
  await t.start();
  await t.ask('oauth', { headers: { Cookie: 'c=1' } });
  await t.ask('stream', { stream: true });
  await t.ask('key, rewritten', { path: '/tc-acct/k/v1/messages' });
  await t.ask('large', { text: 'w'.repeat(3000) });
  await t.req('not found', { path: '/v1/none' });
  await t.stop();
  t.edit((c) => { c.logLevel = 'headers'; });
  await t.start();
  await t.ask('headers only');
});

scenario('control/log-retention', { about: 'old request logs are removed at the start, everything else in the directory stays' }, async (t) => {
  t.config({ logDir: `${HOME}/logs`, logRetentionHours: 1, accounts: [t.oauth('a')] });
  const old = new Date('2026-01-01T00:00:00Z');
  for (const name of ['20260101_000000.000_00001.log', '20260101_000000.000_00002.log', 'notes.txt', '20260101_000000.log']) {
    t.write(`~/logs/${name}`, 'x');
    if (!name.includes('00002')) utimesSync(`${HOME}/logs/${name}`, old, old);
  }
  await t.start();
  await t.logged(/expired request log/);
  t.edit((c) => { c.logRetentionHours = 0; });
  t.write('~/logs/20260101_000000.000_00003.log', 'x');
  utimesSync(`${HOME}/logs/20260101_000000.000_00003.log`, old, old);
  await t.restart();
  await t.ask('ask');
});

scenario('control/fleet-forecast', { about: 'the forecast made from a quota series of the last days' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { rateLimitTier: 'default_claude_max_5x' }), t.oauth('new')] });
  // Fifty hours of samples a quarter of an hour apart.
  const rows = (share) => Array.from({ length: 200 }, (_, i) => {
    const ago = 200 - i;
    return [t.in(`-${ago * 15}m`), Math.round((share * i) / 2) / 1000, t.in('4d'), ((i % 20) * share) / 200, t.in('2h')];
  });
  t.write('~/.config/teamclaude.quota-series.json', JSON.stringify({ version: 1, accounts: { [t.oauth('a').id]: rows(5), [t.oauth('b').id]: [...rows(7), ['bad']], ghost: rows(1) } }));
  t.quota('a', { status: 'allowed', u5: 0.2, r5: t.sec('2h'), u7: 0.5, r7: t.sec('4d') });
  t.quota('b', { status: 'allowed', u5: 0.3, r5: t.sec('2h'), u7: 0.7, r7: t.sec('4d') });
  await t.start();
  for (const n of ['a', 'b']) await t.ask(`teach ${n}`, { path: `/tc-acct/${n}/v1/messages` });
  await t.status();
  await t.cli('cli status', ['status']);
});
