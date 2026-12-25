// The command line without a server: exit codes, output, the config that results.
import { chmodSync } from 'node:fs';
import { scenario, HOME } from '../harness.mjs';
import { OWN, placed, publish, unreachable } from '../release.mjs';

const pool = (t) => ({ accounts: [t.oauth('a'), t.oauth('b', { name: 'b@example.test (Org b)' }), t.oauth('c', { name: 'b@example.test (Org c)' }), t.key('k', { priority: 9 }), t.codex('x')] });
/** Each line a command; the label is the command itself. */
const all = async (t, commands, options) => { for (const c of commands) await t.cli([].concat(c).join(' ').replace(/\/var\/mnt|\/mnt/g, ''), [].concat(typeof c === 'string' ? c.split(' ') : c), options); };

scenario('cli/help', { about: 'help, version, unknown commands' }, async (t) => {
  t.config(pool(t));
  await all(t, ['help', '--help', '-h', 'version', '--version', '-V', 'nonsense', 'nonsense --help', 'deploy help', 'deploy', 'deploy nonsense']);
});

scenario('cli/first-run', { fresh: true, about: 'commands which create the config, and those which must not' }, async (t) => {
  await t.cli('env without a config', ['env']);
  await t.cli('statusline without a config', ['statusline'], { input: '{}' });
  await t.cli('stop-hook without a config', ['stop-hook'], { input: '{}' });
  await t.cli('accounts', ['accounts']);
  await t.cli('server without accounts', ['server', '--headless']);
  await t.cli('no command', []);
  await t.cli('status', ['status']);
});

scenario('cli/config-places', { about: 'where the config is looked for' }, async (t) => {
  t.config(pool(t));
  await t.cli('XDG_CONFIG_HOME', ['route', 'list'], { env: { XDG_CONFIG_HOME: `${HOME}/xdg` } });
  t.write('~/xdg/teamrouter.json', JSON.stringify({ proxy: { port: 3456 }, accounts: [], routes: [{ name: 'renamed', match: ['*'] }] }));
  await t.cli('teamrouter.json wins', ['route', 'list'], { env: { XDG_CONFIG_HOME: `${HOME}/xdg` } });
  await t.cli('TEAMCLAUDE_CONFIG', ['priority', 'a', '1'], { env: { TEAMCLAUDE_CONFIG: `${HOME}/own/name.conf` } });
  await t.cli('TEAMROUTER_CONFIG wins', ['route', 'list'], { env: { TEAMCLAUDE_CONFIG: `${HOME}/own/name.conf`, TEAMROUTER_CONFIG: `${HOME}/xdg/teamrouter.json` } });
  t.write('~/broken.json', '{ nope');
  await t.cli('broken config', ['route', 'list'], { env: { TEAMCLAUDE_CONFIG: `${HOME}/broken.json` } });
  t.write('~/list.json', JSON.stringify({ proxy: { port: 3456 }, accounts: 'none', extra: true }));
  await t.cli('accounts not a list', ['accounts'], { env: { TEAMCLAUDE_CONFIG: `${HOME}/list.json` } });
});

scenario('cli/route', { about: 'route add, list, rm' }, async (t) => {
  t.config({ ...pool(t), routes: [{ match: 'x-*' }] });
  await all(t, ['route', 'routes list', ['route', 'add', 'f', '--match', '*fable*, *opus*', '--accounts', 'a,2,ghost', '--bucket', 'unified7dFable', '--color', 'Magenta'], ['route', 'add', 'f', '--match', 'other'],
    'route add', 'route add g', ['route', 'add', 'g', '--match', ' , '], ['route', 'add', 'g', '--match', 'x', '--color', 'plaid'], ['route', 'add', 'g', '--match', 'x', '--bucket', 'nope'], 'route list', 'route rm f', 'route rm f', 'route rm', 'route delete zz', 'route nonsense']);
});

