// Three minutes in the life of a server, for what has a fixed period: the saves and samples of every minute, the default windows, holds
// of half a minute and more, the timeouts of two minutes. Not part of an ordinary run: `run.mjs --slow`, or `--scenario 'slow/*'`.
//
// Every step stands at a second counted from the start, some seconds away from whatever the server does by itself.
import { existsSync } from 'node:fs';
import { scenario, seen, sleep, client } from '../harness.mjs';
import { messageEvents, quotaHeaders } from '../provider.mjs';

const M = '/v1/messages';
const slow = (over) => ({ slow: true, timeout: 300_000, ...over });
const limited = (headers) => ({ status: 429, headers, json: { type: 'error', error: { type: 'rate_limit_error', message: 'Rate limited' } } });

/** `await at(35)`: the 35th second after now. */
function clock() {
  const start = Date.now();
  return async (seconds) => {
    const left = start + seconds * 1000 - Date.now();
    if (left < -2000) throw new Error(`second ${seconds} came ${-left} ms late`);
    await sleep(Math.max(0, left));
  };
}

scenario('slow/switch-and-saves', slow({ about: 'the default settings: a switch, its ramp, a pause, and what the saves of every minute leave for a crash' }), async (t, p) => {
  t.config({ proxy: { usageHistory: true }, persistSessionAffinity: true, accounts: [t.oauth('a', { refreshTokenExpiresAt: t.in('5d') }), t.oauth('b')] });
  t.quota('a', { status: 'allowed', u5: 0.5, r5: t.sec('2h'), u7: 0.4, r7: t.sec('4d') });
  t.quota('b', { status: 'allowed', u5: 0.1, r5: t.sec('3h'), u7: 0.2, r7: t.sec('5d') });
  await t.start();
  const at = clock();
  await t.ask('0 s: a', { session: 's1' });
  p.on({ path: M, account: 'a' }, limited({ ...quotaHeaders({ status: 'rejected', u5: 1, r5: t.sec('2h'), s5: 'rejected', u7: 0.5, r7: t.sec('4d'), s7: 'allowed' }), 'retry-after': '7200' }));
  await at(2);
  await t.ask('2 s: a is spent, b takes over', { session: 's1' });
  for (const s of [10, 20, 28]) { await at(s); await t.ask(`${s} s: in the ramp of b`, { session: 's1' }); }
  for (const s of [35, 38, 50]) { await at(s); await t.ask(`${s} s: after it`, { session: 's2' }); }
  await at(55);
  t.record('55 s: a state on disk', existsSync(t.statePath));
  await at(65);
  t.record('65 s: the state', t.readJson(t.statePath));
  t.record('65 s: the quota series', t.readJson('~/.config/teamclaude.quota-series.json'));
  p.on({ path: M, account: 'b' }, limited({ 'retry-after': '8' }), 1);
  await at(70);
  await t.ask('70 s: waits for b', { session: 's2' });
  await at(100);
  await t.ask('100 s: b', { session: 's2', stream: true });
  await at(125);
  t.record('125 s: the sessions of the state', t.readJson(t.statePath).affinity);
  await at(155);
  await t.status('155 s: s1 is no longer active');
  await at(170);
  await t.ask('170 s: the last one', { session: 's3' });
  await at(185);
  await t.stop({ signal: 'SIGKILL' });
  await t.start();
  await t.status('after the crash');
  await t.get('usage after the crash', '/teamclaude/usage?window=5h');
});

scenario('slow/tokens-and-probes', slow({ about: 'tokens that end while the quota probe runs, the floor of forced renewals, the credit report', unordered: 'requests' }), async (t, p) => {
  t.config({ quotaProbeSeconds: 45, accounts: [t.oauth('a', { expiresAt: Date.now() + 340_000 }), t.oauth('b', { priority: 1 }), t.key('k', { priority: 2, credit: { amount: 20, currency: 'usd', cycleStart: '2026-01-15', adminKey: 'sk-ant-admin01-k', refreshMinutes: 1 } })] });
  const usage = (used) => ({ five_hour: { utilization: used, resets_at: t.iso('2h') }, seven_day: { utilization: used / 2, resets_at: t.iso('4d') } });
  p.usage.set('a', usage(10)); p.usage.set('b', usage(20));
  // Well after the tick that asked, so that the minute is not over at the next one.
  p.on({ path: '/v1/organizations/cost_report' }, () => ({ delay: 500, json: { data: [{ starting_at: new Date(Date.now() - 7200_000).toISOString(), results: [{ currency: 'USD', amount: 250 }] }], has_more: false } }));
  p.expiresIn = 350; // due 50 s later
  await t.start();
  const at = clock();
  const token = async (label) => { t.record(label, p.requests.filter((r) => r.path === '/v1/oauth/token').map((r) => `${r.account} ${r.body?.refresh_token ?? ''}`)); };
  await at(5);
  await t.ask('5 s: a');
  p.on({ path: M, account: 'b' }, { status: 401, json: { type: 'error', error: { type: 'authentication_error', message: 'OAuth token has expired' } } }, 1);
  await at(10);
  await t.ask('10 s: a 401 on b', { path: '/tc-acct/b/v1/messages' });
  p.on({ path: M, account: 'b' }, { status: 401, json: { type: 'error', error: { type: 'authentication_error', message: 'OAuth token has expired' } } }, 1);
  await at(14);
  await t.ask('14 s: another, too soon to renew', { path: '/tc-acct/b/v1/messages' });
  await at(30);
  await t.ask('30 s: b again', { path: '/tc-acct/b/v1/messages' });
  await token('30 s: renewals');
  await at(52);
  await t.ask('52 s: a after its token was due');
  await token('52 s: renewals');
  p.usage.set('a', usage(99));
  await at(97);
  await t.ask('97 s: the probe has found a spent');
  await at(125);
  p.usage.set('a', usage(30));
  await at(140);
  p.expiresIn = 28800;
  await t.status('140 s: a is free again');
  await at(160);
  await t.ask('160 s: a again');
  await at(185);
  await token('185 s: renewals');
  await t.status('185 s');
});

