// The parts of the comparison that could let a difference through. `node --test compare/selftest.mjs`; needs no namespace and no build.

import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import * as client from './client.mjs';
import { Allowed, diff } from './diff.mjs';

const ONE = 'HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\none';
const TWO = 'HTTP/1.1 201 Created\r\nContent-Length: 3\r\n\r\ntwo';

for (const [name, pieces] of Object.entries({
  'in one piece': [ONE + TWO],
  'cut inside the second': [ONE + TWO.slice(0, 20), TWO.slice(20)],
  'one by one': [ONE, TWO],
})) for (const wait of [0, 60]) {
  test(`two pipelined answers, ${name}, the second read ${wait ? 'later' : 'at once'}`, { timeout: 20_000 }, async (t) => {
    const server = net.createServer((s) => s.on('error', () => {}).once('data', async () => {
      for (const p of pieces) { s.write(p); await new Promise((r) => setTimeout(r, 20)); }
      s.end();
    }));
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    t.after(() => server.close());
    const first = await client.open({ port: server.address().port, raw: 'x' });
    await first.done;
    await new Promise((r) => setTimeout(r, wait));
    const second = await client.request({ sock: first.sock, raw: '', timeout: 5000 });
    assert.deepEqual([first.head.status, first.text(), second.head?.status, second.text()], [200, 'one', 201, 'two']);
  });
}

/** `entries` as allowed.json, against a list of differences whose only row is `R`. */
function allowed(t, entries) {
  const dir = mkdtempSync(join(tmpdir(), 'tc-allowed-'));
  t.after(() => rmSync(dir, { recursive: true }));
  writeFileSync(join(dir, 'a.json'), JSON.stringify(entries));
  writeFileSync(join(dir, 'd.md'), '| Где | Node | Rust | Причина |\n|---|---|---|---|\n| R | a | b | c |\n');
  return new Allowed(join(dir, 'a.json'), join(dir, 'd.md'));
}
const rest = (list, left, right) => list.split('s', diff(left, right), [left, right]).rest.map((d) => d.path);

test('an entry that pins neither side has to say why', (t) => {
  const problems = (over) => allowed(t, [{ row: 'R', path: '/x', ...over }]).problems.length;
  assert.deepEqual([{}, { node: 'a' }, { rust: 'a' }, { where: { '/x': 'a' } }, { note: 'because' }].map(problems), [1, 0, 0, 0, 0]);
});

test('"where" pins what a wide path would let through', (t) => {
  const list = allowed(t, [{ row: 'R', path: '/steps/http:///**', where: { '/steps/http:///status': '^400$' } }]);
  const node = { steps: { 'http://': { status: 400, json: 1 } } };
  assert.deepEqual(rest(list, node, { steps: { 'http://': { status: 400 } } }), []);
  assert.deepEqual(rest(list, node, { steps: { 'http://': { status: 500 } } }), ['/steps/http:///status', '/steps/http:///json']);
});

test('"count" holds for each scenario by itself', (t) => {
  const list = allowed(t, [{ row: 'R', path: '/log/*', kind: 'missing', node: 'w', count: 1 }]);
  for (let i = 0; i < 2; i++) {
    assert.deepEqual(rest(list, { log: ['x', 'w'] }, { log: ['x'] }), []);
    assert.deepEqual(rest(list, { log: ['x', 'w', 'w'] }, { log: ['x'] }), ['/log/2']);
  }
});