scenario('cli/threshold', { about: 'threshold, whole and per bucket' }, async (t) => {
  t.config({ ...pool(t), switchThreshold: 0.95 });
  await all(t, ['threshold', 'threshold 90', 'threshold 99.55', 'threshold 0', 'threshold 101', 'threshold abc', 'threshold 1 2', 'threshold unified7d=80 unified5h=70', 'threshold', 'threshold unified7d=default', 'threshold default=60', 'threshold default=default', 'threshold nope=5', 'threshold unified7d=0', 'threshold 5 unified7d=5', 'threshold unified5h=default', 'threshold 85']);
});

scenario('cli/distribute-expiry', { about: 'distribute and expiry' }, async (t) => {
  t.config({ ...pool(t), expiryRouting: { extra: 'kept' } });
  await all(t, ['distribute', 'distribute on', 'distribute on', 'distribute adaptive --scoring pressure', 'distribute', 'distribute adaptive --scoring=burndown', 'distribute load', 'distribute load --scoring pressure', 'distribute adaptive --scoring nope', 'distribute sideways', 'distribute on off', 'distribute --nope', 'distribute off',
    'expiry', 'expiry on', 'expiry on --tolerance 2 --reclaim-hours 12 --no-preempt', 'expiry', 'expiry off', 'expiry on --tolerance 0.5', 'expiry on --reclaim-hours -1', 'expiry on --preempt --no-preempt', 'expiry --tolerance 2', 'expiry maybe', 'expiry on --tolerance']);
  t.edit((c) => { c.adaptiveDistribution = { burnAlpha: 7 }; });
  await t.cli('a bad block in the way', ['distribute', 'adaptive', '--scoring', 'pressure']);
});

scenario('cli/accounts-edit', { about: 'priority, rename, disable, enable, cordon, ends, remove' }, async (t) => {
  t.config({ ...pool(t), routes: [{ name: 'r', match: ['*'], accounts: ['a', 'k'] }] });
  await all(t, ['priority a 5', 'priority a -3', 'priority b@example.test 1', 'priority b@example.test 1 --org bbbbbbbb-0000-4000-8000-00000000000b', ['priority', 'b@example.test', '2', '--org', 'Org c'], 'priority a --first', 'priority k --last', 'priority', 'priority a', 'priority a x', 'priority nobody 1',
    'rename a anna', 'rename a anna', 'rename anna k', 'rename anna 7', 'rename anna', ['rename', 'anna', 'bad\u0007name'], ['rename', 'anna', 'with space'],
    'disable k', 'disable k', 'enable k', 'disable', 'disable nobody', 'cordon k', 'uncordon k', 'cordon x', 'cordon', 'uncordon nobody',
    'ends k 2027-03-01', 'ends k 2027-03-01T09:00:00Z', 'ends k 1830000000000', 'ends k 2020-01-01', 'ends k soon', 'ends k', 'ends k --clear', 'ends k 2027-01-01 --clear', 'ends', 'ends nobody 2027-01-01',
    'remove k', 'remove k', 'remove b@example.test', ['remove', 'b@example.test', '--org', 'Org b'], 'remove']);
});

scenario('cli/routing', { about: 'routing <account>: show, set with a test, clear' }, async (t, p) => {
  t.config(pool(t));
  await all(t, ['routing', 'routing a', 'routing a http://proxy.test:3128', 'routing a', 'routing a --check', 'routing a socks5h://u:p@socks.test:1080', 'routing a refused.test:81', 'routing a refused.test:81 --no-check', 'routing a none', 'routing a none', 'routing a ftp://x', 'routing a http://x:99999', ['routing', 'a', 'socks4://u:p@x'], 'routing a http://127.0.0.1:3456', 'routing nobody', 'routing b@example.test', 'routing x http://proxy.test']);
});

