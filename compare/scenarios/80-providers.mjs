// Codex accounts, third-party backends, the local AI.
import { chmodSync } from 'node:fs';
import { scenario, HOME } from '../harness.mjs';

const RESPONSES = '/backend-api/codex/responses';
const respond = (t, label, o = {}) => t.req(label, { method: 'POST', path: RESPONSES, ...o, headers: { originator: 'codex_cli_rs', 'session-id': o.session ?? null, ...(o.headers || {}) }, body: { model: 'gpt-5-codex', instructions: 'be brief', input: [{ role: 'user', content: 'hi' }], stream: true, ...(o.body || {}) } });

scenario('codex/relay', { about: 'the Codex path goes to Codex accounts, others to Claude accounts' }, async (t) => {
  t.config({ accounts: [t.oauth('a'), t.codex('x'), t.codex('y', { priority: 1 })] });
  t.codexQuota('x', { five: [12.5, t.sec('2h')], week: [40, t.sec('4d')], plan: 'pro', active: 'primary', extra: { spark: { name: 'GPT-5.3-Codex-Spark', week: [70, t.sec('3d')] } } });
  await t.start();
  await respond(t, 'stream', { session: 'c1', headers: { 'ChatGPT-Account-Id': 'client-own', Authorization: 'Bearer client-own', 'accept-encoding': 'br' } });
  await respond(t, 'json', { body: { stream: undefined } });
  await t.ask('claude');
  await t.req('models', { path: '/backend-api/codex/models?client_version=1' });
  await t.req('another chatgpt path', { path: '/backend-api/wham/usage' });
  await respond(t, 'pinned to a claude account', { path: `/tc-acct/a${RESPONSES}` });
  await t.ask('claude pinned to codex', { path: '/tc-acct/x/v1/messages' });
  await t.status();
  await t.cli('cli status', ['status']);
});

scenario('codex/quota-429', { about: 'Codex windows spent: one, a model limit, all' }, async (t, p) => {
  t.config({ accounts: [t.codex('x'), t.codex('y')] });
  const spent = (h, message = 'limit') => ({ status: 429, headers: h, json: { error: { type: 'usage_limit_reached', message, plan_type: 'pro', resets_in_seconds: 3600 } } });
  const { codexHeaders } = await import('../provider.mjs');
  p.on({ path: RESPONSES, account: 'x' }, spent(codexHeaders({ five: [100, t.sec('1h')], week: [50, t.sec('4d')], plan: 'pro' })));
  await t.start();
  await respond(t, 'y serves');
  await respond(t, 'y again');
  await t.status();
  p.on({ path: RESPONSES, account: 'y' }, (rec, q) => (rec.body.model === 'gpt-5-spark' ? spent(codexHeaders({ five: [10, t.sec('1h')], week: [10, t.sec('4d')], extra: { spark: { name: 'Spark', week: [100, t.sec('2d')] } } })) : q.codexResponse(rec)));
  await respond(t, 'a model limit', { body: { model: 'gpt-5-spark' } });
  await respond(t, 'the other model still serves');
  p.on({ path: RESPONSES }, spent(codexHeaders({ five: [100, t.sec('1h')], week: [100, t.sec('4d')] })));
  await respond(t, 'nobody');
  await t.status('status 2');
});

