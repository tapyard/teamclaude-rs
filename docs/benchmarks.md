# Memory and latency

Both versions under the same load, measured on 2026-12-25. Each figure is the median of three runs, with the order of the two
versions alternating; the last column is how many times smaller the Rust figure is.

| Memory, MB | Node | Rust | |
|---|---:|---:|---:|
| after start, no load | 87.7 | 11.7 | 7.5× |
| after: short requests, one at a time | 120.8 | 13.0 | 9.3× |
| after: short requests, 32 at once | 182.3 | 16.3 | 11.2× |
| after: SSE streams, 100 at once | 238.4 | 27.4 | 8.7× |
| after: 1 MB body, 16 at once | 271.8 | 27.6 | 9.8× |
| after: 8 MB body, 4 at once | 284.8 | 27.6 | 10.3× |
| after 30 s of rest | 271.7 | 27.7 | 9.8× |
| peak over the whole run | 331.2 | 49.0 | 6.8× |

| Time | Node | Rust | |
|---|---:|---:|---:|
| from start to the first answer, ms | 293 | 10 | 29.2× |
| short requests one at a time: whole answer, p50, ms | 1.67 | 0.94 | 1.8× |
| short requests one at a time: whole answer, p95, ms | 2.89 | 1.13 | 2.6× |
| short requests one at a time: CPU per request, ms | 1.46 | 0.49 | 2.9× |
| short requests, 32 at once: whole answer, p50, ms | 24.27 | 11.96 | 2.0× |
| short requests, 32 at once: whole answer, p95, ms | 40.74 | 14.43 | 2.8× |
| short requests, 32 at once: CPU per request, ms | 0.80 | 0.35 | 2.3× |
| SSE streams, 100 at once: first byte, p50, ms | 72.10 | 4.04 | 17.8× |
| SSE streams, 100 at once: first byte, p95, ms | 267.22 | 68.52 | 3.9× |
| SSE streams, 100 at once: CPU per request, ms | 4.00 | 2.18 | 1.8× |
| 1 MB body, 16 at once: first byte, p50, ms | 39.83 | 7.10 | 5.6× |
| 1 MB body, 16 at once: first byte, p95, ms | 168.69 | 31.48 | 5.4× |
| 1 MB body, 16 at once: CPU per request, ms | 21.83 | 8.10 | 2.7× |
| 8 MB body, 4 at once: first byte, p50, ms | 280.68 | 46.80 | 6.0× |
| 8 MB body, 4 at once: first byte, p95, ms | 798.92 | 183.86 | 4.3× |
| 8 MB body, 4 at once: CPU per request, ms | 155.50 | 46.00 | 3.4× |

The latencies are what the proxy itself adds against a local fake provider. With a real provider, the time of an answer is
dominated by the model, so a user will not see these as speed; memory is what matters on a small server.

## Conditions

- A handheld PC with an 8-thread AMD processor (Steam Deck), Linux. The server under test is pinned to **one** core, as on the
  small server it is meant for; the clients and the fake provider run on the other cores. This is not a measurement on a server:
  its core would be slower, with other services beside it.
- Node 26.8.1 running TeamClaude at commit `6d327ce` (1.1.34). Rust: a static release build made before 0.1.0.
- Six fake accounts, `distributeSessions` and usage history on, the storm ramp (`stormRamp`) off: otherwise what is measured is
  its deliberate pauses, not the speed of the program.
- One run is one life of the server: 2000 short requests one at a time, 10,000 short ones 32 at a time, 1000 streams 100 at a
  time (60 events each, 5 ms apart), 600 requests with a 1 MB body 16 at a time, 40 requests with an 8 MB body 4 at a time, then
  30 s of rest. The bodies resemble Claude Code's requests: a conversation with tool calls and their results.
- Memory is `VmRSS` and `VmHWM` from `/proc/<pid>/status`.

## Repeating it

```bash
cargo build --release --locked --target x86_64-unknown-linux-musl
node bench/run.mjs --runs 3        # about 7 minutes; --quick --runs 1 is a short check of the bench itself
```

This needs `unshare` with user namespaces, `taskset`, and a copy of the original in `tmp/node`
([development.md](development.md#the-original)). Everything runs inside a network namespace that has only loopback. The detailed
numbers are written to `tmp/bench.json`.