scenario('cli/probe-warmup', { about: 'probe and warmup' }, async (t) => {
  t.config(pool(t));
  await all(t, ['probe', 'probe 300', 'probe', 'probe 10', 'probe 9999999', 'probe abc', 'probe -5', 'probe 60s', 'probe off', 'warmup', 'warmup 120', 'warmup 5', 'warmup abc', 'warmup', 'warmup reset 15:30 --timezone Europe/Moscow', 'warmup', 'warmup reset 25:00 --timezone Europe/Moscow', 'warmup reset 15:30 --timezone Mars/Base', 'warmup reset 15:30', 'warmup reset --timezone UTC 15:30', 'warmup off']);
});

scenario('cli/warmup-rolling', { about: 'the rolling schedule and its anchor' }, async (t) => {
  t.config(pool(t));
  await t.cli('rolling', ['warmup', 'rolling', '12:00', '--timezone', 'UTC']);
  await t.cli('shown', ['warmup']);
});

scenario('cli/client', { about: 'client add, list, set, rotate, remove' }, async (t) => {
  t.config(pool(t));
  await all(t, ['client', 'client list', 'client list --json', 'client add laptop', 'client add laptop', ['client', 'add', 'big box', '--scope', 'full', '--weekly-usd', '12.50', '--note', 'the one in the corner'], 'client add x --scope nope', 'client add x --weekly-usd 0', 'client add x --weekly-usd 1.234', 'client add x --nope 1', 'client add x --scope', 'client add x --scope full --scope full', 'client add', ['client', 'add', 'x', '--note', 'n'.repeat(121)],
    'client list', 'client list --json', 'client list --show-keys', 'client list extra', 'client set laptop --weekly-usd 3 --scope full', 'client set laptop --no-limit --note=hello', 'client set laptop --no-limit --weekly-usd 3', 'client set laptop', 'client set nobody --no-note', 'client rotate laptop', 'client rotate nobody', 'client remove laptop', 'client remove laptop', 'client nonsense']);
  t.edit((c) => { delete c.proxy.apiKey; });
  await t.cli('the last key', ['client', 'remove', 'big box']);
});

scenario('cli/env', { about: 'env in both modes, pins, NO_PROXY, a held port' }, async (t) => {
  t.config({ ...pool(t), holdSeconds: 600 });
  const env = (label, args = [], e = {}) => t.cli(label, ['env', ...args], { env: e });
  await env('default');
  await env('--no-mitm', ['--no-mitm']);
  await env('both', ['--mitm', '--no-mitm']);
  await env('pin', [], { TC_ACCT: "it's a (test)" });
  await env('pin of a known account', ['--no-mitm'], { TC_ACCT: 'b@example.test (Org b)' });
  await env('NO_PROXY', [], { NO_PROXY: '10.0.0.1, *,localhost', no_proxy: 'x.test' });
  await env('shell proxies', ['--no-mitm'], { HTTPS_PROXY: 'http://127.0.0.1:3456', http_proxy: 'http://other:1' });
  t.edit((c) => { c.defaultClientMode = 'base-url'; c.proxy.apiKey = undefined; c.proxy.port = '3456'; });
  await env('base-url by default');
  t.edit((c) => { c.proxy.port = 70000; });
  await env('bad port');
});

scenario('cli/run', { about: 'run without a server' }, async (t) => {
  t.config(pool(t));
  await t.cli('refused', ['run', '--', '-p', 'hi']);
  await t.cli('fallback', ['run', '--auto-fallback', '--', '-p', 'hi']);
  await t.cli('fallback, exit code', ['run', '--auto-fallback'], { env: { FAKE_CLAUDE_EXIT: '5' } });
  t.write('~/.claude/.credentials.json', { claudeAiOauth: { accessToken: 'x', refreshToken: 'y', expiresAt: 1000 } });
  await t.cli('fallback, exit code, an expired login', ['run', '--auto-fallback'], { env: { FAKE_CLAUDE_EXIT: '1' } });
  await t.cli('no claude', ['run', '--auto-fallback'], { env: { PATH: '/nowhere' } });
  t.edit((c) => { c.accounts[0].cordoned = true; });
  await t.cli('a cordoned pin', ['run'], { env: { TC_ACCT: 'a' } });
});

