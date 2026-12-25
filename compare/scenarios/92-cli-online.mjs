// The command line against the running server.
import { scenario } from '../harness.mjs';
import { placed, publish, tarGz } from '../release.mjs';

scenario('online/status', { about: 'status in every form with a varied pool' }, async (t, p) => {
  t.config({ distributeSessions: true, routes: [{ name: 'f', match: ['*fable*'], accounts: ['a'] }], proxy: { clientKeys: [{ name: 'laptop', key: 'tc-laptop', weeklyUsd: 5 }], usageDimensions: [{ name: 'project', header: 'x-project' }] }, accounts: [t.oauth('a'), t.oauth('b', { priority: 1, maxUsage: 0.5 }), t.key('k', { priority: 3 }), t.codex('x'), t.oauth('off', { disabled: true }), t.oauth('cor', { cordoned: true }), t.oauth('ends', { priority: 4, endsAt: '2027-06-01' })] });
  t.quota('a', { status: 'allowed_warning', u5: 0.95, r5: t.sec('2h'), u7: 0.5, r7: t.sec('4d'), uf: 0.2, rf: t.sec('4d') });
  t.codexQuota('x', { five: [12, t.sec('3h')], week: [34, t.sec('5d')], plan: 'pro', extra: { spark: { name: 'Spark', week: [70, t.sec('3d')] } } });
  await t.start();
  await t.ask('one', { session: 's1', headers: { 'x-api-key': 'tc-laptop', 'x-project': 'alpha' } });
  await t.ask('two', { session: 's2', stream: true });
  await t.req('codex', { method: 'POST', path: '/backend-api/codex/responses', body: { model: 'gpt-5', stream: true } });
  await t.cli('text', ['status']);
  await t.cli('colour', ['status', '--color', 'always']);
  await t.cli('colour=never', ['status', '--color=never']);
  await t.cli('json', ['status', '--json']);
  await t.cli('local status', ['local', 'status']);
  await t.cli('client list', ['client', 'list']);
  await t.cli('client list as json', ['client', 'list', '--json']);
});

scenario('online/switch', { about: 'switch: the list, an account, a disabled one, an unknown one, by session' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b'), t.oauth('off', { disabled: true })] });
  await t.start();
  await t.cli('list', ['switch']);
  await t.cli('b', ['switch', 'b']);
  await t.ask('b serves');
  await t.cli('off', ['switch', 'off']);
  await t.cli('nobody', ['switch', 'nobody']);
  await t.cli('inside a session', ['switch', 'a'], { env: { CLAUDE_CODE_SESSION_ID: 's9' } });
  await t.cli('session to b', ['switch', '--session', 's1', '--to', 'b']);
  await t.ask('s1 on b', { session: 's1' });
  await t.cli('session to nobody', ['switch', '--session', 's1', '--to', 'nobody']);
  await t.cli('session to off', ['switch', '--session', 's1', '--to', 'off']);
  await t.cli('clear', ['switch', '--session', 's1', '--clear']);
  await t.cli('clear again', ['switch', '--session', 's1', '--clear']);
  await t.cli('stay', ['switch', '--session', 's1', '--stay']);
  await t.cli('bad id', ['switch', '--session', 'a b', '--to', 'b']);
  await t.cli('release', ['release', 'b']);
  await t.cli('release nobody', ['release', 'nobody']);
  await t.cli('list again', ['switch']);
});

scenario('online/edits', { about: 'every editing command tells the server, which applies it', unordered: 'requests' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b'), t.key('k')] });
  await t.start();
  const run = (...args) => t.cli(args.join(' '), args);
  await run('priority', 'b', '--first');
  await t.ask('b first');
  await run('disable', 'b');
  await t.ask('not b');
  await run('enable', 'b');
  await run('cordon', 'b');
  await run('uncordon', 'b');
  await run('rename', 'k', 'key');
  await run('threshold', '70');
  await run('distribute', 'on');
  await run('expiry', 'on');
  await run('route', 'add', 'r', '--match', '*haiku*', '--accounts', 'key');
  await t.ask('haiku to the key', { model: 'claude-haiku-5' });
  await run('route', 'rm', 'r');
  await run('probe', '600');
  await run('probe', 'off');
  await run('warmup', 'reset', '15:30', '--timezone', 'UTC');
  await run('warmup', 'off');
  await run('ends', 'a', '2027-06-01');
  await run('client', 'add', 'laptop');
  await run('client', 'set', 'laptop', '--weekly-usd', '1');
  await run('client', 'remove', 'laptop');
  await run('routing', 'a', 'http://proxy.test:3128', '--no-check');
  await t.ask('a through its proxy', { path: '/tc-acct/a/v1/messages' });
  await run('remove', 'b');
  await t.cli('login --api', ['login', '--api', '--name', 'second', '--priority', '0'], { input: 'sk-ant-api03-second\n' });
  await t.cli('import', ['import', '--json', JSON.stringify({ accessToken: 'sk-ant-oat01-n-1', refreshToken: 'sk-ant-ort01-n-1', expiresAt: t.in('8h') })]);
  await t.status();
});

