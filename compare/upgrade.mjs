#!/usr/bin/env node
// The way from teamclaude-rs 0.1.0 to teamrouter-rs, with the published program of 0.1.0 and the files a release is made of:
//
//   node compare/upgrade.mjs <program of 0.1.0> <dist> <later program>
//
// <dist> is what scripts/release-binaries.sh wrote, with the two packages (`cargo package`) beside it; the later program is a build of
// this one with a higher version. Everything runs in a namespace of its own (ns.sh) and asks index.crates.io, static.crates.io and
// github.com over HTTPS, as an installed copy does; GitHub answers as it does for a renamed repository, 301 to the new name and then
// 302 to another host. Exit code 0: every step went as docs/usage.md#the-old-name says.

import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
if (!process.env.TC_INSIDE) {
  const paths = process.argv.slice(2).map((p) => resolve(p));
  if (paths.length !== 3 || !paths.every(existsSync)) { console.error('usage: upgrade.mjs <program of 0.1.0> <dist> <later program>'); process.exit(2); }
  const done = spawnSync('unshare', ['--user', '--map-root-user', '--mount', '--net', '--pid', '--fork', '--kill-child', 'sh', join(here, 'ns.sh'),
    String(process.getuid()), String(process.getgid()), homedir(), process.execPath, fileURLToPath(import.meta.url), ...paths], {
    stdio: 'inherit', env: { PATH: process.env.PATH, HOME: '/mnt/home', TC_INSIDE: '1', TC_SAMPLE: process.env.TC_SAMPLE ?? join(here, '../tmp/node'), LANG: 'C.UTF-8', NODE_NO_WARNINGS: '1' } });
  process.exit(done.status ?? 1);
}

const { Provider, HOSTS } = await import('./provider.mjs');
const { HOME, ROOT, writeFakes } = await import('./harness.mjs');
const { tarGz } = await import('./release.mjs');
const { generateCertChain } = await import(`${process.env.TC_SAMPLE}/src/x509.js`);
const [oldProgram, dist, laterProgram] = process.argv.slice(2);
const TARGET = `${process.arch === 'arm64' ? 'aarch64' : 'x86_64'}-unknown-linux-musl`;
const [OLD, NEW] = ['teamclaude-rs', 'teamrouter-rs'];
const sha = (data) => createHash('sha256').update(data).digest('hex');

// --- crates.io and GitHub ---------------------------------------------------------------------------------------------------------

const chain = generateCertChain([...Object.keys(HOSTS), '*.test']);
writeFileSync(`${ROOT}/ca.pem`, chain.caCertPem);
const provider = new Provider({ key: chain.leafKeyPem, cert: chain.leafCertPem });
await provider.start();
const packages = new Map(); // crate → { version → bytes }
const assets = new Map(); // v<version>/<file> → bytes
const missing = { status: 404, body: 'Not Found' };
const row = (name, vers, bytes) => JSON.stringify({ name, vers, deps: [], cksum: sha(bytes), features: {}, yanked: false });
provider.on({ host: 'index.crates.io' }, (rec) => {
  const versions = packages.get(/^\/te\/am\/(.+)$/.exec(rec.path)?.[1]);
  return versions ? { body: Object.entries(versions).map(([v, bytes]) => `${row(basename(rec.path), v, bytes)}\n`).join('') } : missing;
});
provider.on({ host: 'static.crates.io' }, (rec) => {
  const [, name, version] = /^\/crates\/([^/]+)\/([^/]+)\/download$/.exec(rec.path) ?? [];
  const bytes = packages.get(name)?.[version];
  return bytes ? { body: bytes } : missing;
});
provider.on({ host: 'github.com' }, (rec) => {
  if (rec.path.startsWith(`/tapyard/${OLD}/`)) return { status: 301, headers: { location: `https://github.com${rec.path.replace(OLD, NEW)}` } };
  const asset = new RegExp(`^/tapyard/${NEW}/releases/download/(.+)$`).exec(rec.path)?.[1];
  return assets.has(asset) ? { status: 302, headers: { location: `https://release-assets.githubusercontent.com/${asset}?sig=secret` } } : missing;
});
provider.on({ host: 'release-assets.githubusercontent.com' }, (rec) => ({ body: assets.get(rec.path.slice(1).split('?')[0]) }));
const publish = (name, version, bytes) => packages.set(name, { ...packages.get(name), [version]: bytes });
/** What was asked since the last call, as `host/path`. */
let seen = 0;
const asked = () => { const now = provider.requests.slice(seen).map((r) => `${r.to.replace(/^\w+:\/\//, '')}${r.path.split('?')[0]}`); seen = provider.requests.length; return now; };

