// The provider breaks: 5xx, no connection, silence, streams that die. And the client leaves.
import { scenario, client, sleep, HOME } from '../harness.mjs';
import { messageEvents } from '../provider.mjs';

const M = '/v1/messages';
const down = (status, message = 'Overloaded') => ({ status, json: { type: 'error', error: { type: status === 529 ? 'overloaded_error' : 'api_error', message } }, headers: { 'request-id': `req_${status}` } });

for (const status of [500, 502, 503, 504, 529]) {
  scenario(`5xx/${status}`, { about: 'one hop to the other account, then the error as it is' }, async (t, p) => {
    t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
    p.on({ path: M }, down(status), 1);
    await t.start();
    await t.ask('b serves');
    p.on({ path: M }, down(status));
    await t.ask('both fail');
    await t.ask('pinned', { path: '/tc-acct/a/v1/messages' });
    await t.ask('stream', { stream: true });
    await t.status();
  });
}

scenario('5xx/alone', { about: 'a single account: nothing to hop to' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.on({ path: M }, { status: 502, body: '<html>bad gateway</html>', headers: { 'content-type': 'text/html' } });
  await t.start();
  await t.ask('ask');
});

scenario('connect/reset', { about: 'the connection is reset before an answer', expected: ['reset'] }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  p.on({ path: M }, { reset: true }, 1);
  await t.start();
  await t.ask('reset');
  await t.ask('next one');
  await t.status();
});

scenario('connect/refused', { about: 'nothing listens at an account\'s upstream; another host can take over', expected: ['refused'] }, async (t) => {
  t.config({ accounts: [t.key('k', { upstream: 'http://refused.test:81' }), t.oauth('b', { priority: 1 })] });
  await t.start();
  await t.ask('refused');
  await t.ask('refused, pinned', { path: '/tc-acct/k/v1/messages' });
  await t.status();
});

scenario('connect/unknown-host', { about: 'an upstream name that does not resolve', expected: ['lookup'], unknownHosts: ['no-such-host.test'] }, async (t) => {
  t.config({ accounts: [t.key('k', { upstream: 'http://no-such-host.test' }), t.oauth('b', { priority: 1 })] });
  await t.start();
  await t.ask('b takes over');
  t.edit((c) => { c.accounts.pop(); });
  await t.post('reload', '/teamclaude/reload');
  await t.ask('lookup fails alone');
});

scenario('connect/silent-name-server', { about: 'forty requests wait for a name nobody answers for; an edit of the config does not', unordered: true }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')], stormRamp: { enabled: false } });
  await t.start();
  p.deaf = true;
  const asks = Array.from({ length: 40 }, (_, i) => t.ask(`ask ${i}`, { tag: `t${i}`, session: `s${i}` }));
  await sleep(500);
  const asked = Date.now();
  await t.post('an edit meanwhile', '/teamclaude/priority', { account: 'a', priority: 3 });
  t.record('answered within a second', Date.now() - asked < 1000);
  p.deaf = false;
  await Promise.all(asks);
});

scenario('connect/header-timeout', { about: 'the provider never answers', expected: ['silence', 'stream silence'] }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  p.on({ path: M }, { hang: true }, 2);
  await t.start({ env: { TEAMCLAUDE_UPSTREAM_HEADERS_TIMEOUT_MS: '400' } });
  await t.ask('silence');
  await t.ask('stream silence', { stream: true });
  await t.ask('answers again');
  await t.status();
});

scenario('connect/body-timeout', { about: 'an answer that stops in the middle', expected: ['body stops'] }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  const events = messageEvents({ id: 'msg_1' });
  p.on({ path: M, stream: true }, { sse: [...events.slice(0, 4), { untilClosed: true }] }, 1);
  p.on({ path: M, stream: false }, { parts: ['{"type":"message",', { untilClosed: true }], headers: { 'content-type': 'application/json' } }, 1);
  await t.start({ env: { TEAMCLAUDE_UPSTREAM_BODY_TIMEOUT_MS: '400', TEAMCLAUDE_UPSTREAM_HEADERS_TIMEOUT_MS: '500' } });
  await t.ask('stream stops', { stream: true, session: 's1' });
  await t.ask('body stops');
  await t.status();
});

scenario('connect/slow-body', { about: 'an answer that comes in pieces' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.on({ path: M }, { parts: ['{"type":"message",', { sleep: 80 }, '"id":"msg_slow",', { sleep: 80 }, '"usage":{"input_tokens":1,"output_tokens":2}}'], headers: { 'content-type': 'application/json' } });
  await t.start();
  await t.ask('ask');
});

const failed = (code) => [{ event: 'error', data: { type: 'error', error: { type: code, message: 'Overloaded' } } }];

scenario('stream/error-first', { about: 'an error event first: the other account takes over unseen; other errors are relayed' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  p.on({ path: M }, { sse: failed('overloaded_error') }, 1);
  await t.start();
  await t.ask('hops', { stream: true });
  p.on({ path: M }, { sse: failed('overloaded_error') });
  await t.ask('both fail', { stream: true });
  p.on({ path: M }, { sse: failed('invalid_request_error') });
  await t.ask('about the request', { stream: true });
  await t.ask('pinned', { stream: true, path: '/tc-acct/a/v1/messages' });
  await t.status();
});

scenario('stream/failover-policy', { about: 'streamFailover: hops and retries', timeout: 30_000 }, async (t, p) => {
  t.config({ streamFailover: { hops: 2, retries: 1, retryDelaySeconds: 0.2 }, accounts: [t.oauth('a'), t.oauth('b'), t.oauth('c')] });
  p.on({ path: M }, { sse: failed('overloaded_error') }, 4);
  await t.start();
  await t.ask('served by the fifth attempt', { stream: true });
  t.edit((c) => { c.streamFailover = { hops: 0 }; });
  await t.post('reload', '/teamclaude/reload');
  p.on({ path: M }, { sse: failed('overloaded_error') }, 1);
  await t.ask('no hops', { stream: true });
});