scenario('online/client-reload-refused', { about: 'client commands when the server does not take the reload' }, async (t) => {
  t.config({ proxy: { trustLoopback: false }, accounts: [t.oauth('a')] });
  await t.start();
  t.edit((c) => { c.proxy.apiKey = 'tc-changed-behind-its-back'; });
  await t.cli('add', ['client', 'add', 'laptop']);
  await t.cli('rotate', ['client', 'rotate', 'laptop']);
  await t.cli('priority says nothing', ['priority', 'a', '3']);
  await t.cli('status', ['status']);
  await t.cli('switch', ['switch']);
  await t.cli('statusline', ['statusline'], { input: '{}' });
});

scenario('online/run', { about: 'run and env with the proxy up: both modes, pins, the environment Claude Code gets' }, async (t) => {
  t.config({ holdSeconds: 700, accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start();
  const ask = { FAKE_CLAUDE_ASK: '1' };
  await t.cli('mitm', ['run', '--', '-p', 'hi']);
  await t.cli('base url', ['run', '--no-mitm', '--', '--no-mitm', 'x'], { env: ask });
  await t.cli('base url, pinned', ['run', '--no-mitm'], { env: { ...ask, TC_ACCT: 'b' } });
  await t.cli('mitm, pinned', ['run', '-p', 'x'], { env: { TC_ACCT: 'b' } });
  await t.cli('a pin in the base url', ['run'], { env: { ANTHROPIC_BASE_URL: 'http://localhost:3456/tc-acct/a' } });
  await t.cli('a pin in the base url, no mitm', ['run', '--no-mitm'], { env: { ...ask, ANTHROPIC_BASE_URL: 'http://localhost:3456/tc-acct/b' } });
  await t.cli('NO_PROXY=*', ['run'], { env: { NO_PROXY: '*' } });
  await t.cli('both modes', ['run', '--mitm', '--no-mitm']);
  await t.cli('a longer timeout stays', ['run'], { env: { API_TIMEOUT_MS: '9000000' } });
  await t.cli('exit code', ['run'], { env: { FAKE_CLAUDE_EXIT: '3', ANTHROPIC_API_KEY: 'x' } });
  await t.cli('env', ['env']);
  await t.cli('env, base url', ['env', '--no-mitm']);
});

scenario('online/statusline', { about: 'statusline and stop-hook: what they read on stdin' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  t.quota('a', { status: 'allowed', u5: 0.1, r5: t.sec('2h'), u7: 0.255, r7: t.sec('3d') });
  await t.start();
  await t.cli('nothing known', ['statusline'], { input: '{"session_id":"s1"}' });
  await t.ask('ask', { session: 's1' });
  await t.cli('by stdin', ['statusline'], { input: '{"session_id":"s1"}' });
  await t.cli('by the environment', ['statusline'], { input: '', env: { CLAUDE_CODE_SESSION_ID: 's1' } });
  await t.cli('not json', ['statusline'], { input: 'x' });
  await t.cli('stdin never closed', ['statusline'], { input: undefined });
  await t.cli('stop-hook, advice off', ['stop-hook'], { input: '{"session_id":"s1"}' });
});

scenario('online/slow-status', { about: 'status when the server does not answer in time' }, async (t) => {
  const net = await import('node:net');
  t.config({ accounts: [t.oauth('a')] });
  const silent = net.createServer(() => {});
  await new Promise((r) => silent.listen(3456, '127.0.0.1', r));
  await t.cli('status', ['status'], { env: { TEAMCLAUDE_STATUS_TIMEOUT_MS: '300' } });
  silent.close();
  const other = net.createServer((s) => { s.on('error', () => {}); s.once('data', () => s.end('HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}')); });
  await new Promise((r) => other.listen(3456, '127.0.0.1', r));
  await t.cli('something else listens: status', ['status']);
  await t.cli('something else listens: switch', ['switch']);
  await t.cli('something else listens: switch a', ['switch', 'a']);
  await t.cli('something else listens: release', ['release', 'a']);
  other.close();
});

/** callback.net's credential store, as much of it as the sync uses. */
function store(p) {
  const rows = new Map();
  let next = 1;
  const base = '/_special/rest/';
  const ok = (data, more) => ({ json: { result: 'success', data, ...more } });
  const refuse = (status, token) => ({ status, json: { result: 'error', token, error: token } });
  p.on({ host: 'www.callback.net' }, (rec) => {
    const path = rec.path.split('?')[0].slice(base.length);
    const list = path === 'User/Credential';
    if (list && rec.method === 'GET') return ok([...rows.values()], { paging: { page_max: 1 } });
    if (list) {
      if ([...rows.values()].some((r) => r.Key === rec.body.Key)) return refuse(400, 'error_key_exists');
      const row = { User_Credential__: `uc-${next++}`, Key: rec.body.Key, Data: rec.body.Data, Updated: { unixms: Date.now() } };
      rows.set(row.User_Credential__, row);
      return ok(row);
    }
    const m = /^User\/Credential\/([^:]+)(?::(\w+))?$/.exec(path);
    const row = m && rows.get(m[1]);
    if (!row) return refuse(404, 'error_not_found');
    if (rec.method === 'PATCH') { row.Data = rec.body.Data; return ok(row); }
    if (rec.method === 'DELETE') { rows.delete(m[1]); return ok(true); }
    return ok(row);
  });
  return { rows, put: (id, Key, blob) => rows.set(id, { User_Credential__: id, Key, Data: JSON.stringify(blob), Updated: { unixms: Date.now() } }) };
}

scenario('callback/sync', { about: 'signed in to callback.net: tokens adopted, stored, an account added, removed there and here' }, async (t, p) => {
  t.write('~/.config/teamclaude.callback.json', { access_token: 'cb-at-1', refresh_token: 'cb-rt-1', expires_in: 360000, client_id: 'cb', obtained_at: t.in('-10m'), signed_in_at: t.in('-10m') });
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { expiresAt: t.in('-1h') }), t.oauth('gone')] });
  const s = store(p);
  const key = (n) => `teamrouter.anthropic.${t.oauth(n).accountUuid}.${t.oauth(n).orgUuid}`;
  const blob = (n, gen, over) => ({ v: 1, provider: 'anthropic', name: n, accountUuid: t.oauth(n).accountUuid, orgUuid: t.oauth(n).orgUuid, accessToken: `sk-ant-oat01-${n}-${gen}`, refreshToken: `sk-ant-ort01-${n}-${gen}`, expiresAt: t.in('20h'), updatedAt: t.in('-10m'), by: 'other-host', ...over });
  s.put('r-a', key('a'), blob('a', 5));
  s.put('r-new', key('dd'), blob('dd', 1));
  s.put('r-gone', key('gone'), { _deleted: t.iso('-10m') });
  s.put('r-old', key('zz'), { _deleted: '2020-01-01T00:00:00Z' });
  await t.start();
  await t.logged(/callback\.net sync \(start\)/);
  await t.ask('a on the token from the store', { path: '/tc-acct/a/v1/messages' });
  await t.ask('b renews under the lock', { path: '/tc-acct/b/v1/messages' });
  await t.ask('dd was added', { path: '/tc-acct/dd/v1/messages' });
  await t.cli('callback sync', ['callback', 'sync']);
  const before = p.requests.length;
  await t.cli('remove', ['remove', 'dd']);
  await t.until('the removal reaches the store', () => /_deleted/.test(s.rows.get('r-new')?.Data ?? ''));
  await t.status();
  await t.stop();
  // The command, the reload and the sync it starts all want to record the removal; how often each gets to it is a race. What is
  // compared is that the store was asked for each of these things.
  const after = [...new Map(p.requests.splice(before).map((r) => [`${r.method} ${r.path}`, r])).entries()].sort(([a], [b]) => (a < b ? -1 : 1));
  p.requests.push(...after.map(([, r]) => r));
  t.record('store', [...s.rows.values()]);
});