// --- the machine ---------------------------------------------------------------------------------------------------------------------

writeFakes(process.execPath);
const bin = `${HOME}/.local/bin`;
const config = `${HOME}/.config`;
for (const d of [bin, config, `${ROOT}/tmp`]) mkdirSync(d, { recursive: true });
const install = (from, to) => { mkdirSync(dirname(to), { recursive: true }); copyFileSync(from, to); chmodSync(to, 0o755); return to; };
const env = { PATH: `${bin}:${ROOT}/bin:/usr/bin:/bin`, HOME, SHELL: '/bin/bash', TMPDIR: `${ROOT}/tmp`, NODE_EXTRA_CA_CERTS: `${ROOT}/ca.pem`, LANG: 'C.UTF-8' };
function run(program, args, more = {}) {
  return new Promise((done) => {
    const child = spawn(program, args, { env: { ...env, ...more }, cwd: HOME, stdio: ['ignore', 'pipe', 'pipe'] });
    let out = '';
    for (const s of [child.stdout, child.stderr]) s.on('data', (c) => { out += c; });
    child.on('close', (code) => done({ code, out }));
  });
}
const step = (what) => console.log(`ok  ${what}`);
const versionOf = async (program) => (await run(program, ['version'])).out;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
/** Start a server, wait for its status, call `use`, stop it. */
async function serving(program, use, more = { TEAMCLAUDE_DISABLE_AUTOUPDATE: '1' }) {
  const child = spawn(program, ['server', '--headless'], { env: { ...env, ...more }, cwd: HOME, stdio: ['ignore', 'pipe', 'pipe'] });
  let log = '';
  for (const s of [child.stdout, child.stderr]) s.on('data', (c) => { log += c; });
  let status = null;
  for (let i = 0; i < 400 && !status; i++) {
    try { const r = await fetch('http://127.0.0.1:3456/teamclaude/status', { headers: { 'x-api-key': 'tc-key' } }); if (r.ok) status = await r.json(); } catch { await sleep(25); }
  }
  assert.ok(status, `no status from ${program}: ${log}`);
  await use(status, () => log);
  const ended = new Promise((r) => child.on('close', r));
  child.kill('SIGTERM');
  assert.equal(await ended, 0, log);
}
const ask = async () => { const r = await fetch('http://127.0.0.1:3456/v1/messages', { method: 'POST', headers: { 'x-api-key': 'tc-key', 'content-type': 'application/json' }, body: JSON.stringify({ model: 'claude-opus-5', max_tokens: 1, messages: [{ role: 'user', content: 'hi' }] }) }); assert.equal(r.status, 200); await r.arrayBuffer(); };

// --- an installation of 0.1.0 -----------------------------------------------------------------------------------------------------------

