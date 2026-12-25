// What a running server does when time goes by: the windows, pauses and intervals which a setting or a file can make short enough to
// outlive here. Those with a fixed length are in 98-slow.mjs.
import { chmodSync, writeFileSync } from 'node:fs';
import { scenario, sleep, ROOT } from '../harness.mjs';
import { quotaHeaders } from '../provider.mjs';

const M = '/v1/messages';
const limited = (headers) => ({ status: 429, headers, json: { type: 'error', error: { type: 'rate_limit_error', message: 'Rate limited' } } });
const spent = (t, r5, rest = {}) => limited({ ...quotaHeaders({ status: 'rejected', u5: 1, r5: t.sec(r5), s5: 'rejected', u7: 0.4, r7: t.sec('4d'), s7: 'allowed' }), 'retry-after': '3600', ...rest });

scenario('time/ramp-window', { about: 'requests during the storm control of a switch and after its window' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')], stormRamp: { stepMs: 200, windowMs: 1000, pollMs: 5 } });
  p.on({ path: M, account: 'a' }, spent(t, '2h'));
  await t.start();
  await t.ask('a is spent, b serves');
  await t.ask('inside the window');
  await sleep(1200);
  await t.ask('after the window');
  await t.ask('and again', { stream: true });
  await t.status();
});

scenario('time/pause-over', { about: 'a 429 pause and the ramp behind it run out' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })], stormRamp: { stepMs: 200, windowMs: 1000, pollMs: 5 } });
  p.on({ path: M, account: 'a' }, limited({ 'retry-after': '2' }), 1);
  await t.start();
  await t.ask('a pauses, b serves');
  await t.ask('during the pause');
  await sleep(2200);
  await t.ask('a is back');
  await sleep(1200);
  await t.ask('after the ramp of a');
  await t.status();
});

scenario('time/throttle-floor', { about: 'the last account rests, and is tried again after the floor of a hold' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.on({ path: M }, spent(t, '2h'), 1);
  await t.start({ env: { TEAMCLAUDE_THROTTLE_PROBE_FLOOR_MS: '1500' } });
  await t.ask('spent');
  await t.ask('refused here');
  await sleep(1700);
  await t.ask('tried again');
  await t.status();
});

scenario('time/stale-readings', { about: 'a rejected status and a spent family are not believed for ever' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
  t.quota('a', { status: 'rejected', u5: 0.2, r5: t.sec('2h'), u7: 0.3, r7: t.sec('4d'), uf: 1, rf: t.sec('4d'), sf: 'rejected' });
  await t.start({ env: { TEAMCLAUDE_STATUS_STALE_MS: '1500', TEAMCLAUDE_FAMILY_STALE_MS: '1500' } });
  await t.ask('teach a');
  t.p.quota.delete('a');
  await t.ask('Fable goes elsewhere', { model: 'claude-fable-5' });
  await t.ask('so does Opus');
  await sleep(1700);
  await t.ask('Fable is back', { model: 'claude-fable-5' });
  await t.ask('and Opus');
  await t.status();
});

scenario('time/token-renewed-again', { about: 'a renewed token comes near its end, and ends' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { expiresAt: t.in('-1h') })] });
  p.expiresIn = 302; // five minutes before its end a token is due
  await t.start();
  await t.ask('renewed');
  await t.ask('not yet due');
  await sleep(2300);
  p.expiresIn = 2;
  await t.ask('due');
  await sleep(2100);
  p.expiresIn = 28800;
  await t.ask('ended');
  await t.ask('fresh');
});

scenario('time/probe-rounds', { about: 'quotaProbeSeconds: the rounds after the first', unordered: 'requests', timeout: 40_000 }, async (t, p) => {
  const rounds = (n) => p.arrived(2 * n, (r) => r.path.startsWith('/api/oauth/usage'));
  const usage = (used) => ({ five_hour: { utilization: used, resets_at: t.iso('2h') }, seven_day: { utilization: used / 2, resets_at: t.iso('4d') } });
  t.config({ quotaProbeSeconds: 2, accounts: [t.oauth('a'), t.oauth('b')] });
  p.usage.set('a', usage(10)); p.usage.set('b', usage(20));
  await t.start();
  t.record('first', await rounds(1));
  await t.ask('between the rounds');
  p.usage.set('a', usage(99)); p.usage.set('b', usage(30));
  t.record('second', await rounds(2));
  await t.until('it is taken in', async () => (await t.peek()).accounts[0].quota.unified5h === 0.99);
  await t.ask('b by now');
  t.record('third', await rounds(3));
  t.edit((c) => { c.quotaProbeSeconds = 0; });
  await t.post('off', '/teamclaude/reload');
  await sleep(2300);
  await t.status();
});

scenario('time/warm-rounds', { about: 'warmupSeconds: the rounds after the first', timeout: 40_000 }, async (t, p) => {
  t.config({ warmupSeconds: 3, accounts: [t.oauth('a')] });
  await t.start();
  t.record('first', await p.arrived(1));
  t.record('second: no window opened', await p.arrived(2));
  t.quota('a', { status: 'allowed', u5: 0.01, r5: t.sec('4h'), u7: 0.2, r7: t.sec('4d') });
  t.record('third: this one does', await p.arrived(3));
  await sleep(3300); // a round with nothing to do
  t.edit((c) => { c.warmupSeconds = 0; });
  await t.post('off', '/teamclaude/reload');
  await t.status();
});

scenario('time/sessions-forgotten', { about: 'a conversation silent for an hour leaves' }, async (t) => {
  t.config({ distributeSessions: true, persistSessionAffinity: true, accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start();
  for (const s of ['s1', 's2']) await t.ask(s, { session: s });
  await t.stop();
  const state = t.readJson(t.statePath);
  // s1 was last heard of almost an hour ago.
  const old = state.affinity.sessions.find((s) => s.sessionId === 's1');
  old.lastSeen = Date.now() - 3600_000 + 3000;
  t.write(t.statePath, state);
  await t.start();
  const sessions = async (label) => t.record(label, (await t.peek()).sessions);
  await sessions('both are known');
  await sleep(3200);
  await sessions('one is left');
  await t.ask('s1 again', { session: 's1' });
});

scenario('time/stalled-loop', { about: 'the event loop stands still: one line, then silence for a while' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  await sleep(1200);
  for (const n of [1, 2]) {
    process.kill(t.server.pid, 'SIGSTOP');
    await sleep(1800);
    process.kill(t.server.pid, 'SIGCONT');
    await t.until(`stall ${n} is counted`, async () => (await t.peek()).server.eventLoop.stallCount >= n);
  }
  await t.ask('still serves');
});

scenario('time/terminal-title', { about: 'the title of the terminal follows the active account' }, async (t) => {
  // script(1) gives the server a terminal and copies what it prints there.
  writeFileSync(`${ROOT}/on-a-terminal`, '#!/bin/sh\nexec /usr/bin/script -qfec "$*" /dev/null\n');
  chmodSync(`${ROOT}/on-a-terminal`, 0o755);
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start({ cmd: [`${ROOT}/on-a-terminal`, ...t.side.cmd] });
  await t.post('switch', '/teamclaude/switch', { account: 'b' });
  await t.logged(/2\/2 b/);
  // The signal goes to the server, not to the program that holds its terminal.
  t.server.stopping = true;
  process.kill((await t.peek()).server.pid, 'SIGTERM');
  t.record('exit', await t.server.exited);
  t.server = null;
});
