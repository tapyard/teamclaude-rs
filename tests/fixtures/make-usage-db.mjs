// Writes the usage databases the Rust store is checked against (src/usage/tests.rs), with the sample's own code:
//   HOME=<empty dir> node tests/fixtures/make-usage-db.mjs <sample dir> [rust-written.db]
// With a second argument it only opens that file with the sample and prints what it reads there.
import { rmSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const [sample, check] = process.argv.slice(2);
const load = name => import(pathToFileURL(resolve(sample, 'src/usage', name)).href);
const { openUsageStore, closeUsageStore, usageStats } = await load('db.js');
const { recordRequest } = await load('record.js');
const { usageSummary } = await load('query.js');
const { schemaVersion } = await load('schema.js');
const { DatabaseSync } = process.getBuiltinModule('node:sqlite');

const here = dirname(fileURLToPath(import.meta.url));
const T0 = Date.UTC(2026, 10, 17, 12, 0, 0);
const HOUR = 3_600_000;

/** Everything a reader can tell about the file: definitions, pragmas, rows with their storage types. */
function describe(store) {
  const all = sql => store.db.prepare(sql).all().map(row => ({ ...row }));
  const typed = table => {
    const columns = all(`SELECT name FROM pragma_table_info('${table}')`).map(c => c.name);
    const list = columns.map(c => `${c}, typeof(${c}) AS ${c}_type`).join(', ');
    return all(`SELECT ${list} FROM ${table} ORDER BY ${columns[0]}, ${columns[1]}`);
  };
  return {
    stats: usageStats(store),
    version: schemaVersion(store.db),
    journalMode: store.db.prepare('PRAGMA journal_mode').get().journal_mode,
    schema: all("SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_stat%' ORDER BY name"),
    statTables: all('SELECT DISTINCT tbl FROM sqlite_stat1 ORDER BY tbl').map(r => r.tbl),
    dim: typed('dim'),
    usage: typed('usage'),
    usageHourly: typed('usage_hourly'),
    summaries: Object.fromEntries(['5h', '7d'].map(w => [w, usageSummary(store, w, T0 + 1000)])),
  };
}

function open(path) {
  return openUsageStore({ path, now: () => T0, sessions: true });
}

if (check) {
  const store = open(check);
  console.log(JSON.stringify(describe(store)));
  // The sample writes on into it, as after a rollback.
  console.log(recordRequest(store, { ts: T0 + 2000, caller: 'after-rollback', model: 'm', account: 'a', input: 1 }));
  console.log(JSON.stringify(usageStats(store)));
  closeUsageStore(store);
  process.exit(0);
}

const fresh = name => {
  const path = join(here, name);
  for (const suffix of ['', '-wal', '-shm']) rmSync(path + suffix, { force: true });
  return path;
};

const path = fresh('usage-node.db');
const store = open(path);
const entries = [
  { ts: T0 - HOUR, caller: 'laptop', model: 'claude-opus-4-5', account: 'acct-a', input: 700, cacheRead: 120000,
    cacheWrite: 4000, output: 900, status: 200, costMicro: 4321, sessionId: 'sess-1', requestId: 'req_01' },
  { ts: T0 - HOUR + 1, caller: 'ci-runner', model: 'claude-sonnet-4-5', account: 'acct-b', status: 429 },
  { ts: T0 - 2 * HOUR, caller: 'ci-runner', model: 'claude-opus-4-5', account: 'acct-a', input: 10.9, output: '5',
    status: 403, capped: true, sessionId: 'has space', requestId: null },
  { ts: T0 - 48 * HOUR, account: 'acct-a', input: 1, costMicro: -3 },
];
for (const entry of entries) recordRequest(store, entry);
const described = describe(store);
closeUsageStore(store);
writeFileSync(join(here, 'usage-node.json'), JSON.stringify({ t0: T0, entries, described }, null, 2) + '\n');

// The shape version 1 shipped (test/usage-schema-v2.test.js).
const v1 = new DatabaseSync(fresh('usage-node-v1.db'));
v1.exec(`
CREATE TABLE IF NOT EXISTS dim (
  id    INTEGER PRIMARY KEY,
  kind  TEXT NOT NULL,
  label TEXT NOT NULL,
  UNIQUE (kind, label)
);

CREATE TABLE IF NOT EXISTS usage (
  ts          INTEGER NOT NULL,
  caller_id   INTEGER NOT NULL,
  model_id    INTEGER NOT NULL,
  account_id  INTEGER NOT NULL,
  tokens      INTEGER NOT NULL,
  input       INTEGER NOT NULL,
  cache_read  INTEGER NOT NULL,
  cache_write INTEGER NOT NULL,
  output      INTEGER NOT NULL,
  status      INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS usage_group ON usage (caller_id, model_id, account_id, ts, tokens);
CREATE INDEX IF NOT EXISTS usage_ts ON usage (ts);

CREATE TABLE IF NOT EXISTS usage_hourly (
  caller_id   INTEGER NOT NULL,
  model_id    INTEGER NOT NULL,
  account_id  INTEGER NOT NULL,
  hour        INTEGER NOT NULL,
  req         INTEGER NOT NULL,
  tokens      INTEGER NOT NULL,
  input       INTEGER NOT NULL,
  cache_read  INTEGER NOT NULL,
  cache_write INTEGER NOT NULL,
  output      INTEGER NOT NULL,
  refusals    INTEGER NOT NULL,
  PRIMARY KEY (caller_id, model_id, account_id, hour)
) WITHOUT ROWID;
`);
v1.exec("INSERT INTO dim (kind, label) VALUES ('caller', 'ci-agent'), ('model', 'claude-opus-5'), ('account', 'acct-a')");
v1.prepare(`INSERT INTO usage (ts, caller_id, model_id, account_id, tokens, input, cache_read, cache_write, output, status)
  VALUES (?, 1, 2, 3, 30, 10, 0, 0, 20, 200)`).run(T0);
v1.prepare(`INSERT INTO usage_hourly (caller_id, model_id, account_id, hour, req, tokens, input, cache_read, cache_write, output, refusals)
  VALUES (1, 2, 3, ?, 1, 30, 10, 0, 0, 20, 0)`).run(Math.floor(T0 / HOUR));
v1.exec('PRAGMA user_version = 1');
v1.close();