const program = install(oldProgram, `${bin}/teamclaude`);
assert.match(await versionOf(program), /^0\.1\.0\nteamclaude-rs, /);
writeFileSync(`${config}/teamclaude.json`, JSON.stringify({ proxy: { port: 3456, apiKey: 'tc-key', usageHistory: true }, accounts: [{ name: 'a', type: 'apikey', apiKey: 'sk-ant-api03-a' }], unknownField: 1 }, null, 2), { mode: 0o600 });
await serving(program, ask);
for (const args of [['env'], ['alias', '--install'], ['service', 'install']]) { const r = await run(program, args); assert.equal(r.code, 0, r.out); }
const unit = (name) => `${config}/systemd/user/${name}.service`;
assert.ok(existsSync(unit('teamclaude')) && /teamclaude run --/.test(readFileSync(`${HOME}/.bashrc`, 'utf8')));
const kept = () => readdirSync(config).filter((n) => n !== 'systemd' && n !== 'update-check.json').sort();
const files = kept();
for (const n of ['teamclaude.json', 'teamclaude.state.json', 'teamclaude.usage.db', 'teamclaude-ca.pem', 'teamclaude-leaf.key']) assert.ok(files.includes(n), `${n} of ${files}`);
const ca = readFileSync(`${config}/teamclaude-ca.pem`, 'utf8');
step(`0.1.0 is installed: ${files.join(' ')}`);

// --- the publication, in the order of scripts/release-first.sh ------------------------------------------------------------------------------

publish(OLD, '0.1.0', tarGz({ [`${OLD}-0.1.0/release/binaries.json`]: '{}' }));
for (const f of readdirSync(dist).filter((n) => n.endsWith('.tar.gz'))) assets.set(`v0.2.0/${f}`, readFileSync(join(dist, f)));
publish(NEW, '0.2.0', readFileSync(join(dist, `${NEW}-0.2.0.crate`)));
asked();
let r = await run(program, ['update']);
assert.match(r.out, /Already up to date \(latest is 0\.1\.0\)/);
assert.deepEqual(asked(), [`index.crates.io/te/am/${OLD}`]);
step('teamrouter-rs 0.2.0 alone is published: 0.1.0 does not see it');

publish(OLD, '0.2.0', readFileSync(join(dist, `${OLD}-0.2.0.crate`)));
r = await run(program, ['update']);
assert.equal(r.code, 0, r.out);
assert.match(r.out, /Updated to 0\.2\.0/);
const archive = `${OLD}-0.2.0-${TARGET}.tar.gz`;
assert.deepEqual(asked(), [
  `index.crates.io/te/am/${OLD}`, `index.crates.io/te/am/${OLD}`, `static.crates.io/crates/${OLD}/0.2.0/download`,
  `github.com/tapyard/${OLD}/releases/download/v0.2.0/${archive}`, `github.com/tapyard/${NEW}/releases/download/v0.2.0/${archive}`,
  `release-assets.githubusercontent.com/v0.2.0/${archive}`,
]);
assert.deepEqual(readdirSync(bin).sort(), ['teamclaude', 'teamclaude.previous']);
assert.equal(await versionOf(program), '0.2.0\nteamrouter-rs, a port of TeamClaude 1.1.34\n');
step('`teamclaude update` of 0.1.0 follows the redirects and puts 0.2.0 in its place, under its own name');

const second = install(oldProgram, `${HOME}/second/teamclaude`);
await serving(second, async (_, log) => {
  for (let i = 0; i < 400 && !/Updated to|failed/.test(log()); i++) await sleep(25);
  assert.match(log(), /\[TeamClaude\] Updated to 0\.2\.0/);
}, {});
assert.match(await versionOf(second), /^0\.2\.0\nteamrouter-rs/);
asked();
step('the background update of a 0.1.0 server does the same');

// --- 0.2.0 ------------------------------------------------------------------------------------------------------------------------------------

