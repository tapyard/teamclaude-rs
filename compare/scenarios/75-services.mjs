// What the proxy serves besides the relay: MCP, the CLIProxyAPI view, usage history, probes, resets, credit, keep-warm.
import { scenario, HOME, KEY } from '../harness.mjs';

const rpc = (method, params, id = 1) => ({ jsonrpc: '2.0', id, method, ...(params ? { params } : {}) });
const mcp = (t, label, body, headers = {}) => t.post(label, '/teamclaude/mcp', body, { headers });
const call = (t, label, name, args) => mcp(t, label, rpc('tools/call', { name, arguments: args ?? {} }));

scenario('mcp/protocol', { about: 'handshake, stateless form, malformed messages, methods' }, async (t) => {
  t.config({ proxy: { mcp: 'read' }, accounts: [t.oauth('a')] });
  await t.start();
  await mcp(t, 'initialize', rpc('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'x', version: '1' } }));
  await mcp(t, 'initialize, unknown version', rpc('initialize', { protocolVersion: '1999-01-01' }));
  await mcp(t, 'initialized', { jsonrpc: '2.0', method: 'notifications/initialized' });
  await mcp(t, 'ping, string id', rpc('ping', undefined, 'abc'));
  await mcp(t, 'read tools', rpc('tools/list'));
  await mcp(t, 'unknown method', rpc('resources/list'));
  await mcp(t, 'unknown tool', rpc('tools/call', { name: 'nope' }));
  await mcp(t, 'write tool in read mode', rpc('tools/call', { name: 'switch_account', arguments: { account: 'a' } }));
  await mcp(t, 'no tool name', rpc('tools/call', { arguments: {} }));
  await mcp(t, 'not json', '{oops');
  await mcp(t, 'a batch', [rpc('ping')]);
  await mcp(t, 'wrong version', { jsonrpc: '1.0', id: 1, method: 'ping' });
  await mcp(t, 'too large', rpc('ping', { pad: 'x'.repeat(70_000) }));
  await t.get('GET', '/teamclaude/mcp');
  await t.req('DELETE', { method: 'DELETE', path: '/teamclaude/mcp', auth: true });
  const meta = { 'io.modelcontextprotocol/protocolVersion': '2026-07-28', 'io.modelcontextprotocol/clientCapabilities': {} };
  const stateless = { 'MCP-Protocol-Version': '2026-07-28' };
  await mcp(t, 'stateless discover', rpc('server/discover', { _meta: meta }), { ...stateless, 'Mcp-Method': 'server/discover' });
  await mcp(t, 'stateless call', rpc('tools/call', { _meta: meta, name: 'get_settings' }), { ...stateless, 'Mcp-Method': 'tools/call', 'Mcp-Name': '=?base64?Z2V0X3NldHRpbmdz?=' });
  await mcp(t, 'stateless, header mismatch', rpc('tools/list', { _meta: meta }), { ...stateless, 'Mcp-Method': 'ping' });
  await mcp(t, 'stateless, unsupported version', rpc('ping', { _meta: { ...meta, 'io.modelcontextprotocol/protocolVersion': '2027-01-01' } }), { 'MCP-Protocol-Version': '2027-01-01' });
  await mcp(t, 'stateless, unknown method', rpc('initialize', { _meta: meta }), { ...stateless, 'Mcp-Method': 'initialize' });
});

scenario('mcp/tools', { about: 'every management tool, with its effect on the server and the config' }, async (t) => {
  t.config({ proxy: { mcp: 'full' }, accounts: [t.oauth('a'), t.oauth('b'), t.key('k', { priority: 3 })] });
  await t.start();
  await mcp(t, 'tools', rpc('tools/list'));
  await call(t, 'get_status', 'get_status');
  await call(t, 'get_quota', 'get_quota');
  await call(t, 'get_settings', 'get_settings');
  await call(t, 'switch', 'switch_account', { account: 'b' });
  await t.ask('b serves');
  await call(t, 'switch, unknown', 'switch_account', { account: 'zz', org: 'Q' });
  await call(t, 'switch, missing argument', 'switch_account', {});
  await call(t, 'switch, extra argument', 'switch_account', { account: 'b', x: 1 });
  await call(t, 'disable', 'set_account_enabled', { account: 'b', enabled: false });
  await call(t, 'enable', 'set_account_enabled', { account: 'b', enabled: true });
  await call(t, 'wrong type', 'set_account_enabled', { account: 'b', enabled: 'no' });
  await call(t, 'cordon', 'set_account_cordoned', { account: 'b', cordoned: true });
  await call(t, 'release', 'release_account_pins', { account: 'b' });
  await call(t, 'priority', 'set_account_priority', { account: 'a', priority: -2 });
  await call(t, 'routing', 'set_account_routing', { account: 'k', routing: 'socks5h://u:secret@socks.test:1080' });
  await call(t, 'routing, bad', 'set_account_routing', { account: 'k', routing: 'ftp://x' });
  await call(t, 'routing, itself', 'set_account_routing', { account: 'k', routing: 'http://127.0.0.1:3456' });
  await call(t, 'routing off', 'set_account_routing', { account: 'k', routing: 'none' });
  await call(t, 'threshold', 'set_threshold', { percent: 80 });
  await call(t, 'thresholds', 'set_threshold', { buckets: { unified7d: 70, unified5h: null } });
  await call(t, 'threshold, both', 'set_threshold', { percent: 1, buckets: {} });
  await call(t, 'threshold, neither', 'set_threshold', {});
  await call(t, 'threshold, bad bucket', 'set_threshold', { buckets: { x: 1 } });
  await call(t, 'distribution', 'set_distribution', { mode: 'adaptive' });
  await call(t, 'distribution, bad', 'set_distribution', { mode: 'sideways' });
  await call(t, 'warmup', 'set_warmup', { mode: 'reset', time: '15:30', timezone: 'Europe/Moscow' });
  await call(t, 'warmup, bad zone', 'set_warmup', { mode: 'reset', time: '15:30', timezone: 'Mars/Base' });
  await call(t, 'warmup off', 'set_warmup', { seconds: 0 });
  await call(t, 'route', 'set_route', { name: 'r', match: ['*opus*'], accounts: ['a', 'ghost'], bucket: 'unified7d', color: 'RED' });
  await call(t, 'route, bad colour', 'set_route', { name: 'r', match: ['x'], color: 'plaid' });
  await call(t, 'remove route', 'remove_route', { name: 'r' });
  await call(t, 'remove route again', 'remove_route', { name: 'r' });
  await call(t, 'blocked', 'set_blocked_models', { patterns: ['a*', 'a*', ' b '] });
  await call(t, 'client mode', 'set_client_mode', { mode: 'base-url' });
  await call(t, 'probe interval, too short', 'set_probe_interval', { seconds: 5 });
  await call(t, 'remove account', 'remove_account', { account: 'k' });
  await call(t, 'reload', 'reload_config');
  await call(t, 'status in the end', 'get_status');
});

scenario('mcp/modes', { about: 'off by default, a client key only reads, unknown modes are off' }, async (t) => {
  t.config({ accounts: [t.oauth('a')], proxy: { clientKeys: [{ name: 'c', key: 'tc-c' }] } });
  await t.start();
  await mcp(t, 'off', rpc('ping'));
  for (const mode of ['full', 'everything']) {
    t.edit((c) => { c.proxy.mcp = mode; });
    await t.post(`reload ${mode}`, '/teamclaude/reload');
    await mcp(t, `ping in ${mode}`, rpc('ping'));
    await t.req(`client key in ${mode}`, { method: 'POST', path: '/teamclaude/mcp', headers: { 'x-api-key': 'tc-c' }, body: rpc('tools/list') });
  }
});

scenario('cliproxy/api', { about: 'the CLIProxyAPI-compatible usage API' }, async (t, p) => {
  t.config({ proxy: { cliproxyApi: 'read' }, accounts: [t.oauth('a', { name: 'a@example.test (Org a)' }), t.codex('x', { name: 'x@example.test' }), t.key('k'), t.oauth('b', { disabled: true })] });
  t.quota('a', { status: 'allowed', u5: 0.4, r5: t.sec('2h'), u7: 0.5, r7: t.sec('4d'), uf: 0.2, rf: t.sec('4d') });
  t.codexQuota('x', { five: [12, t.sec('3h')], week: [34, t.sec('5d')], plan: 'pro' });
  await t.start();
  const base = '/v0/management';
  const auth = { headers: { Authorization: `Bearer ${KEY}` } };
  const api = (label, body) => t.req(label, { method: 'POST', path: `${base}/api-call`, ...auth, body });
  await t.req('files', { path: `${base}/auth-files`, ...auth });
  await t.req('management key', { path: `${base}/auth-files`, headers: { 'X-Management-Key': KEY, 'X-Forwarded-For': '1.1.1.1' } });
  await t.req('page', { path: `${base}/auth-files?page=2&page_size=1`, ...auth });
  await t.req('bad page', { path: `${base}/auth-files?page=0`, ...auth });
  await t.req('by name', { path: `${base}/auth-files?name=x%40example.test`, ...auth });
  const claude = { auth_index: t.readJson().accounts[0].id, method: 'GET', url: 'https://api.anthropic.com/api/oauth/usage' };
  const codex = { authIndex: t.readJson().accounts[1].id, method: 'get', url: 'https://chatgpt.com/backend-api/wham/usage' };
  await api('claude, nothing read', claude);
  await t.ask('teach a');
  await t.req('teach x', { method: 'POST', path: '/backend-api/codex/responses', body: { model: 'gpt-5', stream: true } });
  await api('claude', claude);
  await api('codex', codex);
  await t.req('files with a plan', { path: `${base}/auth-files`, ...auth });
  await api('wrong provider', { ...claude, url: codex.url });
  await api('unknown account', { ...claude, auth_index: 'zz' });
  await api('not a usage url', { ...claude, url: 'https://api.anthropic.com/v1/messages' });
  await api('reset credits', { ...codex, url: 'https://chatgpt.com/backend-api/wham/rate-limit-reset-credits' });
  await api('post', { ...claude, method: 'POST' });
  await api('no method', { ...claude, method: undefined });
  await api('bad url', { ...claude, url: 'nope' });
  await api('bad body', '{');
  await t.req('reset quota', { method: 'POST', path: `${base}/reset-quota`, ...auth, body: {} });
  await t.req('unknown route', { path: `${base}/config`, ...auth });
});

scenario('usage/history', { about: 'proxy.usageHistory: the database, its route, sessions and request ids, a restart' }, async (t, p) => {
  t.config({ proxy: { usageHistory: true, usageHistorySessions: true, clientKeys: [{ name: 'laptop', key: 'tc-laptop' }] }, blockedModels: ['nope'], accounts: [t.oauth('a'), t.codex('x')] });
  await t.start();
  await t.ask('one', { session: 's1' });
  await t.ask('two', { stream: true, headers: { 'x-api-key': 'tc-laptop' } });
  await t.ask('sonnet', { model: 'claude-sonnet-5', headers: { 'x-api-key': KEY } });
  await t.req('codex', { method: 'POST', path: '/backend-api/codex/responses', body: { model: 'gpt-5', stream: true } });
  await t.ask('blocked', { model: 'nope' });
  p.on({ path: '/v1/messages' }, { status: 429, headers: { 'x-should-retry': 'false' }, json: { type: 'error', error: { type: 'rate_limit_error', message: 'x' } } }, 1);
  await t.ask('refused');
  for (const w of ['5h', '24h', '7d', '30d', '', '1y']) await t.get(`window ${w}`, `/teamclaude/usage?window=${w}`);
  await t.get('no window', '/teamclaude/usage');
  await t.get('other path', '/teamclaude/usagex');
  await t.restart();
  await t.ask('after a restart');
  await t.get('window after a restart', '/teamclaude/usage?window=24h');
});

scenario('usage/off', { about: 'the usage route without a history' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  await t.ask('ask');
  await t.get('24h', '/teamclaude/usage?window=24h');
});

scenario('usage/damaged-db', { about: 'a history file which is not a database; one from a newer version' }, async (t) => {
  const { DatabaseSync } = await import('node:sqlite');
  t.config({ proxy: { usageHistory: true }, accounts: [t.oauth('a')] });
  const db = `${HOME}/.config/teamclaude.usage.db`;
  t.write(db, 'this is not a database, but it is long enough to be read as one: '.repeat(20));
  await t.start();
  await t.ask('ask');
  await t.stop();
  const newer = new DatabaseSync(db);
  newer.exec('PRAGMA user_version = 99');
  newer.close();
  await t.start();
  await t.ask('with a newer file');
  await t.get('24h', '/teamclaude/usage?window=24h');
});

const usageOf = (t, five, week, extra = {}) => ({ five_hour: { utilization: five, resets_at: t.iso('2h') }, seven_day: { utilization: week, resets_at: t.iso('4d') }, seven_day_sonnet: { utilization: 5, resets_at: t.iso('4d') },
  limits: [{ kind: 'session', group: 'session', percent: five, resets_at: t.iso('2h') }, { kind: 'weekly_scoped', group: 'weekly', percent: 33, resets_at: t.iso('4d'), scope: { model: { display_name: 'Fable' } } }], ...extra });

scenario('probe/all-kinds', { about: 'the quota probe over the control API: Claude, Codex, a backend, failures', unordered: true }, async (t, p) => {
  t.config({ accounts: [t.oauth('a', { rateLimitTier: undefined, hasClaudeMax: undefined, hasClaudePro: undefined }), t.oauth('b'), t.codex('x'), t.key('d', { upstream: 'https://api.deepseek.com/anthropic' }), t.key('k'), t.oauth('off', { disabled: true }), t.oauth('ll', { longLived: true, refreshToken: undefined }), t.oauth('e', { expiresAt: t.in('-1h') })] });
  p.usage.set('a', usageOf(t, 12.5, 40, { extra_usage: { is_enabled: true, decimal_places: 2, currency: 'USD' }, spend: { used: { amount_minor: 1234, currency: 'USD', exponent: 2 }, limit: { amount_minor: 5000, currency: 'USD', exponent: 2 } } }));
  p.on({ path: '/api/oauth/usage', account: 'b' }, { status: 401, json: { error: { message: 'bad token' } } }, 1);
  p.usage.set('b', usageOf(t, 1, 2));
  p.usage.set('e', usageOf(t, 3, 4));
  p.usage.set('x', { plan_type: 'pro', rate_limit: { primary_window: { used_percent: 10, limit_window_seconds: 18000, reset_at: t.sec('2h') }, secondary_window: { used_percent: 20, limit_window_seconds: 604800, reset_at: t.sec('4d') } }, additional_rate_limits: [{ limit_name: 'GPT-5.3-Codex-Spark', metered_feature: 'codex_spark', rate_limit: { secondary_window: { used_percent: 70, limit_window_seconds: 604800, reset_at: t.sec('4d') } } }], rate_limit_reset_credits: { available_count: 2, applicable_available_count: 1 } });
  p.on({ host: 'api.deepseek.com' }, { json: { is_available: true, balance_infos: [{ currency: 'USD', total_balance: '12.34' }] } });
  await t.start();
  await t.post('probe', '/teamclaude/probe');
  await t.status();
  await t.cli('cli status', ['status']);
  p.on({ path: '/api/oauth/usage' }, { status: 500, body: 'x' });
  p.on({ path: '/backend-api/wham/usage' }, { status: 403, body: 'x' });
  p.on({ host: 'api.deepseek.com' }, { status: 200, body: 'not json' });
  await t.post('probe, failing', '/teamclaude/probe');
  await t.status('status after the failure');
  await t.get('quota', '/teamclaude/quota');
});

scenario('probe/interval', { about: 'quotaProbeSeconds: a first round at the start, the interval changed by a reload' }, async (t, p) => {
  t.config({ quotaProbeSeconds: 300, accounts: [t.oauth('a')] });
  p.usage.set('a', usageOf(t, 50, 60));
  await t.start();
  await t.until('the first round is over', async () => (await t.peek()).probe.accounts[0].status === 'ok');
  await t.status();
  t.edit((c) => { c.quotaProbeSeconds = 0; });
  await t.post('off', '/teamclaude/reload');
  await t.status('status 2');
  await t.cli('cli status', ['status', '--color=always']);
});

scenario('probe/subscription-lost', { about: 'a profile that has lost its plan, a rename, a new tier' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.usage.set('a', usageOf(t, 1, 2));
  p.profiles.set('a', { account: { uuid: 'x', email: 'a@example.test', has_claude_max: false, has_claude_pro: false }, organization: { uuid: 'y', name: 'Org a', organization_type: 'free', rate_limit_tier: 'default_claude_ai' } });
  await t.start();
  await t.post('probe', '/teamclaude/probe');
  await t.status();
  await t.cli('cli status', ['status']);
});

scenario('resets/claude', { about: 'banked Claude resets: list, read, redeem by hand' }, async (t, p) => {
  const grant = (id, over = {}) => ({ id, label: `Reset ${id}`, resets_left: 1, resets_total: 2, clears: ['five_hour', 'seven_day'], usable_now: true, paused: false, starts_at: t.iso('-5d'), ends_at: t.iso('20d'), type: 'weekly', gives_back_weekly: true, use_requires_limit: true, percent_used: { seven_day: 100 }, blocking: [], ...over });
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { orgUuid: undefined }), t.key('k')] });
  p.usage.set('a', { ...usageOf(t, 100, 100), cedar_ember: { eligible: true, at_limit: true, exhausted: ['seven_day'], next_grant_id: 'g1', cooldown_until: null, weekly_resets_at: t.iso('4d'), grants: [grant('g1'), grant('g2', { paused: true }), grant('BAD ID')] } });
  p.on({ path: /\/reset_rate_limits$/ }, { json: { result: 'reset', cleared: ['five_hour', 'seven_day'], resets_left: 0 } });
  await t.start();
  await t.get('list', '/teamclaude/resets');
  await t.post('read', '/teamclaude/resets/read', { account: 'a' });
  await t.post('read again', '/teamclaude/resets/read', { account: 'a' });
  await t.post('read b', '/teamclaude/resets/read', { account: 'b' });
  await t.post('read a key', '/teamclaude/resets/read', { account: 'k' });
  await t.post('read nobody', '/teamclaude/resets/read', { account: 'zz' });
  await t.get('list with details', '/teamclaude/resets');
  await t.post('redeem without a grant', '/teamclaude/resets/redeem', { account: 'a' });
  await t.post('redeem a paused one', '/teamclaude/resets/redeem', { account: 'a', grantId: 'g2' });
  await t.post('redeem', '/teamclaude/resets/redeem', { account: 'a', grantId: 'g1' });
  await t.post('redeem again', '/teamclaude/resets/redeem', { account: 'a', grantId: 'g1' });
  await t.status();
});

