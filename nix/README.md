# Nix packaging and modules

This directory contains the Nix package, NixOS module, and Home Manager module
for TeamRouter.

## Flake outputs

For each supported system, `flake.nix` exports:

- `packages.${system}.teamrouter`
- `packages.${system}.default`
- `apps.${system}.teamrouter`
- `apps.${system}.default`

It also exports:

- `nixosModules.teamrouter`
- `nixosModules.default`
- `homeManagerModules.teamrouter`
- `homeManagerModules.default`
- `checks.${system}.package` (the package build)
- `checks.${system}.nixos-module` (NixOS VM test; Linux only)

Supported package systems are:

- `x86_64-linux`
- `aarch64-linux`
- `aarch64-darwin`

`x86_64-darwin` is exported only when the `nixpkgs` input is older than 26.11,
which dropped Intel macs:

```nix
inputs.teamrouter.inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";
```

`scripts/check-nix.sh` checks all of this with Nix in a podman container: it
builds and runs the package and runs the NixOS VM test on x86_64 Linux, and
evaluates both modules. The other systems' packages are only evaluated, never
built.

## Package

`package.nix` builds the Rust program with `rustPlatform.buildRustPackage`.

- `version`, `description` and `homepage` come from `Cargo.toml`.
- `src` is `Cargo.toml`, `Cargo.lock`, `src/`, `LICENSE`, `README.md` and
  `config.example.json`.
- Crates are vendored from `Cargo.lock` (`cargoLock.lockFile`), so there is no
  vendor hash to update. The C parts (ring, SQLite) use the build's compiler.
- The tests are not run here (`doCheck = false`): they need the rest of the
  checkout, git and a shell. Run `cargo test` in a checkout.
- `LICENSE`, `README.md` and `config.example.json` go to `$out/share/teamrouter`.
- The wrapper sets `TEAMROUTER_DISABLE_AUTOUPDATE=1` by default, so a Nix
  package never attempts a self-update.

Build the package from this repository:

```sh
nix build --no-update-lock-file .#teamrouter
```

Run the packaged CLI:

```sh
nix run --no-update-lock-file .#teamrouter -- help
```

Run a server manually:

```sh
nix run --no-update-lock-file .#teamrouter -- server --headless
```

## NixOS module

Import the module and enable `services.teamrouter`:

```nix
{
  inputs.teamrouter.url = "github:tapyard/teamrouter-rs";

  outputs =
    { nixpkgs, teamrouter, ... }:
    {
      nixosConfigurations.host = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          teamrouter.nixosModules.default
          ({ config, ... }: {
            services.teamrouter = {
              enable = true;
              host = "0.0.0.0";
              port = 3456;
              openFirewall = true;
              configSource = config.sops.secrets.teamrouter-config.path;
            };

            sops.secrets.teamrouter-config = {
              owner = "teamrouter";
              group = "teamrouter";
              mode = "0400";
            };
          })
        ];
      };
    };
}
```

The NixOS module creates `teamrouter.service`, a `teamrouter` system user/group
by default, a private `/var/lib/teamrouter` state directory, and optionally
installs the CLI into `environment.systemPackages`.

Important options:

- `services.teamrouter.package`: package to run.
- `services.teamrouter.installPackage`: install the CLI system-wide.
- `services.teamrouter.configFile`: mutable TeamRouter config path. Defaults to
  `/var/lib/teamrouter/teamrouter.json`.
- `services.teamrouter.configSource`: optional seed config copied only when
  `configFile` does not already exist.
- `services.teamrouter.host`: optional `TEAMROUTER_HOST` override. Use
  `0.0.0.0` for LAN access.
- `services.teamrouter.port`: port used for firewall opening. TeamRouter reads
  the actual listen port from its config file.
- `services.teamrouter.openFirewall`: open `port` in the NixOS firewall.
- `services.teamrouter.logDirectory`: optional `--log-to` directory.
- `services.teamrouter.environment`: extra service environment.
- `services.teamrouter.serviceConfig`: extra systemd settings.

The module creates the directory of `configFile` only when it is missing. A
custom directory which already exists has to be writable by `user`.

The module runs `teamrouter server --headless`. The config file must remain
mutable because TeamRouter persists refreshed OAuth tokens, account changes,
routes, quota settings, and runtime state next to the config.

## Home Manager module

Import the Home Manager module when you want TeamRouter as a user service:

```nix
{ config, inputs, ... }:

{
  imports = [
    inputs.teamrouter.homeManagerModules.default
  ];

  services.teamrouter = {
    enable = true;
    configSource = config.sops.secrets.teamrouter-config.path;
  };

  sops.secrets.teamrouter-config = {
    mode = "0400";
  };
}
```

The Home Manager module creates `systemd.user.services.teamrouter`, optionally
adds the CLI to `home.packages`, and defaults the mutable config path to
`${XDG_CONFIG_HOME}/teamrouter.json`.

Important options:

