// Conversations: distribution, affinity, pins by session, advice, compaction, restarts.
import { scenario } from '../harness.mjs';
import { quotaHeaders } from '../provider.mjs';

const usual = (t, over = {}) => { for (const n of ['a', 'b', 'c']) t.quota(n, { status: 'allowed', u5: 0.1, r5: t.sec('2h'), u7: 0.2, r7: t.sec('5d'), ...over[n] }); };
const teach = async (t) => { for (const n of ['a', 'b', 'c']) await t.ask(`teach ${n}`, { path: `/tc-acct/${n}/v1/messages` }); };
const names = ['s1', 's2', 's3', 's4', 's5', 's6'];

for (const [name, config] of Object.entries({
  even: { distributeSessions: true },
  load: { distributeSessions: 'load' },
  adaptive: { distributeSessions: 'adaptive' },
  'adaptive-pressure': { distributeSessions: 'adaptive', adaptiveDistribution: { scoring: 'pressure', pressureFiveHour: true, fiveHourSoftMargin: 0.1 }, expiryRouting: { enabled: true, tolerance: 1.5 } },
  off: { distributeSessions: false },
})) {
  scenario(`sessions/${name}`, { about: `six conversations with distributeSessions ${JSON.stringify(config.distributeSessions)}, twice round` }, async (t) => {
    t.config({ ...config, accounts: [t.oauth('a'), t.oauth('b'), t.oauth('c', { rateLimitTier: 'default_claude_max_5x' })], proxy: { sessionDetail: true } });
    usual(t, { a: { u7: 0.6, r7: t.sec('1d') }, b: { u7: 0.3 }, c: { u7: 0.1, r7: t.sec('6d') } });
    await t.start();
    await teach(t);
    for (const s of names) await t.ask(`first ${s}`, { session: s, text: `conversation ${s}` });
    for (const s of names) await t.ask(`second ${s}`, { session: s, text: `conversation ${s}` });
    await t.ask('fable in s1', { session: 's1', text: 'conversation s1', model: 'claude-fable-5' });
    await t.ask('subagent of s1', { session: 's1', text: 'another first message' });
    await t.status();
    await t.cli('cli status', ['status']);
  });
}

scenario('sessions/mode-change', { about: 'distribution switched off and on while conversations run' }, async (t) => {
  t.config({ distributeSessions: true, accounts: [t.oauth('a'), t.oauth('b'), t.oauth('c')] });
  await t.start();
  for (const s of names) await t.ask(`first ${s}`, { session: s });
  t.edit((c) => { c.distributeSessions = false; });
  await t.post('off', '/teamclaude/reload');
  await t.status('status while draining');
  for (const s of ['s2', 's3', 'n1']) await t.ask(`off ${s}`, { session: s });
  t.edit((c) => { c.distributeSessions = 'sideways'; });
  await t.post('an unknown value', '/teamclaude/reload');
  for (const s of ['n1', 'n2', 'n3']) await t.ask(`on ${s}`, { session: s });
  await t.status();
});

scenario('sessions/affinity-restart', { about: 'persistSessionAffinity: conversations and threads keep their accounts over a restart' }, async (t, p) => {
  t.config({ distributeSessions: true, persistSessionAffinity: true, accounts: [t.oauth('a'), t.oauth('b'), t.oauth('c')], messageThreads: true });
  usual(t);
  await t.start();
  for (const s of names) await t.ask(`before ${s}`, { session: s, text: `conversation ${s}`, tag: s, body: { thread: { type: 'new' } } });
  await t.restart();
  await t.status('status after the restart');
  for (const s of [...names].reverse()) await t.ask(`after ${s}`, { session: s, text: `conversation ${s}` });
  await t.ask('thread goes on', { session: 's4', body: { messages: [{ role: 'user', content: 'more' }], thread: { type: 'continue', previous_message_id: 'msg_s4' } } });
  await t.status();
});