r = await run(program, ['update']);
assert.match(r.out, /Already up to date \(latest is 0\.2\.0\)/);
assert.deepEqual(asked(), [`index.crates.io/te/am/${NEW}`]);
await serving(program, async (status) => {
  await ask();
  assert.equal(status.server.version, '1.1.34');
  assert.deepEqual(status.server.implementation, { name: NEW, version: '0.2.0' });
  assert.equal(status.accounts[0].name, 'a');
  for (const args of [['status'], ['switch', 'a'], ['env']]) { const c = await run(program, args); assert.equal(c.code, 0, c.out); }
});
assert.deepEqual(kept(), files);
assert.equal(readFileSync(`${config}/teamclaude-ca.pem`, 'utf8'), ca);
assert.equal(JSON.parse(readFileSync(`${config}/teamclaude.json`, 'utf8')).unknownField, 1);
step('0.2.0 asks about teamrouter-rs, and works on the files of 0.1.0 without adding or renaming one');

for (const args of [['service', 'install'], ['alias', '--install']]) { const c = await run(program, args); assert.equal(c.code, 0, c.out); }
assert.ok(existsSync(unit('teamrouter')) && !existsSync(unit('teamclaude')) && existsSync(`${unit('teamclaude')}.old`));
const rc = readFileSync(`${HOME}/.bashrc`, 'utf8');
assert.match(rc, /# teamrouter alias\nalias claude='teamclaude run --'\n/);
assert.ok(!rc.includes('# teamclaude alias'));
step('its `service install` and `alias --install` take the place of those of 0.1.0');

const byCargo = install(join(dirname(program), 'teamclaude'), `${HOME}/.cargo/bin/teamclaude`);
writeFileSync(`${HOME}/.cargo/.crates2.json`, JSON.stringify({ installs: { [`${OLD} 0.2.0 (registry+https://github.com/rust-lang/crates.io-index)`]: { bins: ['teamclaude'] } } }));
r = await run(byCargo, ['update']);
assert.equal(r.code, 0, r.out);
const steps = ['cargo install teamrouter-rs --locked', 'teamrouter service install', 'teamrouter alias --install', 'cargo uninstall teamclaude-rs', `ln -s teamrouter ${byCargo}`];
assert.deepEqual(steps.map((s) => r.out.indexOf(`\n  ${s}`)).filter((at) => at >= 0).sort((a, b) => a - b), steps.map((s) => r.out.indexOf(`\n  ${s}`)), r.out);
await serving(byCargo, async (_, log) => {
  for (let i = 0; i < 400 && !/no more versions/.test(log()); i++) await sleep(25);
  assert.match(log(), /Run `teamclaude update` for the steps/);
  assert.ok(!log().includes('uninstall'), log());
}, {});
step('a copy that Cargo installed prints the steps in their order, and its log says where they are');

// --- a later version ----------------------------------------------------------------------------------------------------------------------------

const later = (await versionOf(laterProgram)).split('\n')[0];
const top = `${NEW}-${later}-${TARGET}`;
const bytes = readFileSync(laterProgram);
const tar = tarGz({ [`${top}/teamrouter`]: bytes });
assets.set(`v${later}/${top}.tar.gz`, tar);
publish(NEW, later, tarGz({ [`${NEW}-${later}/release/binaries.json`]: JSON.stringify({ version: later, binaries: { [TARGET]: { archive: `${top}.tar.gz`, sha256: sha(tar), size: tar.length, programSha256: sha(bytes) } } }) }));
asked();
r = await run(program, ['update']);
assert.equal(r.code, 0, r.out);
assert.ok(asked().every((a) => !a.includes(OLD)));
assert.match(await versionOf(program), new RegExp(`^${later.replaceAll('.', '\\.')}\nteamrouter-rs`));
assert.ok(existsSync(program) && !existsSync(`${bin}/teamrouter`));
step(`0.2.0 updates itself to teamrouter-rs ${later}, still as ${basename(program)}`);

// --- and back --------------------------------------------------------------------------------------------------------------------------------------

await serving(oldProgram, async (status) => {
  await ask();
  assert.equal(status.server.implementation.version, '0.1.0');
  assert.equal(status.accounts[0].name, 'a');
});
assert.deepEqual(kept(), files);
step('0.1.0 starts again on the same files');
assert.deepEqual(provider.escapes, []);
process.exit(0);
