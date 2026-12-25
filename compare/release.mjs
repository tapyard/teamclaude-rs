// A published version of the program, for the scenarios of the updater: the row of the index, the package and the archive, as
// crates.io and GitHub hand them out.

import { createHash } from 'node:crypto';
import { chmodSync, copyFileSync, mkdirSync, readFileSync, rmSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { gzipSync } from 'node:zlib';
import { HOME } from './harness.mjs';

/** The version under test. */
export const OWN = /^version = "(.*)"$/m.exec(readFileSync(new URL('../Cargo.toml', import.meta.url), 'utf8'))[1];
const TARGET = `${process.arch === 'arm64' ? 'aarch64' : 'x86_64'}-unknown-linux-musl`;
const sha = (data) => createHash('sha256').update(data).digest('hex');

/** `{ name: text or bytes }` as a tar.gz of executable files. */
export function tarGz(files) {
  const blocks = Object.entries(files).flatMap(([name, content]) => {
    const file = Buffer.from(content);
    const header = Buffer.alloc(512);
    header.write(name, 0); header.write('0000755\0', 100); header.write('0000000\0', 108); header.write('0000000\0', 116);
    header.write(`${file.length.toString(8).padStart(11, '0')}\0`, 124); header.write('00000000000\0', 136); header.write('        ', 148); header.write('0', 156); header.write('ustar\0' + '00', 257);
    header.write(`${[...header].reduce((x, y) => x + y, 0).toString(8).padStart(6, '0')}\0 `, 148);
    return [header, file, Buffer.alloc((512 - (file.length % 512)) % 512)];
  });
  return gzipSync(Buffer.concat([...blocks, Buffer.alloc(1024)]));
}

/** Both registries have `version`: npm for the sample, crates.io and GitHub for the port. The new program prints its version. */
export function publish(p, version) {
  const program = `#!/bin/sh\necho ${version}\n`;
  const top = `teamrouter-rs-${version}-${TARGET}`;
  const archive = tarGz({ [`${top}/teamrouter`]: program });
  const binaries = { version, binaries: { [TARGET]: { archive: `${top}.tar.gz`, sha256: sha(archive), size: archive.length, programSha256: sha(program) } } };
  const pkg = tarGz({ [`teamrouter-rs-${version}/release/binaries.json`]: JSON.stringify(binaries) });
  p.on({ host: 'registry.npmjs.org' }, { json: { 'dist-tags': { latest: version } } });
  p.on({ host: 'index.crates.io' }, { body: `${JSON.stringify({ name: 'teamrouter-rs', vers: version, deps: [], cksum: sha(pkg), features: {}, yanked: false })}\n` });
  p.on({ host: 'static.crates.io' }, { body: pkg });
  p.on({ host: 'github.com' }, { status: 302, headers: { location: `https://release-assets.githubusercontent.com/${top}.tar.gz?sig=x` } });
  p.on({ host: 'release-assets.githubusercontent.com' }, { body: archive });
}

/** Neither can be asked. */
export function unreachable(p) {
  for (const host of ['registry.npmjs.org', 'index.crates.io']) p.on({ host }, { status: 500, body: 'x' });
}

/**
 * A copy of the program where somebody put it: the one under test lies in a build tree, which an update leaves alone. The sample
 * decides by the directory of its package and is run as it is.
 */
export function placed(t, mode = 0o755) {
  if (t.side.cmd.length > 1) return t.side.cmd;
  const program = join(dirname(HOME), 'opt/bin/teamrouter');
  const dir = dirname(program);
  mkdirSync(dir, { recursive: true });
  chmodSync(dir, 0o755);
  rmSync(program, { force: true });
  copyFileSync(t.side.cmd[0], program);
  chmodSync(program, 0o755);
  chmodSync(dir, mode);
  return [program];
}