scenario('sessions/no-persistence', { about: 'without persistSessionAffinity a restart forgets' }, async (t) => {
  t.config({ distributeSessions: true, accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start();
  for (const s of ['s1', 's2']) await t.ask(`before ${s}`, { session: s });
  await t.restart();
  for (const s of ['s2', 's1']) await t.ask(`after ${s}`, { session: s });
});

scenario('sessions/ids', { about: 'which session ids count' }, async (t) => {
  t.config({ distributeSessions: true, proxy: { sessionDetail: true }, accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start();
  await t.ask('claude code', { session: 'abc.DEF_1-2' });
  await t.ask('bad characters', { session: 'a b' });
  await t.ask('too long', { session: 'x'.repeat(129) });
  await t.ask('no messages', { session: 'empty', body: { messages: [] } });
  await t.ask('large first message', { session: 'large', text: 'z'.repeat(100_000) });
  await t.ask('failed one', { session: 'odd', path: '/v1/messages/count_tokens' });
  await t.status();
});

scenario('sessions/pin', { about: 'one session pinned to an account over the control API' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b'), t.oauth('off', { disabled: true })], proxy: { sessionDetail: true } });
  await t.start();
  await t.ask('before', { session: 's1' });
  await t.post('pin', '/teamclaude/session-pin', { sessionId: 's1', account: 'b' });
  await t.ask('pinned', { session: 's1' });
  await t.ask('others', { session: 's2' });
  await t.status();
  await t.post('pin to a disabled one', '/teamclaude/session-pin', { sessionId: 's1', account: 'off' });
  await t.ask('cannot serve', { session: 's1' });
  await t.post('unknown account', '/teamclaude/session-pin', { sessionId: 's1', account: 'nobody' });
  await t.post('bad id', '/teamclaude/session-pin', { sessionId: 'a b', account: 'a' });
  await t.post('no account', '/teamclaude/session-pin', { sessionId: 's1' });
  await t.post('clear', '/teamclaude/session-pin', { sessionId: 's1', account: null });
  await t.post('clear again', '/teamclaude/session-pin', { sessionId: 's1', account: null });
  await t.ask('free again', { session: 's1' });
});

scenario('sessions/advice', { about: 'session advice: every reason that can be reached, decline, the CLI on top' }, async (t, p) => {
  t.config({ sessionAdvice: { enabled: true }, expiryRouting: { enabled: true, tolerance: 1.1 }, distributeSessions: true, accounts: [t.oauth('a'), t.oauth('b')] });
  t.quota('a', { status: 'allowed', u5: 0.1, r5: t.sec('2h'), u7: 0.5, r7: t.sec('6d') });
  t.quota('b', { status: 'allowed', u5: 0.1, r5: t.sec('2h'), u7: 0.9, r7: t.sec('6d') });
  await t.start();
  const advice = (label, id = 's1') => t.get(label, `/teamclaude/session-advice?session=${id}`);
  await advice('unknown');
  await t.ask('begin', { session: 's1' });
  await advice('in band');
  t.quota('b', { status: 'allowed', u5: 0.1, r5: t.sec('2h'), u7: 0.05, r7: t.sec('12h') });
  await t.ask('b looks better', { path: '/tc-acct/b/v1/messages' });
  await advice('out of band');
  const env = { CLAUDE_CODE_SESSION_ID: 's1' };
  const input = JSON.stringify({ session_id: 's1' });
  await t.cli('statusline', ['statusline'], { input });
  await t.cli('stop hook', ['stop-hook'], { input });
  await t.cli('stop hook again', ['stop-hook'], { input });
  await t.cli('report', ['switch', '--session'], { env });
  await t.cli('report as json', ['switch', '--session', 's1', '--json']);
  await t.cli('stay', ['switch', '--session', '--stay'], { env });
  await advice('cooldown');
  await t.cli('move', ['switch', '--session', 's1', '--to', 'b']);
  await t.ask('moved', { session: 's1' });
  await t.post('disable b', '/teamclaude/disable', { account: 'b', disabled: true });
  await advice('pinned to a disabled account');
  await t.post('enable b', '/teamclaude/disable', { account: 'b', disabled: false });
  p.on({ path: '/v1/messages', account: 'b' }, { status: 429, headers: { ...quotaHeaders({ status: 'rejected', u5: 1, r5: t.sec('2h'), s5: 'rejected' }), 'retry-after': '3600' }, json: { type: 'error', error: { type: 'rate_limit_error', message: 'x' } } });
  await t.ask('b is spent', { session: 's1' });
  await advice('pinned to an unavailable account');
  await t.cli('stop hook, pinned', ['stop-hook'], { input });
  await t.cli('statusline, pinned', ['statusline'], { input });
  await t.cli('clear', ['switch', '--session', 's1', '--clear']);
  await t.req('no session', { path: '/teamclaude/session-advice' });
  await t.post('decline', '/teamclaude/session-advice/decline', { sessionId: 's1' });
  await t.post('decline, bad id', '/teamclaude/session-advice/decline', { sessionId: 5 });
  await t.post('decline, bad body', '/teamclaude/session-advice/decline', 'nope');
  t.edit((c) => { delete c.sessionAdvice; });
  await t.post('off', '/teamclaude/reload');
  await advice('disabled');
});

scenario('sessions/compact-before-switch', { about: 'a long conversation is asked to compact before its account changes' }, async (t) => {
  t.config({ distributeSessions: true, compactBeforeSwitch: { margin: 0.1, minBodyBytes: 2000, cooldownSeconds: 600 }, accounts: [t.oauth('a'), t.oauth('b')] });
  t.quota('a', { status: 'allowed', u5: 0.93, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d') });
  await t.start({ args: ['--activity-log', '/dev/null'] });
  await t.ask('begin', { session: 's1' });
  await t.ask('short one passes', { session: 's1' });
  const long = { messages: [{ role: 'user', content: 'hi' }, { role: 'assistant', content: 'yes' }, { role: 'user', content: 'x'.repeat(5000) }] };
  await t.ask('asked to compact', { session: 's1', body: long });
  await t.ask('not twice', { session: 's1', body: long });
  await t.ask('no session', { text: 'x'.repeat(5000) });
  await t.status();
});

scenario('sessions/expiry-routing', { about: 'expiryRouting: the weekly window that ends first is spent first' }, async (t) => {
  t.config({ expiryRouting: { enabled: true, reclaimHours: 24 }, distributeSessions: true, accounts: [t.oauth('a'), t.oauth('b'), t.oauth('c')] });
  usual(t, { a: { u7: 0.1, r7: t.sec('6d') }, b: { u7: 0.1, r7: t.sec('10h') }, c: { u7: 0.9, r7: t.sec('20h') } });
  await t.start();
  await teach(t);
  for (const s of names) await t.ask(`first ${s}`, { session: s });
  await t.status();
  t.edit((c) => { c.expiryRouting = { enabled: false }; });
  await t.post('off', '/teamclaude/reload');
  for (const s of ['n1', 'n2', 'n3']) await t.ask(`off ${s}`, { session: s });
});

scenario('sessions/soonest-reset', { about: 'preferSoonestWeeklyReset and switchOnSessionReset' }, async (t) => {
  t.config({ preferSoonestWeeklyReset: true, switchOnSessionReset: false, accounts: [t.oauth('a'), t.oauth('b'), t.oauth('c')] });
  usual(t, { a: { r7: t.sec('6d') }, b: { r7: t.sec('1d') }, c: { r7: t.sec('3d') } });
  await t.start();
  await teach(t);
  await t.ask('one');
  await t.ask('two');
  await t.status();
});

scenario('sessions/threads', { about: 'message threads: refused where the upstream keeps none' }, async (t) => {
  t.config({ upstream: 'https://relay.test', accounts: [t.oauth('a')] });
  await t.start();
  const body = { thread: { type: 'continue', previous_message_id: 'msg_1' }, messages: [{ role: 'user', content: 'go on' }] };
  await t.ask('refused', { body, session: 's1' });
  await t.ask('refused quietly', { body, session: 's1' });
  await t.ask('a new thread passes', { body: { thread: { type: 'new' } }, session: 's1' });
  t.edit((c) => { c.messageThreads = true; });
  await t.post('reload', '/teamclaude/reload');
  await t.ask('kept there', { body, session: 's1' });
});
