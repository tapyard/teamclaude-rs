# AccountManager decisions: Node and Rust

The choice of account has to match the original. Here it is checked from recordings: the original's `AccountManager` performs
one operation after another, and for each it is recorded what it returned, what it printed and what it changed in the state.
Rust repeats the same operations and compares all of it. Node makes the recordings, the unit tests
`src/account_manager/tests/decisions*` replay them.

```sh
compare/decisions/run.sh 1 6000                 # random pools, by seed
node compare/decisions/trace.mjs --seeds 1-60 --out tests/fixtures/decisions.jsonl.gz   # the ones cargo test runs
node compare/decisions/pack.mjs                 # record the original's tests again: tests/fixtures/sample-cases.jsonl.gz
node compare/decisions/tables.mjs               # the transition and rule tables: tests/fixtures/routing-tables.json
```

The original is `tmp/node` or the directory in `TC_SAMPLE` (see [docs/development.md](../../docs/development.md#the-original)).
Its files are not changed: `record.mjs` wraps them on load.

- `generate.mjs`: random pools and events (headers, quota probe, 429s and refusals, sessions, admission (`admit`) with
  `stormRamp`, steps of the clock to the nearest reset, switches, routes and pins, cordon, distribution modes, reloading
  settings, removing accounts, restarting with state).
- `ops.mjs`: how an operation is performed in the original; `Replay::apply` in `decisions.rs` is the same in Rust.
- `state.mjs`: the manager's state as one table; `decisions/state.rs` builds the same. Credentials and `armedAt` are not in it.
- `record.mjs`, `record-all.mjs`: record what the original's own tests do with the manager (calls with arguments and results,
  and everything a test wrote into fields by hand). `decisions/sample.rs` lists the cases by file and line.

A case from `sample.rs` counts as ported: the inputs are the same, and more is compared than the test itself checks. Cases where
a test replaces a method of the manager, or waits for the network or a token refresh, are not recorded; they are ported by hand.

On a difference, the message names the seed, the number of the operation, the operation itself and the first thing that differs:

```
seed 3296, operation 139 {"op":"status","detail":true}
  out.accounts[1].status:
    node "throttled"
    rust "active"
```