- `services.teamrouter.package`: package to run.
- `services.teamrouter.installPackage`: install the CLI in `home.packages`.
- `services.teamrouter.configFile`: mutable TeamRouter config path.
- `services.teamrouter.configSource`: optional user-readable seed config copied
  only when `configFile` does not already exist.
- `services.teamrouter.stateDirectory`: user service working directory. Defaults
  to `${XDG_STATE_HOME}/teamrouter`.
- `services.teamrouter.host`: optional `TEAMROUTER_HOST` override.
- `services.teamrouter.logDirectory`: optional `--log-to` directory.
- `services.teamrouter.environment`: extra user service environment.
- `services.teamrouter.serviceConfig`: extra systemd user service settings.

Start or inspect the user service with:

```sh
systemctl --user start teamrouter.service
systemctl --user status teamrouter.service
```

## Secrets, LAN access, and MITM CA

TeamRouter's config contains sensitive data: `proxy.apiKey`, OAuth refresh
tokens, access tokens, optional API-key accounts, account routing, and sx.org
settings. Keep the seed config in sops-nix or an equivalent secret system.

For LAN access:

- set `services.teamrouter.host = "0.0.0.0"` or set `proxy.host` in the config;
- set a strong `proxy.apiKey` in the config;
- open the firewall only on the intended network path;
- give clients both the proxy URL and `proxy.apiKey`.

For normal base-URL clients:

```sh
ANTHROPIC_BASE_URL=http://teamrouter-host:3456 \
ANTHROPIC_API_KEY='<proxy.apiKey>' \
claude -p 'Reply with exactly: ok'
```

For MITM/forward-proxy mode, clients also need TeamRouter's generated CA
certificate. TeamRouter stores MITM files next to `TEAMROUTER_CONFIG`:

- `teamclaude-ca.pem`: CA certificate clients must trust;
- `teamclaude-leaf.pem`: generated server leaf certificate;
- `teamclaude-leaf.key`: generated server leaf private key.

The CA private key is not persisted. If the MITM files are missing or no longer
cover the upstream host, TeamRouter regenerates the chain, which changes the CA
certificate clients need to trust.

Practical sops guidance:

- store the initial config seed in sops because it contains
  `proxy.apiKey` and account credentials;
- after the first MITM run, export `teamclaude-ca.pem` to the client machines
  through sops-nix if those clients should use forward-proxy mode;
- back up or manage `teamclaude-ca.pem`, `teamclaude-leaf.pem`, and
  `teamclaude-leaf.key` if you need the CA trust anchor to survive service state
  replacement or host migration;
- do not put these files in the Nix store.

Example client-side environment for MITM mode:

```sh
HTTPS_PROXY=http://<proxy.apiKey>@teamrouter-host:3456 \
NODE_EXTRA_CA_CERTS=/run/secrets/teamclaude-ca.pem \
claude -p 'Reply with exactly: ok'
```

For curl validation:

```sh
curl --proxy http://<proxy.apiKey>@teamrouter-host:3456 \
  --cacert /run/secrets/teamclaude-ca.pem \
  https://www.example.org/
```

## Coming from teamclaude-rs 0.1.0

The flake outputs, the options `services.teamclaude.*` and the command `teamclaude` go on working; the options give a warning with their
new names. The systemd unit is `teamrouter.service` now: a switch to the new configuration stops the old one and starts it. Settings of your
own under `systemd.services.teamclaude` have to move to `systemd.services.teamrouter`.

What is on disk keeps its name. With a `system.stateVersion` (for Home Manager a `home.stateVersion`) older than 27.05 the defaults
stay the user, group and state directory `teamclaude` and the config `teamclaude.json`, whichever name the options have; from 27.05 on they
are `teamrouter`. So renaming the options does not move your accounts. When you raise `stateVersion` yourself, set `user`, `group`,
`stateDirectory` and `configFile` to what you have.

A variable of ours that you set in `environment` under its old name (`TEAMCLAUDE_HOST`) replaces the module's own, as before.

## Tests

The flake exposes its tests as `checks`, so `nix flake check` runs them all:

```sh
nix flake check --no-update-lock-file -L
```

- `checks.${system}.package` builds the package on every supported system.
- `checks.${system}.nixos-module` (Linux only) is a full NixOS VM test
  (`nix/tests/module.nix`): it boots a VM with `services.teamrouter` enabled and
  a seeded config, waits for the unit and its port, and asserts
  `/teamrouter/status` responds with the seeded account — end-to-end coverage of
  the package, the module wiring, and config seeding. It uses an `apikey`
  account so startup makes no network calls (VM tests have no network).

The VM test needs KVM (`/dev/kvm`) on the machine that runs it.

On a machine without Nix, `scripts/check-nix.sh` runs the same in a rootless
podman container.

## Updating the flake lock

The package builds the repository checkout, so there is no source hash to
manage: the source is pinned by the Git commit. The only Nix hash is the nixpkgs
lock in `flake.lock`; refresh it with `nix flake update` when you want a newer
pin. The pinned `rustc` must be at least `rust-version` in `Cargo.toml`.