scenario('cli/alias', { about: 'alias: printed, installed, removed, per shell' }, async (t) => {
  t.config(pool(t));
  t.write('~/.bashrc', 'export A=1');
  t.write('~/.zshrc', 'x\n');
  await all(t, ['alias', 'alias --shell zsh', 'alias --shell fish', 'alias --install', 'alias --install', 'alias --install --shell zsh', 'alias --install --shell fish', 'alias --install --shell sh']);
  t.record('bashrc', t.files('.bashrc'));
  t.record('fish', t.files('.config/fish/conf.d/teamrouter.fish') ?? t.files('.config/fish/conf.d/teamclaude.fish'));
  await all(t, ['alias --uninstall', 'alias --uninstall --shell zsh', 'alias --uninstall --shell fish', 'alias --uninstall --shell sh']);
  await t.cli('again', ['alias', '--uninstall']);
});

scenario('cli/service', { about: 'the systemd user service: print, install, status, uninstall' }, async (t) => {
  t.config(pool(t));
  await all(t, ['service', 'service print', 'service install', 'service status', 'service nonsense']);
  t.record('unit', t.files('.config/systemd/user/teamrouter.service') ?? t.files('.config/systemd/user/teamclaude.service'));
  t.write('/mnt/unit-active', '');
  await t.cli('status when active', ['service', 'status']);
  await t.cli('print with a config', ['service', 'print'], { env: { TEAMCLAUDE_CONFIG: '/mnt/home/a "quoted" $name.json' } });
  await t.cli('uninstall', ['service', 'uninstall']);
  await t.cli('uninstall again', ['service', 'uninstall']);
});

scenario('cli/deploy', { about: 'the read-only commands of deploy' }, async (t) => {
  t.config(pool(t));
  await all(t, ['deploy status', 'deploy version', 'deploy releases', 'deploy install', 'deploy rollback', 'deploy uninstall']);
});

scenario('cli/update', { about: 'update: current, a newer version, no registry' }, async (t, p) => {
  t.config(pool(t));
  p.on({ host: 'index.crates.io' }, { body: `${JSON.stringify({ name: 'teamrouter-rs', vers: OWN, cksum: '0'.repeat(64), yanked: false })}\n` });
  await t.cli('current', ['update'], { cmd: placed(t) });
  publish(p, '9.9.9');
  await t.cli('newer', ['update'], { cmd: placed(t) });
  // Where the program was: the new one here, the sample itself there, whose npm is a stand-in.
  await t.cli('newer, in its place', ['version'], { cmd: t.side.cmd.length > 1 ? t.side.cmd : [`${HOME}/../opt/bin/teamrouter`] });
  unreachable(p);
  await t.cli('registry down', ['update'], { cmd: placed(t) });
});