scenario('codex/failures', { about: 'an unsupported model, 5xx, a failed response in the stream, 401 with refresh' }, async (t, p) => {
  t.config({ accounts: [t.codex('x'), t.codex('y')] });
  const unsupported = { status: 400, json: { detail: "The 'gpt-6' model is not supported when using Codex with a ChatGPT account." } };
  p.on({ path: RESPONSES, account: 'x' }, (rec, q) => (rec.body.model === 'gpt-6' ? unsupported : q.codexResponse(rec)));
  await t.start();
  await respond(t, 'y has the model', { body: { model: 'gpt-6' } });
  await respond(t, 'y at once', { body: { model: 'gpt-6' } });
  p.on({ path: RESPONSES }, unsupported);
  await respond(t, 'nobody has it', { body: { model: 'gpt-6' } });
  await respond(t, 'nobody has it, asked again', { body: { model: 'gpt-6' } });
  p.rules = [];
  p.on({ path: RESPONSES }, { status: 503, json: { error: { message: 'x' } } }, 1);
  await respond(t, 'hops on 503');
  const response = { id: 'resp_f', object: 'response', status: 'in_progress' };
  p.on({ path: RESPONSES }, { sse: [{ event: 'response.created', data: { type: 'response.created', response } }, { event: 'response.failed', data: { type: 'response.failed', response: { ...response, status: 'failed', error: { code: 'server_is_overloaded', message: 'x' } } } }] }, 1);
  await respond(t, 'hops on a failed stream');
  p.on({ path: RESPONSES, account: 'x' }, { status: 401, json: { detail: 'expired' } }, 1);
  await respond(t, 'refreshes on 401');
  p.on({ host: 'auth.openai.com' }, { status: 401, json: { error: { code: 'refresh_token_reused', message: 'reused' } } });
  p.on({ path: RESPONSES }, { status: 401, json: { detail: 'expired' } }, 3);
  await respond(t, 'a dead token');
  await t.status();
});

scenario('codex/import-from', { about: 'an account that lives in a Codex auth.json' }, async (t) => {
  const jwt = (claims) => ['e30', Buffer.from(JSON.stringify(claims)).toString('base64url'), 'sig'].join('.');
  t.write('~/.codex/auth.json', { tokens: { id_token: jwt({ email: 'x@example.test', 'https://api.openai.com/auth': { chatgpt_account_id: 'acct-x', chatgpt_plan_type: 'plus', chatgpt_user_id: 'user-x' } }), access_token: 'codex-at-x-1', refresh_token: 'codex-rt-x-1', account_id: 'acct-x' } });
  t.config({ accounts: [{ name: 'mine', type: 'oauth', provider: 'codex' }, { name: 'gone', type: 'oauth', provider: 'codex', importFrom: '~/.codex/none.json' }, { name: 'claude file', type: 'oauth', importFrom: '~/.claude/.credentials.json' }, { name: 'nothing', type: 'oauth' }] });
  t.write('~/.claude/.credentials.json', { claudeAiOauth: { accessToken: 'sk-ant-oat01-f-1', refreshToken: 'sk-ant-ort01-f-1', expiresAt: t.in('8h'), subscriptionType: 'max', rateLimitTier: 'default_claude_max_5x' } });
  await t.start();
  await respond(t, 'codex');
  await t.ask('claude');
  await t.status();
});

const backend = (over = {}) => ({ upstream: 'http://backend.test/anthropic', ...over });

scenario('backend/relay', { about: 'a third-party API: its address, key header, model map, body fields, betas' }, async (t) => {
  t.config({ accounts: [
    t.key('z', backend({ apiKey: 'sk-third-z', modelMap: { 'claude-opus-5': 'big-model', 'claude-haiku-5': 'small-model' }, stripRequestFields: ['context_management', 'thinking', 'cache_control.scope', 'content.fallback', 'tools.advisor'] })),
    t.oauth('o', { priority: 1, upstream: 'https://relay.test', expiresAt: t.in('-1h') })] });
  await t.start();
  const body = {
    context_management: { x: 1 }, thinking: { type: 'enabled' }, metadata: { user_id: 'user_aaa_account_aaaaaaaa-0000-4000-8000-0000000000ff_session_x' }, system: [{ type: 'text', text: 's', cache_control: { type: 'ephemeral', scope: 'global' } }],
    tools: [{ type: 'advisor_20260301', name: 'advisor' }, { name: 'bash', input_schema: {}, cache_control: { scope: 'x' } }], tool_choice: { type: 'tool', name: 'advisor' },
    messages: [{ role: 'user', content: [{ type: 'text', text: 'hi' }, { type: 'fallback', cache_control: { type: 'ephemeral' } }] }, { role: 'assistant', content: [{ type: 'tool_use', id: 't1', name: 'bash', input: {} }, { type: 'tool_use', id: 'orphan', name: 'bash', input: {} }] }, { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't1', content: 'ok' }, { type: 'tool_result', tool_use_id: 'nobody', content: 'x' }] }],
  };
  await t.ask('rewritten', { body, headers: { 'anthropic-beta': 'advisor-tool-2026-03-01,context-1m' } });
  await t.ask('mapped model, stream', { model: 'claude-haiku-5', stream: true });
  await t.ask('unmapped model', { model: 'claude-sonnet-5' });
  await t.ask('not json', { body: '{"model": "claude-opus-5", oops' });
  await t.ask('a login with its own upstream, never renewed', { path: '/tc-acct/o/v1/messages', body });
  await t.ask('thread refused', { body: { thread: { type: 'continue', previous_message_id: 'm' } } });
  await t.status();
});

