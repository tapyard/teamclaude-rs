// The provider refuses the account or the request: 400, 401, 402, 403.
import { scenario } from '../harness.mjs';

const problem = (status, type, message, details, headers) => ({ status, headers, json: { type: 'error', error: { type, message, ...(details ? { details } : {}) }, request_id: 'req_x' } });
const M = '/v1/messages';

for (const [name, reply] of Object.entries({
  'plain': problem(403, 'permission_error', 'Request not allowed'),
  'entitlement': problem(403, 'permission_error', 'OAuth authentication is currently not allowed for this organization.', { error_code: 'oauth_not_allowed_for_organization' }),
  'verification': problem(403, 'permission_error', 'Verify your identity', { error_code: 'verification_required', remediation_url: 'https://claude.ai/verify?x=1' }),
  'organization-disabled': problem(403, 'permission_error', 'Organization disabled, see https://claude.ai/restricted.', { error_code: 'organization_disabled' }),
  'html': { status: 403, body: '<html>no</html>', headers: { 'content-type': 'text/html' } },
  'too-large': { status: 403, json: { pad: 'x'.repeat(70_000) } },
})) {
  scenario(`403/${name}`, { about: 'the first account refused, the second serves; then both refused' }, async (t, p) => {
    t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
    p.on({ path: M, account: 'a' }, reply);
    await t.start();
    await t.ask('b serves');
    await t.ask('next one');
    await t.ask('pinned', { path: '/tc-acct/a/v1/messages' });
    p.on({ path: M }, reply);
    await t.ask('both refused');
    await t.status();
    await t.stop();
    await t.start();
    await t.status('status after a restart');
  });
}

scenario('403/scope', { about: 'a GET the pooled token has no scope for goes out on the client\'s login' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  const refused = problem(403, 'permission_error', 'OAuth token does not meet scope requirement', { error_code: 'oauth_scope_insufficient' });
  for (const account of ['a', 'b']) p.on({ path: '/v1/skills', account }, refused);
  p.on({ path: '/v1/skills', account: 'client' }, { json: { yours: true } });
  await t.start();
  await t.req('with a login', { path: '/v1/skills', headers: { Authorization: 'Bearer sk-ant-oat01-client-1', 'x-api-key': 'x' } });
  await t.req('without a login', { path: '/v1/skills' });
  await t.req('post is not relayed', { method: 'POST', path: '/v1/skills', body: {}, headers: { Authorization: 'Bearer sk-ant-oat01-client-1' } });
  await t.status();
});

scenario('401/scope', { about: 'the same said with a 401: the account stays in rotation' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  const refused = { status: 401, json: { type: 'error', error: { type: 'authentication_error', message: 'missing scope', reason: 'oauth_scope_insufficient' } } };
  p.on({ path: '/v1/files', account: 'a' }, refused);
  p.on({ path: '/v1/files', account: 'client' }, { json: { yours: true } });
  await t.start();
  await t.req('with a login', { path: '/v1/files', headers: { Authorization: 'Bearer sk-ant-oat01-client-1' } });
  await t.req('without a login', { path: '/v1/files' });
  await t.ask('still serves');
  await t.status();
});

scenario('401/api-key', { about: 'a rejected API key sidelines its account; the pool and then nobody serves' }, async (t, p) => {
  t.config({ accounts: [t.key('k'), t.oauth('b', { priority: 1 })] });
  p.on({ path: M, account: 'k' }, problem(401, 'authentication_error', 'invalid x-api-key'));
  await t.start();
  await t.ask('b serves');
  await t.ask('next');
  await t.status();
  await t.ask('pinned to the key', { path: '/tc-acct/k/v1/messages' });
  t.edit((c) => { c.accounts = [c.accounts[0]]; });
  await t.post('only the key is left', '/teamclaude/reload');
  await t.ask('nobody serves');
  t.edit((c) => { c.accounts[0].apiKey = 'sk-ant-api03-k2'; });
  await t.post('a new key', '/teamclaude/reload');
  await t.ask('serves again');
});

scenario('402/billing', { about: 'a key out of credit: 400 and 402 forms, the next key, all of them, a pin list' }, async (t, p) => {
  t.config({ accounts: [t.key('k'), t.key('l'), t.key('m')] });
  p.on({ path: M, account: 'k' }, problem(400, 'invalid_request_error', 'Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing.'));
  p.on({ path: M, account: 'l' }, problem(402, 'billing_error', 'Pay up'));
  await t.start();
  await t.ask('m serves');
  await t.ask('pin list moves on', { path: '/tc-acct/k,l,m/v1/messages' });
  await t.ask('pinned to a spent key', { path: '/tc-acct/k/v1/messages' });
  p.on({ path: M, account: 'm' }, problem(402, 'billing_error', 'Pay up'));
  await t.ask('nobody serves');
  await t.ask('nobody serves again');
  await t.status();
});

const credits = (status, details) => problem(status, 'invalid_request_error', 'Usage credits are required for this model. Enable them in settings.', { error_code: 'credits_required', ...details });
for (const [name, reply] of Object.entries({
  'not-in-plan': credits(400, { model: 'claude-fable-5' }),
  'allowance-spent': credits(403, { model: 'claude-fable-5', exhausted_included_allowance: true }),
  'about-the-request': problem(400, 'invalid_request_error', 'Usage credits are required for this model.'),
  'about-the-request-403': problem(403, 'permission_error', 'Usage credits are required for this model.'),
})) {
  scenario(`credits/${name}`, { about: 'a model family that needs usage credits on one account, then on all' }, async (t, p) => {
    t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
    p.on({ path: M, account: 'a' }, (rec, q) => (/fable/.test(rec.body.model) ? reply : q.message(rec)));
    await t.start();
    await t.ask('fable', { model: 'claude-fable-5' });
    await t.ask('fable again', { model: 'claude-fable-5' });
    await t.ask('opus stays', { model: 'claude-opus-5' });
    p.on({ path: M, account: 'b' }, reply);
    await t.ask('nobody has it', { model: 'claude-fable-5' });
    await t.ask('nobody has it, asked again', { model: 'claude-fable-5' });
    await t.status();
    await t.restart();
    await t.status('status after a restart');
  });
}

scenario('400/account-refused', { about: 'a 400 that is about the account, one that is about the request' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b', { priority: 1 })] });
  p.on({ path: M, account: 'a' }, problem(400, 'invalid_request_error', 'This organization has been disabled.'));
  await t.start();
  await t.ask('b serves');
  await t.status();
  p.on({ path: M, account: 'b' }, problem(400, 'invalid_request_error', 'messages: at least one message is required'));
  await t.ask('about the request');
  await t.ask('about the request, stream', { stream: true });
  await t.status('status 2');
  await t.cli('enable clears it', ['enable', 'a']);
  p.rules = [];
  await t.ask('a serves again');
});

scenario('400/other-errors', { about: '404, 413, 422 and an odd 400 are handed on as they are' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  await t.start();
  for (const status of [400, 404, 405, 408, 409, 413, 418, 422, 451]) {
    p.on({ path: M }, { ...problem(status, 'x_error', `status ${status}`), headers: { 'x-should-retry': 'false' } }, 1);
    await t.ask(`${status}`);
  }
  p.on({ path: M }, { status: 400, body: 'not json', headers: { 'content-type': 'application/json' } }, 1);
  await t.ask('400 not json');
  p.on({ path: M }, { status: 400, json: { pad: 'x'.repeat(70_000) } }, 1);
  await t.ask('400 large');
});