scenario('cli/import', { fresh: true, about: 'import: a file, inline JSON, a pooled token, a refused one, names' }, async (t, p) => {
  t.write('~/.claude/.credentials.json', { claudeAiOauth: { accessToken: 'sk-ant-oat01-a-1', refreshToken: 'sk-ant-ort01-a-1', expiresAt: t.in('8h'), refreshTokenExpiresAt: t.in('20d'), subscriptionType: 'max', rateLimitTier: 'default_claude_max_20x' } });
  await t.cli('default file', ['import']);
  await t.cli('again', ['import']);
  await t.cli('missing file', ['import', '--from', '~/none.json']);
  const json = (label, value, ...more) => t.cli(label, ['import', '--json', typeof value === 'string' ? value : JSON.stringify(value), ...more]);
  await json('inline', { accessToken: 'sk-ant-oat01-b-1', refreshToken: 'sk-ant-ort01-b-1', expiresAt: t.in('8h') });
  await json('inline, expired', { claudeAiOauth: { accessToken: 'sk-ant-oat01-c-1', refreshToken: 'sk-ant-ort01-c-1', expiresAt: t.in('-1h') } }, '--name', 'cee');
  await json('no token', { x: 1 });
  await json('not json', '{');
  p.on({ path: '/api/oauth/profile' }, { status: 401, json: { error: { message: 'bad' } } });
  await json('refused, no refresh token', { accessToken: 'sk-ant-oat01-d-1' });
  p.on({ path: '/api/oauth/profile' }, { status: 500, body: 'x' });
  await json('no profile', { accessToken: 'sk-ant-oat01-e-1' });
  await json('no profile, named', { accessToken: 'sk-ant-oat01-e-1' }, '--name', 'e');
  p.rules = [];
  p.profiles.set('f', { ...(await import('../provider.mjs')).profileOf('a'), organization: { uuid: 'bbbbbbbb-0000-4000-8000-0000000000ff', name: 'Second' } });
  await json('the same person, another organisation', { accessToken: 'sk-ant-oat01-f-1', refreshToken: 'sk-ant-ort01-f-1', expiresAt: t.in('8h') });
  await json('through a proxy', { accessToken: 'sk-ant-oat01-g-1', refreshToken: 'sk-ant-ort01-g-1', expiresAt: t.in('8h') }, '--routing', 'socks5h://socks.test:1080');
  await json('through a dead proxy', { accessToken: 'sk-ant-oat01-h-1' }, '--routing', 'http://refused.test:81');
  await json('--routing without a value', { accessToken: 'sk-ant-oat01-h-1' }, '--routing');
});

scenario('cli/login-api', { about: 'login --api with the key on stdin' }, async (t) => {
  t.config(pool(t));
  await t.cli('key', ['login', '--api'], { input: 'sk-ant-api03-new\n' });
  await t.cli('named, with a priority', ['login', '--api', '--name', 'mine', '--priority', '2'], { input: '  sk-ant-api03-mine  \n' });
  await t.cli('empty', ['login', '--api'], { input: '\n' });
  await t.cli('bad priority', ['login', '--api', '--priority', 'x'], { input: 'k\n' });
  await t.cli('through a proxy', ['login', '--api', '--routing', 'proxy.test:3128'], { input: 'sk-ant-api03-r\n' });
});

const pasted = (t, label, args, answer) => t.cliDialog(label, args, async (say, output) => {
  const url = await output(/https:\/\/\S*oauth\/authorize\S*/);
  const state = new URL(url[0]).searchParams.get('state');
  await output(/Paste [^\n]*: $/);
  say(answer(state));
});

scenario('cli/login-token', { about: 'login --token and --long-lived: the pasted code, its forms, a refused exchange' }, async (t, p) => {
  t.config({ accounts: [t.key('taken')] });
  p.on({ path: '/v1/oauth/token' }, (rec) => ({ json: { access_token: 'sk-ant-oat01-a-1', refresh_token: 'sk-ant-ort01-a-1', expires_in: rec.body.expires_in ?? 28800, account: { uuid: 'aaaaaaaa-0000-4000-8000-00000000000a' }, organization: { uuid: 'bbbbbbbb-0000-4000-8000-00000000000a', name: 'Org a' } } }));
  await pasted(t, 'code#state', ['login', '--token'], (s) => `code123#${s}\n`);
  await pasted(t, 'an address', ['login', '--token', '--name', 'again'], (s) => `https://console.anthropic.com/oauth/code/callback?code=c4&state=${s}\n`);
  await pasted(t, 'wrong state, then right', ['login', '--token'], (s) => `code#nope\ncode5#${s}\n`);
  await pasted(t, 'long-lived', ['login', '--long-lived', '--name', 'year'], (s) => `code6#${s}\n`);
  await t.cli('long-lived without a name', ['login', '--long-lived']);
  await t.cli('long-lived and --api', ['login', '--long-lived', '--api', '--name', 'x']);
  await t.cli('a name of an API key', ['login', '--token', '--name', 'taken']);
  await t.cli('stdin closed', ['login', '--token'], { input: '' });
  p.on({ path: '/v1/oauth/token' }, { status: 400, json: { error: 'invalid_grant' } });
  await pasted(t, 'refused', ['login', '--token'], (s) => `code7#${s}\n`);
});