scenario('backend/tool-pairs', { about: 'tool pairs are repaired and the account uuid replaced for Anthropic too' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  await t.ask('orphans', { body: { metadata: { user_id: 'user_abc_account_11111111-2222-4333-8444-555555555555_session_x' }, messages: [{ role: 'user', content: 'go' }, { role: 'assistant', content: [{ type: 'tool_use', id: 'x', name: 'n', input: {} }] }, { role: 'user', content: 'on' }, { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'q', content: '' }] }] } });
  await t.ask('metadata as json', { body: { metadata: { user_id: JSON.stringify({ device_id: 'd', account_uuid: '11111111-2222-4333-8444-555555555555', session_id: 's' }) } } });
  await t.ask('nothing to repair', { body: { messages: [{ role: 'assistant', content: [{ type: 'tool_use', id: 'x', name: 'n', input: {} }] }, { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'x', content: 'y' }] }] } });
});

scenario('backend/quota', { about: 'the usage endpoints of known backends, and headers made from them', unordered: true }, async (t, p) => {
  t.config({ synthesizeQuotaHeaders: true, accounts: [t.key('zai', { upstream: 'https://api.z.ai/api/anthropic' }), t.key('kimi', { upstream: 'https://api.kimi.com/coding' }), t.key('moon', { upstream: 'https://api.moonshot.ai/anthropic' })] });
  p.on({ host: 'api.z.ai', path: '/api/monitor/usage/quota/limit' }, { json: { data: { limits: [{ type: 'TOKENS_LIMIT', unit: 3, number: 5, percentage: 42, nextResetTime: t.in('2h') }, { type: 'TOKENS_LIMIT', unit: 6, number: 1, percentage: 10, nextResetTime: t.in('5d') }] } } });
  p.on({ host: 'api.z.ai', path: '/api/biz/account/query-customer-account-report' }, { json: { success: true, data: { availableBalance: 3.5 } } });
  p.on({ host: 'api.kimi.com', path: '/coding/v1/usages' }, { json: { usage: { limit: '100', used: '25', resetTime: t.iso('5d') }, usages: { limit_5h: { used_ratio: 0.5, reset_time: t.iso('2h') }, limit_7d: { used_ratio: 0.25, reset_time: t.iso('5d') } } } });
  p.on({ host: 'api.moonshot.ai', path: '/v1/users/me/balance' }, { json: { code: 0, status: true, data: { available_balance: 7.25, cash_balance: -1 } } });
  await t.start();
  await t.post('probe', '/teamclaude/probe');
  await t.ask('with made-up headers', { path: '/tc-acct/zai/v1/messages' });
  await t.status();
  await t.cli('cli status', ['status']);
});

