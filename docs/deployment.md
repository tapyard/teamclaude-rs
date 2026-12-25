# Git deployment

TeamRouter can run from a persistent Git deployment. Each deployed branch, tag,
or commit becomes an immutable release; the service and the `teamclaude`
terminal command both run the selected release.

The deployment command is part of the normal `teamrouter` binary. There is no
separate deployment tool.

**On the server the names stay as they were before 0.2.0:** the directory
`/opt/teamclaude`, the unit `teamclaude.service`, and the command `teamclaude`,
for new deployments too. They are the interface to the Node version, which has to
be able to take over a deployment. So below, `teamrouter` is the program you
bring, and `teamclaude` is the command the deployment puts on the server; both
are the same program.

A release holds either a prebuilt binary, `bin/teamclaude`, or the source tree
of the Node version (`src/index.js`). Both the service and the command start
whichever the selected release has, so a deployment made by the Node version can
be taken over, and rolled back to.

## Quick start

Get a `teamrouter` binary (a [prebuilt one](../README.md#prebuilt-binary), or
a build of your own), put it on `PATH`, and create a usable account
configuration:

```bash
teamrouter login                 # or: teamrouter import
TEAMROUTER_DEPLOY_BINARY="$(command -v teamrouter)" \
  teamrouter deploy install https://github.com/tapyard/teamrouter-rs.git --ref main
```

`deploy install` checks the existing config, Git, the remote URL, and the
requested ref before writing the deployment. It then clones or adopts the
repository, creates a detached candidate release, gives it its binary, checks
that binary, installs a boot-persistent service, checks service and application
health, and finally hands the `teamclaude` command to the Git deployment.

### Where a release gets its binary

A server too small to compile gets a prebuilt one. In order:

1. the file named by `TEAMROUTER_DEPLOY_BINARY`;
2. else `bin/teamclaude` as the ref itself ships it;
3. else whatever the command in `TEAMROUTER_DEPLOY_BUILD` leaves at
   `bin/teamclaude`. It runs with `sh -c` in the release directory, without
   `NODE_OPTIONS` or any `TEAMROUTER_*`/`TEAMCLAUDE_*` variable, for at most two
   hours.

A release of the Rust sources that has no binary after that is refused before
anything is activated. A release of the Node sources needs none, and
`TEAMROUTER_DEPLOY_BINARY` is ignored for it with a warning. Both variables are
read by every command that makes a release (`install` and `ref`).

### A server without access to the repository

`deploy install` also takes the absolute path of a repository on the server; the
deployment records it as a `file://` URL, which the Node version reads too. The
repository has to stay there, since every `deploy ref` fetches from it, and to
belong to root. It needs no binary in it: that comes with
`TEAMROUTER_DEPLOY_BINARY`.

A Git bundle is one file to copy, but git cannot use one as a lasting remote, so
make a repository of it:

```bash
# where the sources are
git bundle create teamrouter-rs.bundle main
scp teamrouter-rs.bundle teamrouter SERVER:/root/

# on the server
git clone --mirror /root/teamrouter-rs.bundle /srv/teamrouter-rs.git
TEAMROUTER_DEPLOY_BINARY=/root/teamrouter \
  /root/teamrouter deploy install /srv/teamrouter-rs.git --ref main

# an update: a new bundle and a new binary
git -C /srv/teamrouter-rs.git fetch --prune /root/teamrouter-rs.bundle '+refs/*:refs/*'
TEAMROUTER_DEPLOY_BINARY=/root/teamrouter teamclaude deploy ref main
```

A global npm installation of the Node version, when there is one, is looked up
with `npm root -g`, replaced by the deployment, and recorded so that uninstall
can restore it. It is removed only after the Git launcher passes a smoke test.
If npm cleanup fails, the healthy Git deployment remains active and the command
reports this recovery step:

```bash
npm uninstall -g @karpeleslab/teamclaude
```

## Daily operations

```bash
teamclaude deploy status
teamclaude deploy ref feature/name
teamclaude deploy restart
teamclaude deploy logs
teamclaude deploy logs --lines 250 --no-follow
teamclaude deploy rollback
teamclaude deploy uninstall
```

`teamclaude deploy status --json` emits only JSON and is suitable for scripts.
`teamclaude status` is a different command: it queries the running proxy and its
accounts, while `teamclaude deploy status` describes Git releases, the service,
launcher, the recorded Node executable, and deployment metadata.

`deploy logs` follows logs by default. Use `--no-follow` for finite output.
Interactive commands (following logs, uninstall's npm steps) have no time limit;
Git commands get 120 seconds.
`deploy rollback` swaps `current` and `previous`, so running it twice toggles
back to the original release.

## Selecting a ref

Deploy a remote branch, tag, or commit:

```bash
teamclaude deploy ref main
teamclaude deploy ref v1.2.0
teamclaude deploy ref 0123456789abcdef
```

The resolver checks a remote branch first, then a tag, then an explicit commit.
A local development branch must be pushed to the deployment repository before
the server can resolve it.

Every candidate is fetched into the persistent repository and checked out as a
detached worktree, and gets its binary as described above. TeamRouter checks it
before changing `current`: a binary release runs `bin/teamclaude version`, a
Node release runs its full Node test suite. After the atomic switch it restarts
the service and verifies both the service manager and a live
`/teamrouter/status` answer from the port and key in the unit's config: HTTP 2xx
with the expected status payload. On Linux the payload's `server.pid` must also
equal a fresh, nonzero systemd `MainPID` that differs from the one recorded
before the restart; an unreadable identity is reported as an unknown state
rather than a rollback. On Linux the process behind that pid must be the selected release as well: its binary, or Node with the release's entry point. An answer from any other program fails the deploy and is rolled back, and the error names what runs. A failed check never activates the candidate. A failed
restart or health check restores the exact previous `current`/`previous` pair,
restarts it, and verifies the restored application.

From the change of the links to the end of the check or of the rollback the command does not react to a hang-up, Ctrl-C or SIGTERM: a dropped SSH session cannot leave an unchecked release selected. That takes a few minutes at most. Before that point, and so during the candidate check, it can be interrupted.


A failed `deploy install` is undone in this order: the candidate is stopped, even
one that is up and only does not answer; the links go back; then the unit, and
whether it starts at boot; the old service is started and its health checked. A
`teamclaude` command that was replaced is put back too. A service that was not running before the command
is left stopped, by every command, and its health is not asked for.

The exception is an unknown systemd state. If a stop or restart cannot establish
a final state within the 60-second follow-up, the deploy fails **without**
rolling the links back: the original job may still complete, and changing the
links under it would make that worse. The same can happen to the stop or restart
of a rollback; the error then says which release the links select. It names the service and the manual
steps: run `systemctl status teamclaude`, then either `systemctl restart
teamclaude` or the relink-and-restart recovery below.

If a candidate scope cannot be verified stopped, the deploy fails **before**
activation even when the check passed, and keeps the temporary home for
inspection; its path is in the error.

The check runs beside the live proxy, so it is isolated from it. Its environment
is built rather than inherited: `PATH`, `LANG`, `LC_ALL`, and a fresh private
home (`HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`,
`XDG_CACHE_HOME`, `TMPDIR`) created exclusively under
`/var/tmp/teamclaude-candidate-<id>` with mode `0700` on Linux. The directory is
removed after the run, including on failure. `NODE_OPTIONS` and every
`TEAMROUTER_*`/`TEAMCLAUDE_*` variable are not passed. When a Node candidate
contains `test-helpers/isolate-env.js`, it is loaded with `--import`.

On a root Linux host with a running or degraded systemd, the check runs in a
transient `teamclaude-candidate-<id>.scope` capped by `MemoryMax=300M`,
`MemorySwapMax=512M`, and `CPUWeight=20`, with `oom_score_adj=500` and
`nice 19`. A timeout fails the deploy and kills the whole scope, waiting up to
15 seconds for it to become inactive before the home is removed; the managed
scope is torn down after every candidate run, including a nonzero exit and a
runner that throws, so workers left by an early runner exit do not survive. The
kill is retried while the scope still exists, and a missing or already collected
scope counts as stopped. If cleanup cannot be verified, the home is kept and the
deploy stops before activation. The caps were set for the Node test suite.
Another host can override them for one deploy with
`TEAMROUTER_DEPLOY_TEST_MEMORY_MAX` / `TEAMROUTER_DEPLOY_TEST_SWAP_MAX`; the
value must be digits with an optional `K`, `M`, or `G` suffix, an invalid value
or a zero memory cap is ignored with a warning, and zero is still valid for
swap. Without systemd the same command runs under `choom` and `nice`, or under
`nice` alone on macOS; the deploy prints which path it used. That fallback has
no process group, so a timeout or an early runner exit stops only the direct
process and cannot reap descendants; use a systemd host for full containment. A
check that fails inside the cap is a deploy failure, never retried.

The candidate worktree is retained when deployment fails, making it available
for diagnosis.

## Linux layout and startup

Linux deployment is system-wide and must be installed or mutated as root. It
uses:

```text
/opt/teamclaude/
├── repo/                    # persistent Git repository
├── releases/                # detached immutable worktrees
├── current -> releases/...  # active release
├── previous -> releases/... # prior release
├── backups/                 # validated displaced service definition
├── bin/teamclaude-run       # what the unit starts
└── deployment.json          # private deployment metadata

/etc/systemd/system/teamclaude.service
/usr/local/bin/teamclaude
```

The systemd unit is enabled under `multi-user.target`, uses `Restart=always`,
and starts the last selected `current` release after a reboot. Its `ExecStart` is
`<root>/bin/teamclaude-run <node> <root>/current/src/index.js server --headless`:
the script runs `current/bin/teamclaude` when there is one, and Node otherwise.
The unit records an absolute Node path (`/usr/bin/node` on a host without Node);
Node 20 or later is needed only to run a Node release. Paths in the unit are
quoted or escaped as each directive wants it, and a config path with control
characters is refused. It sets `TimeoutStopSec=75`, matching the
application's drain plus token barrier and final flush. The deploy command waits
up to 120 seconds for a stop or restart; if that call times out it follows the
systemd job to its final state before deciding whether to roll back, rather than
racing the still-pending restart. If the state still cannot be established, the
deploy fails without rolling back, as described above.

`TimeoutStopSec=75` belongs to the Git deployment's unit only; `teamrouter
service install` does not write it. Deploying a new release does not rewrite an
already installed unit, so an existing install needs a drop-in
(`systemctl edit teamclaude`) or a rerun of `teamclaude deploy install` to pick
up this and future unit settings.

Useful checks are:

```bash
systemctl is-enabled teamclaude.service
systemctl is-active teamclaude.service
systemctl show teamclaude.service -p ExecStart -p WorkingDirectory
teamclaude deploy status
```

## macOS layout and startup

macOS deployment is per-user and does not require root. Only the Linux x86_64
build of this program is tested. It uses:

```text
$HOME/Library/Application Support/TeamClaude/deploy/
├── repo/
├── releases/
├── current -> releases/...
├── previous -> releases/...
├── backups/
└── deployment.json

$HOME/Library/LaunchAgents/com.karpeleslab.teamclaude.plist
$HOME/Library/Logs/teamclaude.log
```

The LaunchAgent has `RunAtLoad` and `KeepAlive`, so the last selected release
starts at login and restarts after an unexpected exit.

The installer places the stable launcher in the first writable stable PATH
directory among `/usr/local/bin`, `/opt/homebrew/bin`, and `$HOME/.local/bin`.
It deliberately avoids version-specific NVM, asdf, Volta, and Homebrew Cellar
directories. If none is available, the launcher is stored in the deployment's
`bin` directory and the installer prints this exact zsh setup:

```zsh
path=("$HOME/Library/Application Support/TeamClaude/deploy/bin" $path)
export PATH
```

## Configuration and data preservation

The account config and runtime state remain outside the removable deployment
root. The normal defaults are:

```text
Linux: $HOME/.config/teamrouter.json, or an existing teamclaude.json
       $HOME/.config/teamrouter.state.json, named after the config

macOS: the same
```

`TEAMROUTER_CONFIG` and `XDG_CONFIG_HOME` continue to select custom locations.
Installation is refused if the config is inside the deployment root, because
that root can be removed by uninstall.

The files are the ones the Node version uses, so either version reads what the
other wrote.

Deploy, rollback, and uninstall never purge the TeamRouter config or state.
They also do not create, edit, reload, or remove nginx configuration. Retained
service logs outside the deployment root are preserved. Version 1 intentionally
has no config-purge option.

## Uninstall

Interactive and scripted forms are:

```bash
teamclaude deploy uninstall
teamclaude deploy uninstall --yes
teamclaude deploy uninstall --yes --restore-npm
teamclaude deploy uninstall --yes --no-restore-npm
```

Without flags, TeamRouter asks:

```text
Remove the Git deployment, service, releases, and launcher? [y/N]
Restore @karpeleslab/teamclaude as a global npm package? [Y/n]
```

`--yes` answers only the first question. `--restore-npm` and
`--no-restore-npm` answer only the second. A non-interactive invocation must
provide `--yes` and exactly one npm choice.

When npm restoration is selected, TeamRouter resolves the predicted global
command path, installs and verifies npm before stopping the healthy Git
service, and only then removes deployment-owned resources. A deployment that
started from a global npm package restores its exact recorded version. An
adopted or source-based deployment, which has no trustworthy former version,
restores `@karpeleslab/teamclaude@latest`; it never silently substitutes latest
for a recorded exact version.

The displaced service is restored only when its validated backup is npm-backed
and outside the Git deployment root. A legacy service that refers to
`/opt/teamclaude` is not restored because removing that root would make it
invalid.

Every destructive step checks owner markers, regular-file identity, safe
release links, backup hashes, and the exact platform root. An unmarked operator
launcher or service is preserved or causes a preflight refusal. If teardown
fails before its commit boundary, TeamRouter restores the Git service and
launcher, restarts the unchanged release, and checks its health. If root removal
fails after npm and the prior service have been restored, uninstall reports
partial success and lists the remaining path instead of undoing the healthy
replacement.

With `--no-restore-npm`, the global package and prior service are not restored.
The `teamclaude` command is intentionally removed together with the Git
deployment. Config, state, nginx, and retained logs are still preserved.

## Migrating from the Node version

A deployment made by the Node version, or an existing `/opt/teamclaude`
repository with `releases`, `current`, `previous` and a system service, can be
adopted in place. Run once, from a `teamrouter` binary:

```bash
TEAMROUTER_DEPLOY_BINARY=/path/to/teamrouter \
  teamrouter deploy install https://github.com/tapyard/teamrouter-rs.git --ref <ref>
```

That is enough where the Rust sources are a branch of the repository the
deployment already uses. From another repository, which is the usual case, the
command needs leave to change the remote:

```bash
TEAMROUTER_DEPLOY_BINARY=/path/to/teamrouter \
  teamrouter deploy install https://github.com/tapyard/teamrouter-rs.git --ref main --switch-remote
```

Without `--switch-remote` it refuses and changes nothing. With it, the branches
and tags of the other repository are fetched beside the ones in use, and its
release is made, checked, started and checked for health; only then does the
repository change its `origin` and `deployment.json` its `remoteUrl`. A failure at
any step puts the old remote, refs, links, unit and command back. The releases
stay, `previous` is the Node release, and `rollback` works in both directions. A
process killed between the last two steps leaves a deployment whose commands
refuse the remote: repeat the same command. Afterwards `deploy ref` resolves
branches and tags of the new repository, and commits of the old one as long as a
release holds them. The same flag with the old address leads back. For a server
which cannot reach the repository see
[above](#a-server-without-access-to-the-repository).

The installer verifies that the existing repository has the given origin, or
changes it as said, and that every selection link resolves to a direct child of
`releases`. It checks
the candidate, replaces the service and launcher with owner-marked definitions,
and writes deployment metadata. It does not reclone the repository or remove a
release. Config, nginx, `current`, `previous`, and releases are not migrated or
rewritten merely to adopt the layout.

Until that has been done, `deploy ref` and `deploy rollback` onto a binary
release are refused: a unit written by the Node version starts
`current/src/index.js` itself and cannot start a binary.

Going back to the Node version is `teamclaude deploy rollback`, which starts the
previous release with Node; a second rollback returns. Do not use the Node
version's own `deploy` commands while rolled back: its `deploy ref` cannot
prepare a binary release, and its `deploy install` rewrites the unit without
`teamclaude-run`.

Exercise `teamclaude deploy ref`, verify application health, and reboot the
server before retiring any earlier helper.

## Reverse proxy

Reverse-proxy management is intentionally outside the deploy command. A typical
nginx upstream remains:

```nginx
location / {
    proxy_pass http://127.0.0.1:3456;
}
```

Keep TeamRouter on loopback when nginx is the only public entry point. An HTTP
`401 Unauthorized` from the public endpoint can be the expected nginx-auth
response; use `teamclaude deploy status` and `teamclaude status` locally to
distinguish proxy authentication from application health.

Claude Code sends bodies of many megabytes. nginx refuses one above 1 MB unless
`client_max_body_size` says otherwise (`64m` is the proxy's own default limit),
and gives up when the proxy takes no bytes of a body for `proxy_send_timeout`,
60 seconds by default. A body that waits for its turn
(`proxy.maxBodyBytes` in [configuration.md](configuration.md)) waits at most 45
seconds, so the default is enough. The first byte of an answer can take longer
than the 60 seconds of `proxy_read_timeout`; raise that one.

## Troubleshooting

### A drop-in that starts something else

A drop-in of the unit (`systemctl edit teamclaude`) may set limits, variables or a
working directory. One that sets `ExecStart` makes the service start its own
program whatever release is selected. `deploy install`, `ref`, `rollback` and
`restart` then refuse before they change anything and name the file, and
`deploy status` says what runs and what a restart would start. To hand the
service back to the deployment:

```bash
rm /etc/systemd/system/teamclaude.service.d/<file>.conf   # or remove its ExecStart lines
systemctl daemon-reload
teamclaude deploy install …                                # the command that was refused
```

The program started by hand goes on running until that command stops it. If the
command fails, it brings back the release the links select, not that program:
keep the file elsewhere until the new release is in use. `systemctl restart
teamclaude` in place of the last line starts the release that is selected now.

`deploy uninstall` works under such a drop-in. It leaves the file where it is and
says so; systemd ignores it until a service of the same name exists again.

Inspect recent logs without following:

```bash
teamclaude deploy logs --lines 100 --no-follow
```

### Recovering from an unknown systemd state

A deploy that reports `state unknown` did not finish, and did not roll the links
back unless it says so: the original systemd job may still complete. A failed
`deploy install` also names the file where the replaced unit is kept; copy it back
to `/etc/systemd/system/teamclaude.service` and run `systemctl daemon-reload`
before starting the earlier release. The links may already select the attempted
release, depending on how far the deploy got, so check them first:

```bash
readlink /opt/teamclaude/current /opt/teamclaude/previous
```

Before relinking or starting anything, confirm the unit has stopped:

```bash
systemctl stop teamclaude
systemctl show -p ActiveState,Job teamclaude
```

Repeat the `show` until `ActiveState=inactive` and `Job=` is empty. Only then
either restart the release currently linked:

```bash
systemctl start teamclaude
```

or relink the known-good releases by hand and start them:

```bash
ln -sfn "$CUR0"  /opt/teamclaude/current.restore  && mv -Tf /opt/teamclaude/current.restore  /opt/teamclaude/current
ln -sfn "$PREV0" /opt/teamclaude/previous.restore && mv -Tf /opt/teamclaude/previous.restore /opt/teamclaude/previous
systemctl start teamclaude
```

`$CUR0` and `$PREV0` are the release paths recorded before the deploy; verify
with `readlink /proc/$(systemctl show -p MainPID --value teamclaude)/cwd` and
`teamclaude status` afterwards.

Inspect available refs directly when resolution fails:

```bash
git -C /opt/teamclaude/repo fetch --prune --tags origin
git -C /opt/teamclaude/repo branch -r
git -C /opt/teamclaude/repo tag --list
```

If the candidate check fails, the error names the retained release directory.
Run the same check there:

```bash
cd /opt/teamclaude/releases/<candidate-release>
bin/teamclaude version                                  # a binary release
<absolute-node> --test --test-timeout=120000            # a Node release
```

## Updating

A Git deployment never updates itself: `teamclaude update` says so, and the background update does nothing. Deploy the
new release instead, by its tag:

```bash
TEAMROUTER_DEPLOY_BINARY=/path/to/new/teamrouter teamclaude deploy ref v0.2.0
```

How the other kinds of installation update is in [usage](usage.md#updating).