scenario('local-ai/install', { about: 'local install: a release from GitHub, checked, again, a wrong digest, no release' }, async (t, p) => {
  const { createHash } = await import('node:crypto');
  t.config({ accounts: [t.oauth('a')] });
  const archive = tarGz({ oxinfer: '#!/bin/sh\necho oxinfer\n' });
  const name = 'oxinfer-v0.0.36-linux-x86_64-static.tar.gz';
  const release = (digest) => ({ tag_name: 'v0.0.36', draft: false, prerelease: false, assets: [{ name, state: 'uploaded', size: archive.length, digest: `sha256:${digest}`, browser_download_url: `https://github.com/KarpelesLab/oxinfer/releases/download/v0.0.36/${name}` }] });
  const good = createHash('sha256').update(archive).digest('hex');
  p.on({ host: 'api.github.com' }, { json: [release(good), { tag_name: 'v0.0.37', prerelease: true }] });
  p.on({ host: 'github.com' }, { body: archive, headers: { 'content-type': 'application/octet-stream' } });
  await t.cli('status before', ['local', 'status']);
  await t.cli('install', ['local', 'install']);
  await t.cli('install again', ['local', 'install']);
  await t.cli('status after', ['local']);
  p.on({ host: 'api.github.com' }, { json: release('0'.repeat(64)) });
  await t.cli('wrong digest', ['local', 'install', '--version', '0.0.36']);
  p.on({ host: 'api.github.com' }, { status: 404, json: {} });
  await t.cli('no such release', ['local', 'install', '--version', '9.9.9']);
  await t.cli('bad version', ['local', 'install', '--version', 'x']);
});

scenario('online/autoupdate', { about: 'the update check of a server start' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  publish(p, '9.9.9');
  // Neither may replace itself: the sample is no npm install, the port lies in a directory it cannot write.
  const cmd = placed(t, 0o555);
  const env = { TEAMCLAUDE_DISABLE_AUTOUPDATE: '' };
  await t.start({ cmd, env });
  await t.logged(/Update available/, 4000);
  await t.restart({ cmd, env });
  await t.logged(/Update available[^]*Update available/, 4000);
  await t.status();
  t.edit((c) => { c.autoUpdate = false; });
  await t.restart({ cmd, env });
});