scenario('cli/login-browser', { about: 'login with the local callback: the browser comes back, a wrong state, an error' }, async (t, p) => {
  t.config({ accounts: [] });
  const { request } = await import('../client.mjs');
  const { seen } = await import('../harness.mjs');
  const env = { DISPLAY: ':0' };
  await t.cliDialog('signed in', ['login', '--oauth'], async (say, output) => {
    const url = new URL((await output(/https:\/\/\S*oauth\/authorize\S*/))[0]);
    const back = new URL(url.searchParams.get('redirect_uri'));
    t.record('the address asked for', { ...Object.fromEntries(url.searchParams), redirect_uri: `${back.protocol}//${back.hostname}:<port>${back.pathname}`, state: '<state>', code_challenge: '<challenge>' });
    const state = url.searchParams.get('state');
    const get = async (label, path) => t.record(label, seen(await request({ port: Number(back.port), path })));
    await get('wrong state', '/callback?code=x&state=nope');
    await get('another path', '/favicon.ico');
    await get('right', `/callback?code=c1&state=${state}`);
  }, { env });
  await t.cliDialog('refused in the browser', ['login', '--oauth'], async (say, output) => {
    const url = new URL((await output(/https:\/\/\S*oauth\/authorize\S*/))[0]);
    const back = new URL(url.searchParams.get('redirect_uri'));
    await request({ port: Number(back.port), path: `/callback?error=access_denied&error_description=no%20way&state=${url.searchParams.get('state')}` });
  }, { env });
});

scenario('cli/login-codex', { about: 'login --codex: the callback on port 1455' }, async (t, p) => {
  const { request } = await import('../client.mjs');
  const jwt = (claims) => ['e30', Buffer.from(JSON.stringify(claims)).toString('base64url'), 'sig'].join('.');
  t.config({ accounts: [] });
  p.on({ host: 'auth.openai.com' }, { json: { id_token: jwt({ email: 'x@example.test', 'https://api.openai.com/auth': { chatgpt_account_id: 'acct-x', chatgpt_plan_type: 'plus', chatgpt_user_id: 'user-x' } }), access_token: 'codex-at-x-1', refresh_token: 'codex-rt-x-1', expires_in: 864000 } });
  const sign = async (say, output) => {
    const url = new URL((await output(/https:\/\/auth\.openai\.com\S*/))[0]);
    await request({ port: 1455, path: '/auth/callback?code=x&state=nope' });
    await request({ port: 1455, path: `/auth/callback?code=c1&state=${url.searchParams.get('state')}` });
  };
  await t.cliDialog('signed in', ['login', '--codex', '--no-browser'], sign);
  await t.cliDialog('again', ['login', '--codex', '--no-browser'], sign);
});

scenario('cli/accounts', { about: 'accounts, verbose, with --refresh, with profiles that rename and merge', unordered: 'requests' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { source: 'login' }), t.oauth('b', { expiresAt: t.in('-1h') }), t.key('k', { routing: 'http://u:p@proxy.test:3128' }), t.codex('x'), t.oauth('ll', { longLived: true, refreshToken: undefined }), t.key('z', { upstream: 'http://backend.test' }), t.oauth('up', { upstream: 'http://backend.test' }), t.oauth('nt', { accessToken: undefined }), t.oauth('dup', { accountUuid: 'aaaaaaaa-0000-4000-8000-00000000000a', orgUuid: 'bbbbbbbb-0000-4000-8000-00000000000a' })] });
  p.on({ path: '/api/oauth/profile', account: 'dup' }, { status: 403, json: { error: { message: 'no' } } });
  await t.cli('accounts', ['accounts']);
  await t.cli('verbose', ['accounts', '-v']);
  await t.cli('refresh', ['accounts', '--refresh', '--verbose']);
});