scenario('slow/holds', slow({ about: 'accounts that rest for half a minute and a minute, answers kept for ten seconds, the exit address kept for thirty' }), async (t, p) => {
  t.config({ proxy: { usageHistory: true }, egress: { pin: ['203.0.113.7'] }, accounts: [t.key('k'), t.oauth('r', { priority: 1, routing: 'http://proxy.test:3128' }), t.oauth('a', { priority: 2 })] });
  p.on({ path: M, account: 'k' }, { status: 401, json: { type: 'error', error: { type: 'authentication_error', message: 'invalid x-api-key' } } }, 1);
  p.proxyMode = 'refuse';
  await t.start();
  const at = clock();
  await t.ask('0 s: a rejected key');
  await t.ask('0 s: a proxy that refuses');
  p.proxyMode = null;
  const usage = (label) => t.get(label, '/teamclaude/usage?window=5h');
  await usage('0 s: usage');
  await at(5);
  await t.ask('5 s: k and r rest');
  await usage('5 s: usage, from memory');
  await at(15);
  await usage('15 s: usage, read again');
  await at(25);
  await t.ask('25 s: they still do');
  await at(36);
  await t.ask('36 s: r is back');
  await at(55);
  await t.ask('55 s: k is not');
  await at(66);
  await t.ask('66 s: k is back');
  const stall = async () => { process.kill(t.server.pid, 'SIGSTOP'); await sleep(1800); process.kill(t.server.pid, 'SIGCONT'); };
  for (const s of [70, 75, 110]) { await at(s); await stall(); } // the second is within half a minute of the first: counted, not said
  await at(114);
  await t.ask('114 s: serves on');
  await t.status();
});

scenario('slow/idle', slow({ about: 'connections where nothing happens: a kept one, a tunnel, a websocket, a provider that never answers or stops halfway', unordered: true, expected: ['mute'] }), async (t, p) => {
  t.config({ accounts: [t.oauth('a')], stormRamp: { enabled: false } });
  p.on({ path: M, tag: 'mute' }, { hang: true });
  const [first, second, ...rest] = messageEvents();
  p.on({ path: M, tag: 'halfway' }, { sse: [first, second, { untilClosed: true }] });
  p.on({ path: M, tag: 'drowsy' }, { sse: [first, second, { sleep: 50_000 }, ...rest.slice(0, 1), { sleep: 50_000 }, ...rest.slice(1, 2), { sleep: 50_000 }, ...rest.slice(2)] });
  await t.start();
  const began = Date.now();
  const at = clock();
  /** Resolves with the ten seconds in which `what` ended; the two versions may differ by a moment. */
  const ended = (sock) => new Promise((r) => {
    const done = () => { const s = (Date.now() - began) / 1000; r(`${Math.round(s / 10) * 10} s`); };
    if (sock.destroyed || sock.readableEnded) done(); else { sock.once('end', done); sock.once('close', done); }
  });
  const kept = await client.connect();
  await t.ask('on a kept connection', { sock: kept, keep: true, tag: 'kept' });
  const tunnel = await client.connectTunnel('plain.test:80');
  t.record('a tunnel', tunnel.status);
  const ws = await client.open({ path: '/v1/session_ingress/ws/1', headers: { Connection: 'Upgrade', Upgrade: 'websocket', 'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==', 'Sec-WebSocket-Version': '13', Authorization: 'Bearer client-own' } }); // gitleaks:allow
  await ws.until((x) => x.text().includes('hello;'));
  const ends = [['the kept connection was closed after', kept], ['the tunnel was closed after', tunnel.sock]].map(async ([label, sock]) => t.record(label, await Promise.race([ended(sock), sleep(170_000).then(() => 'not closed')])));
  const asks = ['mute', 'halfway', 'drowsy'].map(async (tag) => {
    await t.ask(tag, { tag, stream: tag !== 'mute', timeout: 175_000 });
    t.record(`${tag} ended after`, `${Math.round((Date.now() - began) / 10_000) * 10} s`);
  });
  // The provider closes its side of a kept connection after a minute.
  await at(75);
  await t.ask('75 s: after a minute of silence', { tag: 'later' });
  await at(140);
  ws.sock.write('ping');
  t.record('140 s: the websocket still answers', await ws.until((x) => x.text().includes('echo:ping'), 5000));
  t.record('its frames', { ...seen(ws), frames: ws.text() });
  ws.sock.destroy();
  await Promise.all([...ends, ...asks]);
  await t.status();
});
