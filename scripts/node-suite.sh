#!/usr/bin/env bash
# The sample's own tests which run the whole program, with the Rust binary in the place of src/index.js.
#
#   scripts/node-suite.sh [binary] [test file…]      default: target/release/teamrouter, all such files
#
# In a copy of the sample (tmp/node-rust) src/index.js becomes three lines that execve the binary, so that the pid the
# tests check stays the same. Cases that patch the Node process from inside (`--import`) cannot apply and are expected
# to fail; scripts/node-suite.expected lists them with the reason, and only other failures make the script fail.
set -euo pipefail
cd "$(dirname "$0")/.."
main=$(dirname "$(cd "$(git rev-parse --git-common-dir)" && pwd)")
binary=$(realpath "${1:-target/release/teamrouter}"); shift || true
copy=$PWD/tmp/node-rust
rm -rf "$copy" && mkdir -p tmp && cp -r "$main/tmp/node" "$copy"
cat > "$copy/src/index.js" <<'JS'
#!/usr/bin/env node
process.emitWarning = () => {};
process.execve(process.env.TC_RUST_BIN, ["teamrouter", ...process.argv.slice(2)], process.env);
JS
cd "$copy"
# The port has been called TeamRouter since 0.2.0. What the tests expect it to say is read under that name: by the rule of the
# comparison (`renamedText` in compare/normalize.mjs) and, for a source file, the same in front of a quote or in a regular expression.
# The sample's own modules, which some of these tests also call directly, get the same words. Variables, files and units keep the
# sample's names, since the program has to know them; the routes too, which its own commands call by the old name.
node --input-type=module - "$OLDPWD/compare/normalize.mjs" <<'JS'
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
const { renamedText } = await import(process.argv[2]);
// `aliasLine('bash', 'teamclaude')` is the sample's own function, given its name.
const line = (l) => l.includes('aliasLine(') ? l : renamedText(l.replaceAll('TEAMCLAUDE_', '\0')).replaceAll('\0', 'TEAMCLAUDE_')
  .replace(/(?<=['"`]|[\s(]\/\^?)teamclaude(?= [a-z<])/g, 'teamrouter')
  .replace(/(?<=`)teamclaude\(\) \{/g, 'teamrouter() {');
for (const dir of ['src', 'test', 'test-helpers']) for (const f of readdirSync(dir, { recursive: true }).filter((n) => n.endsWith('.js'))) {
  writeFileSync(`${dir}/${f}`, readFileSync(`${dir}/${f}`, 'utf8').split('\n').map(line).join('\n'));
}
JS
if [ $# -gt 0 ]; then files=("$@"); else
  mapfile -t files < <(grep -lE "spawn|execFile" test/*.js | xargs grep -lE "src/index\.js|spawnServer|spawn-server")
fi
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
# In a namespace that has only a loopback interface (compare/ns.sh): the stubs of the provider's token endpoint live inside
# the Node process, so without them the binary would take fake credentials to the real host.
unshare --user --map-root-user --mount --net --pid --fork --kill-child sh "$OLDPWD/compare/ns.sh" "$(id -u)" "$(id -g)" "$HOME" \
  sh -c 'cd "$1" && shift && exec "$@"' _ "$copy" \
  env -i PATH="$PATH" HOME="$home" XDG_CONFIG_HOME="$home/.config" LANG=C.UTF-8 TC_RUST_BIN="$binary" \
  node --test --import ./test-helpers/isolate-env.js --test-timeout=60000 --test-force-exit --test-reporter=tap "${files[@]}" \
  > ../node-suite.tap 2>&1 || true
node - "$OLDPWD" <<'JS'
const fs = require('fs');
const root = process.argv[2];
const text = fs.readFileSync('../node-suite.tap', 'utf8');
const expected = new Map(fs.existsSync(root + '/scripts/node-suite.expected')
  ? fs.readFileSync(root + '/scripts/node-suite.expected', 'utf8').split('\n').filter(l => l && !l.startsWith('#')).map(l => l.split('\t')) : []);
const count = name => +(text.match(new RegExp(`^# ${name} (\\d+)`, 'm'))?.[1] ?? 0);
const failed = [...text.matchAll(/^not ok \d+ - (.*?)(?: # .*)?$/gm)].map(m => m[1]).filter(t => !/ # (SKIP|TODO)/.test(t));
const unexpected = failed.filter(t => !expected.has(t));
for (const t of failed) console.log(expected.has(t) ? `expected: ${t} — ${expected.get(t)}` : `FAILED: ${t}`);
for (const t of expected.keys()) if (!failed.includes(t) && text.includes(` - ${t}\n`)) console.log(`passes now, drop it from the list: ${t}`);
console.log(`tests ${count('tests')}, pass ${count('pass')}, expected failures ${failed.length - unexpected.length}, failures ${unexpected.length}`);
process.exit(unexpected.length || !count('tests') ? 1 : 0);
JS
