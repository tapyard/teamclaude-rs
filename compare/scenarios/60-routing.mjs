// Which account a request goes to: priorities, routes, pins, manual switch, cordon, blocked models.
import { scenario } from '../harness.mjs';

const M = '/v1/messages';
const pin = (t, who, o = {}) => ({ path: `/tc-acct/${encodeURIComponent(who)}${M}`, ...o });

scenario('routing/priority', { about: 'lower priority number first; a new preferred account takes over on reload' }, async (t) => {
  t.config({ accounts: [t.oauth('a', { priority: 2 }), t.oauth('b', { priority: 1 }), t.key('k', { priority: 0, disabled: true })] });
  await t.start();
  await t.ask('b first');
  t.edit((c) => { delete c.accounts[2].disabled; });
  await t.post('key enabled', '/teamclaude/reload');
  await t.ask('k first');
  t.edit((c) => { c.accounts[0].priority = -1; });
  await t.post('a promoted', '/teamclaude/reload');
  await t.ask('a first');
  await t.status();
});

scenario('routing/manual-switch', { about: 'POST /teamclaude/switch outranks priority while the account can serve' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 5 }), t.oauth('c', { priority: 5, disabled: true })] });
  await t.start();
  await t.ask('a by default');
  await t.post('to b', '/teamclaude/switch', { account: 'b' });
  await t.ask('b now');
  await t.ask('b still');
  await t.status();
  await t.post('to a disabled one', '/teamclaude/switch', { account: 'c' });
  await t.ask('not c');
  await t.post('by uuid', '/teamclaude/switch', { account: 'aaaaaaaa-0000-4000-8000-00000000000B' });
  t.quota('b', { status: 'allowed', u5: 0.99, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d') });
  await t.ask('b fills up');
  await t.ask('rotation leaves b');
  await t.status('status 2');
});

scenario('routing/routes', { about: 'model routes: globs, account lists by name and index, first match wins, live changes' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b'), t.key('k')], routes: [
    { name: 'fable', match: ['*fable*'], accounts: ['b'], color: 'magenta' }, { name: 'haiku', match: 'claude-haiku-*', accounts: ['2'] }, { name: 'late', match: ['claude-fable-5'], accounts: ['a'] }, { match: ['x-*'], bucket: 'unified7dSonnet' }] });
  await t.start();
  for (const model of ['claude-fable-5', 'claude-haiku-5', 'claude-opus-5', 'x-model', 'CLAUDE-FABLE-9']) await t.ask(model, { model });
  await t.ask('pinned beats the route', pin(t, 'a', { model: 'claude-fable-5' }));
  await t.status();
  t.edit((c) => { c.routes = [{ name: 'fable', match: ['*fable*'], accounts: ['a', 'nobody'] }]; });
  await t.post('reload', '/teamclaude/reload');
  await t.ask('fable moved', { model: 'claude-fable-5' });
  await t.ask('haiku free', { model: 'claude-haiku-5' });
  t.edit((c) => { delete c.routes; });
  await t.post('reload 2', '/teamclaude/reload');
  await t.ask('no routes', { model: 'claude-fable-5' });
});

scenario('routing/route-exhausted', { about: 'a route whose accounts are spent does not spill over' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')], routes: [{ name: 'opus', match: ['*opus*'], accounts: ['b'] }] });
  t.quota('b', { status: 'allowed', u5: 0.99, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d') });
  await t.start();
  await t.ask('b fills up');
  await t.ask('probe');
  await t.ask('refused');
  await t.ask('sonnet is free', { model: 'claude-sonnet-5' });
  await t.status();
});

scenario('routing/pins', { about: '/tc-acct/…: names, uuids, an email without its organisation, lists, unknown ones' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { name: 'b@example.test (Org b)' }), t.key('k'), t.key('l'), t.oauth('off', { disabled: true })] });
  await t.start({ args: ['--activity-log', '/dev/null'] });
  await t.ask('name', pin(t, 'a'));
  await t.ask('email only', pin(t, 'b@example.test'));
  await t.ask('whole name', pin(t, 'b@example.test (Org b)'));
  await t.ask('account uuid', pin(t, 'aaaaaaaa-0000-4000-8000-00000000000a'));
  await t.ask('organisation uuid', pin(t, 'bbbbbbbb-0000-4000-8000-00000000000b'));
  await t.ask('both uuids', { path: `/tc-acct/aaaaaaaa-0000-4000-8000-00000000000b%2Fbbbbbbbb-0000-4000-8000-00000000000b${M}` });
  await t.ask('other case', pin(t, 'A'));
  await t.ask('list of subscriptions', pin(t, 'b@example.test,a'));
  await t.ask('list of keys', pin(t, 'k,l'));
  await t.ask('mixed list', pin(t, 'a,k'));
  await t.ask('unknown', pin(t, 'nobody'));
  await t.ask('list with an unknown one', pin(t, 'a,nobody'));
  await t.ask('disabled', pin(t, 'off'));
  await t.ask('bad escape', { path: `/tc-acct/%E0%A4%A${M}` });
  await t.ask('empty', { path: `/tc-acct/${M}` });
  await t.req('no slash after the name', { path: '/tc-acct/a' });
  await t.status();
});

