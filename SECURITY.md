# Security policy

## Reporting a vulnerability

Please do not open a public issue. Use GitHub's
[private vulnerability reporting](https://github.com/tapyard/teamrouter-rs/security/advisories/new): the **Security** tab of the
repository, then **Report a vulnerability**. Include enough to reproduce the problem: the version (`teamrouter version`), the steps
and the impact.

Never include tokens, API keys, account identifiers or an unredacted config file in a report or a log excerpt.

**Problems of the original.** This is a Rust port of [TeamClaude](https://github.com/KarpelesLab/teamclaude). If the original Node
program has the same problem, report it to its maintainers too, privately, as their
[security policy](https://github.com/KarpelesLab/teamclaude/blob/master/SECURITY.md) describes. Their channel is for their program,
not for this port.

## Supported versions

Only the latest release gets fixes. It is the newest version of `teamrouter-rs` on crates.io that is not yanked, and the matching
GitHub release.

## Getting the genuine program

This port is published in two places only:

- the crate [`teamrouter-rs`](https://crates.io/crates/teamrouter-rs) on crates.io, up to 0.2.0 also as
  [`teamclaude-rs`](https://crates.io/crates/teamclaude-rs);
- the repository [github.com/tapyard/teamrouter-rs](https://github.com/tapyard/teamrouter-rs), its releases included.

There is no npm package, no container image in a registry and no other download site for this port. Treat a `teamrouter-rs` binary,
archive or image found anywhere else as not being this project.

The original's security policy warns that TeamClaude (the Node program) is never distributed as a downloadable binary archive, and
that malicious copies of it keep its history and bundle malware. That warning is about the original, and it stands. This port does
publish prebuilt binaries, only as assets of the releases of the repository above.

### Checking a download

The SHA-256 of every prebuilt binary is written into the crate before the crate is published, in `release/binaries.json`, and
crates.io records the SHA-256 of the crate itself. So the crate vouches for the binary. `teamrouter update` checks every binary it
installs against it, also one that `cargo binstall` fetched for it. A first installation is not checked for you: neither
`cargo binstall` nor a download by hand looks at these checksums. To check by hand, see
[Prebuilt binary](README.md#prebuilt-binary).

The archives of a release also carry GitHub's build provenance attestation, which says which workflow of this repository built
them. With the GitHub CLI: `gh attestation verify <archive> --repo tapyard/teamrouter-rs`.

## What the program holds

The config (`teamrouter.json`, or `teamclaude.json` from before 0.2.0) and the files beside it contain account tokens and API keys, and the request logs (`--log-to`) contain
conversations. The program creates them readable by their owner only; keep them so, and keep them out of backups that others can
read.

The proxy binds to `127.0.0.1` unless told otherwise (the container image binds to every interface inside the container). Anything
else that can reach it must present `proxy.apiKey` or a client key. So set a strong key and publish the port only where it is
needed. Behind a reverse proxy on the same machine, set `proxy.trustLoopback` to `false`
([configuration](docs/configuration.md#fields)).

The MITM mode creates its own certificate authority beside the config. It is trusted only by the processes that are told to trust
it (`teamrouter run` does that through `NODE_EXTRA_CA_CERTS`); it is never added to the system's trust store.