const OXINFER = `
const http = require('http'); const fs = require('fs'); const dir = __dirname;
const key = process.env.OXINFER_API_KEY;
fs.appendFileSync(dir + '/launches', JSON.stringify({ argv: process.argv.slice(2), env: Object.keys(process.env).sort() }) + '\\n');
const server = http.createServer((req, res) => {
  if (req.url === '/health') { res.end('{}'); return; }
  let body = ''; req.on('data', (c) => { body += c; });
  req.on('end', () => {
    const ok = (req.headers['x-api-key'] || String(req.headers.authorization || '').replace(/^Bearer /, '')) === key;
    fs.appendFileSync(dir + '/requests', JSON.stringify({ url: req.url, method: req.method, headers: Object.keys(req.headers).sort(), body, ok }) + '\\n');
    if (fs.existsSync(dir + '/crash')) { res.end('{}'); setTimeout(() => process.exit(3), 20); return; }
    res.setHeader('x-internal', 'no'); res.setHeader('content-type', 'application/json');
    if (req.url.startsWith('/v1/messages')) res.end(JSON.stringify({ id: 'msg_local', type: 'message', role: 'assistant', model: JSON.parse(body).model, content: [{ type: 'text', text: 'served by local' }], usage: { input_tokens: 1, output_tokens: 1 } }));
    else if (req.url === '/v1/images/generations') res.end(JSON.stringify({ data: [{ b64_json: 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==' }] }));
    else if (req.url === '/v1/embeddings') res.end('{"data":[]}');
    else { res.statusCode = 404; res.end('{"error":{"message":"no such route"}}'); }
  });
});
server.listen(17717, '127.0.0.1', () => process.stderr.write('[API: http://127.0.0.1:17717/v1 (OpenAI-compatible)]\\n'));
process.on('SIGTERM', () => process.exit(0));
`;
const oxinfer = (t) => { t.write('~/ox/oxinfer', `#!${process.execPath}\n${OXINFER}`); chmodSync(`${HOME}/ox/oxinfer`, 0o755); };

scenario('local-ai/run', { about: 'localAI with its own executable: messages, passthrough, images over MCP, status, stop' }, async (t) => {
  oxinfer(t);
  t.config({ proxy: { mcp: 'read' }, localAI: { enabled: true, binary: `${HOME}/ox/oxinfer`, models: { qwen: 'Qwen/Qwen3:Q4', flux: { source: 'org/flux', options: { kind: 'image', x: true } } }, imageModel: 'flux', autoStart: false, parallel: 2, outputDir: `${HOME}/images` }, accounts: [t.oauth('a'), { id: '00000000-0000-4000-8000-0000000000ee', name: 'local', type: 'apikey', localAI: true, modelMap: { qwen: 'qwen' } }] });
  await t.start();
  await t.status('status before');
  await t.ask('local model', { model: 'qwen' });
  await t.ask('claude model', { model: 'claude-opus-5' });
  await t.req('embeddings', { method: 'POST', path: '/v1/embeddings?x=1', body: { input: 'x' }, headers: { Cookie: 'no' } });
  await t.req('embeddings by GET', { path: '/v1/embeddings' });
  await t.req('unknown', { method: 'POST', path: '/v1/images/none', body: {} });
  const r = await t.post('image over mcp', '/teamclaude/mcp', { jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name: 'generate_image', arguments: { prompt: 'a cat', size: '64x64', n: 1 } } }, { quiet: true });
  t.steps['image over mcp'].json = r.json()?.result?.content?.map((c) => c.type);
  await t.status('status running');
  await t.cli('local status', ['local', 'status']);
  t.write('~/ox/crash', '');
  await t.req('crashes', { method: 'POST', path: '/v1/embeddings', body: {} });
  await t.logged(/oxinfer exited \(code 3\)/);
  await t.status('status after the crash');
});

scenario('local-ai/off', { about: 'local AI not enabled, badly configured, a missing executable' }, async (t) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  await t.req('off', { method: 'POST', path: '/v1/embeddings', body: {} });
  t.edit((c) => { c.localAI = { enabled: true, binary: '/nowhere/oxinfer', models: {}, autoStart: false }; });
  await t.post('reload', '/teamclaude/reload');
  await t.req('missing', { method: 'POST', path: '/v1/embeddings', body: {} });
  t.edit((c) => { c.localAI = { enabled: true, nonsense: 1 }; });
  await t.post('reload with nonsense', '/teamclaude/reload');
  await t.status();
  await t.cli('local status', ['local', 'status']);
  await t.cli('local', ['local', 'nope']);
});