scenario('resets/claude-auto', { about: 'autoRedeemResets: a reset spent when nobody can serve, and the request goes through' }, async (t, p) => {
  t.config({ autoRedeemResets: true, accounts: [t.oauth('a')] });
  const spent = { ...usageOf(t, 10, 100), cedar_ember: { eligible: true, at_limit: true, exhausted: ['seven_day'], next_grant_id: 'g1', grants: [{ id: 'g1', resets_left: 1, clears: ['five_hour', 'seven_day'], usable_now: true, type: 'weekly' }] } };
  p.usage.set('a', spent);
  t.quota('a', { status: 'allowed', u5: 0.1, r5: t.sec('2h'), u7: 1, r7: t.sec('4d') });
  p.on({ path: /\/reset_rate_limits$/ }, (rec, q) => { q.usage.set('a', usageOf(t, 0, 0)); q.quota.delete('a'); return { json: { result: 'reset', cleared: ['seven_day'], resets_left: 0 } }; });
  await t.start();
  await t.ask('fills the week');
  await t.ask('probe');
  await t.ask('redeems and serves');
  await t.status();
});

scenario('resets/codex-auto', { about: 'the same for Codex reset credits' }, async (t, p) => {
  t.config({ autoRedeemResets: true, accounts: [t.codex('x')] });
  t.codexQuota('x', { five: [10, t.sec('2h')], week: [100, t.sec('4d')], plan: 'pro' });
  p.on({ path: '/backend-api/wham/rate-limit-reset-credits' }, { json: { available_count: 1, credits: [{ id: 'c1', status: 'available', expires_at: t.iso('20d'), title: 'Free reset' }] } });
  p.on({ path: '/backend-api/wham/rate-limit-reset-credits/consume' }, (rec, q) => { q.quota.delete('x'); q.usage.set('x', { plan_type: 'pro', rate_limit: { primary_window: { used_percent: 0, limit_window_seconds: 18000, reset_at: t.sec('5h') }, secondary_window: { used_percent: 0, limit_window_seconds: 604800, reset_at: t.sec('7d') } } }); return { json: { code: 'reset', windows_reset: 2, credit: { id: 'c1' } } }; });
  await t.start();
  const ask = (label) => t.req(label, { method: 'POST', path: '/backend-api/codex/responses', body: { model: 'gpt-5' } });
  await ask('fills the week');
  await ask('probe');
  await ask('redeems and serves');
  await t.status();
  await t.get('list', '/teamclaude/resets');
});

