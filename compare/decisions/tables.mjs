// Writes tests/fixtures/routing-tables.json: the rows of the sample's tables of routing transitions and its invariants,
// each with the sentence of the documentation it rests on.
//
//   node compare/decisions/tables.mjs [--sample tmp/node]

import { writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';

const { values } = parseArgs({ options: { sample: { type: 'string' } } });
const root = join(dirname(fileURLToPath(import.meta.url)), '..', '..');
const sample = resolve(values.sample ?? process.env.TC_SAMPLE ?? join(root, 'tmp', 'node'));
const load = (/** @type {string} */ file) => import(pathToFileURL(join(sample, 'test-helpers', file)).href);
const { TRANSITIONS, QUOTES } = await load('routing-transitions.js');
const { ROLLOVER, ROLLOVER_QUOTES } = await load('routing-rollover.js');
const { catalog } = await load('routing-invariants.js');

const cite = (/** @type {any} */ row, /** @type {Record<string, string>} */ quotes) => (typeof row.docs === 'string'
  ? { file: row.docs.split(':')[0], quotes: [quotes[row.id]] } : { inferred: row.docs.inferred });
const table = {
  transitions: TRANSITIONS.map((/** @type {any} */ r) => ({ id: r.id, key: `${r.machine}|${r.state}|${r.event}|`, advisor: r.shape ? r.shape.advisor : null, expect: r.expect, ...cite(r, QUOTES) })),
  rollover: ROLLOVER.map((/** @type {any} */ r) => ({ id: r.id, state: r.state, event: r.event, expect: r.expect, reachable: r.reachable, ...cite(r, ROLLOVER_QUOTES) })),
  invariants: catalog().map((/** @type {any} */ i) => ({ id: i.id, gap: i.gap ?? null, runFloor: i.runFloor ?? null, file: i.doc.split(':')[0], quotes: [i.quote].flat() })),
};
const lines = Object.entries(table).map(([name, rows]) => `"${name}": [\n${rows.map((/** @type {any} */ r) => JSON.stringify(r)).join(',\n')}\n]`);
writeFileSync(join(root, 'tests/fixtures/routing-tables.json'), `{\n${lines.join(',\n')}\n}\n`);