scenario('stream/error-later', { about: 'an error event after the first content' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  p.on({ path: M }, { sse: [...messageEvents({ id: 'msg_1' }).slice(0, 4), ...failed('overloaded_error')] }, 1);
  await t.start();
  await t.ask('relayed', { stream: true, session: 's1' });
  await t.status();
});

scenario('stream/cut', { about: 'the provider\'s connection breaks before and after the first event', expected: ['before the first event', 'a json body', 'shorter than announced'] }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  p.on({ path: M }, { sse: [...messageEvents({ id: 'msg_1' }).slice(0, 4), { cut: true }] }, 1);
  await t.start();
  await t.ask('in the middle', { stream: true, session: 's1' });
  p.on({ path: M }, { sse: [{ cut: true }] }, 1);
  await t.ask('before the first event', { stream: true });
  p.on({ path: M }, { parts: ['{"type":"mess', { cut: true }], headers: { 'content-type': 'application/json' } }, 1);
  await t.ask('a json body');
  p.on({ path: M }, { json: { a: 1 }, length: 500 }, 1);
  p.on({ path: M }, { parts: ['{"a":1}', { cut: true }], headers: { 'content-type': 'application/json', 'content-length': '500' } }, 1);
  await t.ask('shorter than announced');
  await t.status();
});

scenario('stream/peek-bounds', { about: 'a first event that takes long: the stream is let through after the hold' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  p.on({ path: M }, { sse: [': waiting\n\n', { gate: 'late' }, ...messageEvents({ id: 'msg_1' })] });
  await t.start({ env: { TEAMCLAUDE_STREAM_PEEK_HOLD_MS: '200' } });
  const r = await client.open(t.asking({ stream: true }));
  t.record('the head came while the first event was still awaited', await r.until((x) => x.text().includes('waiting')));
  p.open('late');
  await r.done;
  t.record('whole stream', r.text().split('\n'));
});

scenario('client/leaves-mid-stream', { about: 'the client goes away: the request upstream is cancelled' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  p.on({ path: M }, { sse: [...messageEvents({ id: 'msg_1' }).slice(0, 4), { untilClosed: true }] }, 1);
  await t.start({ args: ['--activity-log', `${HOME}/activity.log`] });
  const r = await client.open(t.asking({ stream: true, session: 's1' }));
  await r.until((x) => x.text().includes('content_block_delta'));
  r.sock.destroy();
  t.record('cancelled upstream', await t.until('the provider saw the connection close', () => p.requests[0]?.clientClosed));
  await t.until('no session is in flight', async () => (await t.peek()).upstreamPool.active === 0);
  await t.ask('next one');
  await t.status();
});

scenario('client/leaves-before-the-head', { about: 'the client goes away while the provider thinks' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a'), t.oauth('b')] });
  p.on({ path: M }, { hang: true }, 1);
  await t.start();
  const r = await client.open(t.asking());
  await p.arrived(1);
  r.sock.destroy();
  await t.until('the provider saw the connection close', () => p.requests[0]?.clientClosed);
  await t.logged(/Client disconnected/);
  await t.ask('next one');
  await t.status();
});

scenario('client/leaves-mid-upload', { about: 'the client goes away before its request is complete' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  await t.start();
  const r = await client.open({ raw: 'POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 500\r\n\r\n{"model":"claude-opus-5"' });
  await sleep(100);
  r.sock.destroy();
  await sleep(200);
  t.record('nothing reached the provider', p.requests.length === 0);
  await t.ask('next one');
});

scenario('client/slow-reader', { about: 'a client that does not read holds the provider back, and gets everything in the end' }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')] });
  const line = `data: {"type":"ping","pad":"${'x'.repeat(60_000)}"}\n\n`;
  p.on({ path: M }, { sse: Array.from({ length: 200 }, () => line) });
  await t.start();
  const r = await client.open(t.asking({ stream: true }));
  await r.until((x) => x.head);
  r.sock.pause();
  await sleep(500);
  t.record('one request upstream while the client rests', p.requests.length);
  r.sock.resume();
  await r.done;
  t.record('size', r.body.length);
});

scenario('parallel/mixed', { about: 'twelve requests at once, streams among them', unordered: true }, async (t) => {
  t.config({ accounts: [t.oauth('a')], stormRamp: { enabled: false } });
  await t.start();
  await Promise.all(Array.from({ length: 12 }, (_, i) => t.ask(`request ${String(i).padStart(2, '0')}`, { tag: `t${i}`, stream: i % 2 === 0, session: i % 3 ? `s${i % 3}` : undefined })));
  await t.status();
});

scenario('parallel/streams-interleave', { about: 'six open streams served side by side', unordered: true }, async (t, p) => {
  t.config({ accounts: [t.oauth('a')], stormRamp: { enabled: false } });
  const events = messageEvents({ id: 'msg_x' });
  p.on({ path: M }, (rec) => ({ sse: [...events.slice(0, 4), { gate: 'all' }, ...events.slice(4)] }));
  await t.start();
  const open = await Promise.all(Array.from({ length: 6 }, (_, i) => client.open(t.asking({ stream: true, tag: undefined, headers: { 'x-tag': `t${i}` }, session: `s${i}` }))));
  t.record('all began', await Promise.all(open.map((r) => r.until((x) => x.text().includes('content_block_delta')))));
  t.record('sessions', (await t.peek()).sessions);
  p.open('all');
  await Promise.all(open.map((r) => r.done));
  t.record('all ended', open.map((r) => r.complete && r.text().includes('message_stop')));
  await t.status();
});