scenario('routing/pin-list-moves', { about: 'a list of subscriptions moves on when the first is spent' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b'), t.oauth('c')] });
  t.quota('b', { status: 'allowed', u5: 0.99, r5: t.sec('2h'), u7: 0.1, r7: t.sec('3d') });
  await t.start();
  await t.ask('b', pin(t, 'b,c'));
  await t.ask('then', pin(t, 'b,c'));
  await t.ask('b alone', pin(t, 'b'));
  await t.status();
});

scenario('routing/disable-enable', { about: 'accounts taken out and put back over the control API' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start();
  await t.post('disable a', '/teamclaude/disable', { account: 'a', disabled: true });
  await t.ask('b serves');
  await t.post('disable b', '/teamclaude/disable', { account: 'b', disabled: true });
  await t.ask('nobody');
  await t.post('enable a', '/teamclaude/disable', { account: 'a', disabled: false });
  await t.ask('a serves');
  await t.post('priority', '/teamclaude/priority', { account: 'b', priority: 7 });
  await t.post('first', '/teamclaude/priority', { account: 'b', place: 'first' });
  await t.status();
});

scenario('routing/cordon', { about: 'a cordoned account keeps its conversations and takes no new ones' }, async (t) => {
  t.config({ distributeSessions: true, accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start();
  for (const s of ['s1', 's2', 's3', 's4']) await t.ask(`begin ${s}`, { session: s });
  await t.post('cordon a', '/teamclaude/account-cordon', { account: 'a', cordoned: true });
  for (const s of ['s1', 's2', 's3', 's4', 's5', 's6']) await t.ask(`go on ${s}`, { session: s });
  await t.ask('pinned to it', pin(t, 'a'));
  await t.post('session pin to it', '/teamclaude/session-pin', { sessionId: 's5', account: 'a' });
  await t.status();
  await t.post('release', '/teamclaude/account-release', { account: 'a' });
  for (const s of ['s1', 's2']) await t.ask(`after the release ${s}`, { session: s });
  await t.post('uncordon a', '/teamclaude/account-cordon', { account: 'a', cordoned: false });
  await t.ask('new one', { session: 's9' });
});

scenario('routing/blocked-models', { about: 'blockedModels: refused here, live' }, async (t) => {
  t.config({ blockedModels: ['*fable*', 'claude-haiku-5'], accounts: [t.oauth('a')] });
  await t.start({ args: ['--activity-log', '/dev/null'] });
  for (const model of ['claude-fable-5', 'claude-haiku-5', 'claude-haiku-5-20270101', 'claude-opus-5']) await t.ask(model, { model });
  await t.ask('stream', { model: 'claude-fable-5', stream: true });
  t.edit((c) => { c.blockedModels = ['claude-opus-*']; });
  await t.post('reload', '/teamclaude/reload');
  await t.ask('fable again', { model: 'claude-fable-5' });
  await t.ask('opus now', { model: 'claude-opus-5' });
});

scenario('routing/ends-at', { about: 'an account that ends soon is spent first' }, async (t) => {
  t.config({ expiryRouting: { enabled: true }, accounts: [t.oauth('a'), t.oauth('b', { endsAt: t.iso('1d') }), t.oauth('c', { endsAt: 'some day' })] });
  for (const n of ['a', 'b', 'c']) t.quota(n, { status: 'allowed', u5: 0.1, r5: t.sec('2h'), u7: 0.2, r7: t.sec('5d') });
  await t.start();
  for (const n of ['a', 'b', 'c']) await t.ask(`teach ${n}`, pin(t, n));
  await t.ask('one');
  await t.ask('two');
  await t.status();
  await t.stop();
  t.record('state survives', Object.keys(t.readJson(t.statePath)));
});

scenario('routing/advisor', { about: 'an advisor model in the tools counts for eligibility' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })], advisorEligibility: 'strict' });
  t.quota('a', { status: 'allowed', u5: 0.1, r5: t.sec('2h'), u7: 0.2, r7: t.sec('5d'), uf: 1, rf: t.sec('5d') });
  t.quota('b', { status: 'allowed', u5: 0.1, r5: t.sec('2h'), u7: 0.2, r7: t.sec('5d'), uf: 0.1, rf: t.sec('5d') });
  await t.start();
  await t.ask('teach a', pin(t, 'a'));
  const body = { tools: [{ type: 'advisor_20260301', name: 'advisor', model: 'claude-fable-5' }] };
  await t.ask('needs both', { body });
  await t.ask('plain');
  t.edit((c) => { c.advisorEligibility = 'prefer'; c.accounts[1].disabled = true; });
  await t.post('reload', '/teamclaude/reload');
  await t.ask('prefers', { body });
  await t.status();
});