scenario('credit/api-key', { about: 'the credit of an API key: a local estimate and the Admin API report' }, async (t, p) => {
  const cycle = { amount: 20, currency: 'usd', cycleStart: '2026-01-15' };
  t.config({ accounts: [t.key('k', { credit: cycle }), t.key('m', { credit: { ...cycle, adminKey: 'sk-ant-admin01-m', refreshMinutes: 60 } }), t.key('bad', { credit: { amount: -1 } }), t.key('bad2', { credit: { ...cycle, cycleStart: '2026-02-30' } })] });
  p.on({ path: '/v1/organizations/cost_report' }, (rec) => ({ json: rec.path.includes('page=') ? { data: [{ starting_at: new Date(Date.now() - 3600_000).toISOString(), results: [{ currency: 'USD', amount: '100.5' }] }], has_more: false } : { data: [{ starting_at: new Date(Date.now() - 7200_000).toISOString(), results: [{ currency: 'USD', amount: 250 }] }], has_more: true, next_page: 'p2' } }));
  await t.start();
  await t.until('the report is read', async () => (await t.peek()).accounts[1].credit?.spentMinor != null);
  await t.ask('ask k', { path: '/tc-acct/k/v1/messages' });
  await t.ask('an unknown model', { path: '/tc-acct/k/v1/messages', model: 'mystery' });
  await t.status();
  await t.cli('cli status', ['status']);
});

scenario('warm/interval', { about: 'keep-warm starts a small Claude Code per idle account' }, async (t) => {
  t.config({ warmupSeconds: 3600, accounts: [t.oauth('a'), t.oauth('b', { accountUuid: undefined, orgUuid: undefined, name: 'b (odd/name)' }), t.key('k'), t.oauth('off', { disabled: true })] });
  await t.start();
  await t.until('both are warm', async () => { const w = (await t.peek()).warm; return w.lastRunFinishedAt && w.accounts.filter((a) => a.status === 'ok').length === 2; });
  await t.status();
  t.edit((c) => { delete c.warmupSeconds; c.warmupSchedule = { resetTime: '15:30', timezone: 'Europe/Moscow' }; });
  await t.post('a schedule instead', '/teamclaude/reload');
  await t.stop();
});