scenario('cli/api', { about: 'api <path>: accounts, methods, bodies, other hosts' }, async (t, p) => {
  t.config(pool(t));
  p.on({ path: '/api/x' }, (rec) => ({ json: { method: rec.method, body: rec.body, b: 1.5 }, headers: { 'x-up': '1' } }));
  p.on({ path: '/api/text' }, { status: 418, body: 'plain', headers: { 'content-type': 'text/plain' } });
  await all(t, ['api', 'api /api/x', 'api /api/x --account k', 'api /api/x --account nobody', 'api /api/x --account b@example.test', ['api', '/api/x', '--account', 'b@example.test', '--org', 'Org c', '--method', 'post', '--data', '{"a":1}'], 'api /api/text', 'api https://chatgpt.com/backend-api/wham/usage', 'api https://plain.test/x', 'api /api/x --account x']);
  t.edit((c) => { c.accounts = [c.accounts[3]]; });
  await t.cli('no login for that host', ['api', 'https://chatgpt.com/backend-api/wham/usage']);
});

scenario('cli/no-server', { about: 'commands for a running server, without one' }, async (t) => {
  t.config(pool(t));
  await all(t, ['status', 'status --json', 'switch', 'switch a', 'release a', 'release', 'switch --session', 'switch --session s1', 'switch --session s1 --to a', 'switch --session s1 --to a b', 'switch --to a', 'switch --session s1 --stay --clear', 'attach', 'local status', 'callback sync']);
  await t.cli('statusline', ['statusline'], { input: '{"session_id":"s1"}' });
  await t.cli('stop-hook', ['stop-hook'], { input: 'nope' });
});

scenario('cli/callback', { about: 'callback.net: sign in with a code, status, a token renewed, sign out' }, async (t, p) => {
  t.config({ accounts: [] });
  const base = { host: 'www.callback.net' };
  p.on({ ...base, path: '/_special/rest/OAuth2:token' }, (rec) => ({ json: { result: 'success', data: { access_token: rec.body.includes('refresh_token=') ? 'cb-at-2' : 'cb-at-1', refresh_token: 'cb-rt-1', expires_in: 3600 } } }));
  p.on({ ...base, path: '/_special/rest/OAuth2:me' }, { json: { result: 'success', data: { sub: 'u1', email: 'me@example.test', name: 'Me' } } });
  p.on({ ...base, path: '/_special/rest/OAuth2:revoke' }, { json: { result: 'success', data: true } });
  await t.cli('status, signed out', ['callback', 'status']);
  await t.cli('nonsense', ['callback', 'nonsense']);
  await t.cli('login, stdin closed', ['callback', 'login', '--no-browser'], { input: '' });
  await t.cli('login', ['callback', 'login', '--no-browser'], { input: 'the-code\n' });
  await t.cli('login again', ['callback', 'login']);
  await t.cli('status', ['callback']);
  const path = `${HOME}/.config/teamclaude.callback.json`;
  const token = t.readJson(path);
  t.write(path, { ...token, obtained_at: token.obtained_at - 7200_000 });
  await t.cli('status with an expired token', ['callback', 'status']);
  p.on({ ...base, path: '/_special/rest/OAuth2:me' }, { status: 403, json: { result: 'error', token: 'error_login_required', error: 'Login required' } });
  await t.cli('status, session gone', ['callback', 'status']);
  await t.cli('logout', ['callback', 'logout']);
  await t.cli('logout again', ['callback', 'logout']);
});

scenario('cli/bad-files', { about: 'a config that cannot be read or written' }, async (t) => {
  t.config(pool(t));
  chmodSync(`${HOME}/.config`, 0o500);
  try { await t.cli('directory not writable', ['priority', 'a', '3'], { env: { TEAMCLAUDE_CONFIG_LOCK_WAIT_MS: '200' } }); } finally { chmodSync(`${HOME}/.config`, 0o700); }
  chmodSync(t.configPath, 0);
  try { await t.cli('config not readable', ['route']); } finally { chmodSync(t.configPath, 0o600); }
});
