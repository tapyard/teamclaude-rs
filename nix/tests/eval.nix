# Both modules evaluated with a minimal configuration, and what comes out of them. scripts/check-nix.sh runs this.
#
#   src     flake reference of the checkout
#   sample  a directory with the nix/ of the Node version, to compare the units against; "" skips that
{
  src,
  sample ? "",
}:
let
  flake = builtins.getFlake src;
  hm = builtins.getFlake "github:nix-community/home-manager/46141248e1f027240150fe3c140c25ec66523efa";
  inherit (flake.inputs) nixpkgs;
  inherit (nixpkgs) lib;
  system = "x86_64-linux";
  pkgs = nixpkgs.legacyPackages.${system};
  package = flake.packages.${system}.default;
  exe = lib.getExe package;

  nixosFrom = stateVersion: module: options:
    (lib.nixosSystem {
      inherit system;
      modules = [
        module
        {
          boot.isContainer = true;
          system.stateVersion = stateVersion;
          services = options;
        }
      ];
    }).config;
  # A system from before the rename, whose files keep their names.
  nixos = module: settings:
    nixosFrom "26.05" module { teamrouter = { enable = true; inherit package; } // settings; };
  homeWith = module: options:
    (hm.lib.homeManagerConfiguration {
      inherit pkgs;
      modules = [
        module
        {
          home.username = "tc";
          home.homeDirectory = "/work/hm";
          home.stateVersion = "26.05";
          # The module under test reads nothing of the release; a matching pair of branches is not the point here.
          home.enableNixpkgsReleaseCheck = false;
          services = options;
        }
      ];
    }).config;
  home = module: settings: homeWith module { teamrouter = { enable = true; inherit package; } // settings; };

  ours = nixos flake.nixosModules.default;
  oursHome = home flake.homeManagerModules.default;

  full = {
    host = "0.0.0.0";
    port = 4567;
    openFirewall = true;
    configSource = "/run/secrets/teamclaude.json";
    logDirectory = "/var/log/team claude";
    extraArgs = [ "--no-tui" ];
    environment.TEAMROUTER_UPSTREAM_HEADERS_TIMEOUT_MS = "120000";
    serviceConfig.RestartSec = "10s";
  };
  elsewhere = {
    user = "alice";
    group = "users";
    configFile = "/srv/tc/teamclaude.json";
    installPackage = false;
  };

  unit = c: c.systemd.units."teamrouter.service".text;
  # `source` is a file inside another derivation, which `nix build` does not take as it is.
  copiedUnit = c: pkgs.runCommand "teamrouter-user-unit" { } ''
    mkdir $out
    cp ${c.xdg.configFile."systemd/user/teamrouter.service".source} $out/teamrouter.service
  '';
  service = c: c.systemd.user.services.teamrouter.Service;
  lines = text: lib.filter (l: l != "") (lib.splitString "\n" text);
  has = c: line: lib.elem line (lines (unit c));
  envLine = c: e: has c "Environment=\"${e}\"";
  installed = list: lib.any (p: (p.pname or "") == "teamrouter") list;
  failedAssertions = c: map (a: a.message) (lib.filter (a: !a.assertion) c.assertions);

  # The options as they were called up to 0.1.0, and a system that began after the rename.
  old = nixosFrom "26.05" flake.nixosModules.default {
    teamclaude = { enable = true; inherit package; } // full;
  };
  oldHome = homeWith flake.homeManagerModules.default {
    teamclaude = { enable = true; inherit package; host = "127.0.0.1"; };
  };
  n = nixosFrom "27.05" flake.nixosModules.default { teamrouter = { enable = true; inherit package; }; };
  # A variable of ours under its old name, which the one the module sets would outrank.
  v = ours { host = "0.0.0.0"; environment = { TEAMCLAUDE_CONFIG = "/old.json"; TEAMCLAUDE_HOST = "::"; }; };

  d = ours { };
  f = ours full;
  e = ours elsewhere;
  w = ours { openFirewall = true; };
  h = oursHome { };
  hf = oursHome {
    host = "127.0.0.1";
    configFile = "/work/hm/secrets/teamclaude.json";
    stateDirectory = "/work/hm/state";
    logDirectory = "/work/hm/logs";
    extraArgs = [ "--no-tui" ];
    environment.TEAMROUTER_UPSTREAM_HEADERS_TIMEOUT_MS = "120000";
    serviceConfig.RestartSec = "10s";
  };

  checks = {
    "nixos: no failed assertion" = failedAssertions d == [ ] && failedAssertions f == [ ];
    "nixos: ExecStart" = has d "ExecStart=${exe} server --headless";
    "nixos: config path" = envLine d "TEAMROUTER_CONFIG=/var/lib/teamclaude/teamclaude.json";
    "nixos: self-update off" = envLine d "TEAMROUTER_DISABLE_AUTOUPDATE=1";
    "nixos: no host unless set" = !(lib.hasInfix "TEAMROUTER_HOST" (unit d));
    "nixos: service settings" = lib.all (has d) [
      "Type=simple" "Restart=on-failure" "RestartSec=5s" "PermissionsStartOnly=true" "User=teamclaude"
      "Group=teamclaude" "StateDirectory=teamclaude" "StateDirectoryMode=0700"
      "WorkingDirectory=/var/lib/teamclaude"
      "After=network-online.target" "Wants=network-online.target"
    ];
    "nixos: wanted by multi-user" = d.systemd.services.teamrouter.wantedBy == [ "multi-user.target" ];
    "nixos: system user" = d.users.users.teamclaude.isSystemUser && d.users.users.teamclaude.group == "teamclaude"
      && d.users.users.teamclaude.home == "/var/lib/teamclaude" && d.users.groups ? teamclaude;
    "nixos: package installed, port closed, no warning" =
      installed d.environment.systemPackages && d.networking.firewall.allowedTCPPorts == [ ]
      && !(lib.any (lib.hasInfix "teamrouter") d.warnings);
    "nixos: ExecStart with options" = has f "ExecStart=${exe} server --headless --log-to '/var/log/team claude' --no-tui";
    "nixos: host, environment, serviceConfig" = envLine f "TEAMROUTER_HOST=0.0.0.0"
      && envLine f "TEAMROUTER_UPSTREAM_HEADERS_TIMEOUT_MS=120000" && has f "RestartSec=10s";
    "nixos: firewall opened" = f.networking.firewall.allowedTCPPorts == [ 4567 ];
    "nixos: open firewall without host warns" = lib.any (lib.hasInfix "services.teamrouter.openFirewall") w.warnings;
    "nixos: other user, group and config" = has e "User=alice" && has e "Group=users"
      && envLine e "TEAMROUTER_CONFIG=/srv/tc/teamclaude.json" && !(e.users.users ? teamclaude)
      && !(installed e.environment.systemPackages);
    "nixos: the old options do the same, with a warning" = unit old == unit f
      && old.networking.firewall.allowedTCPPorts == [ 4567 ]
      && lib.any (lib.hasInfix "services.teamrouter.enable") old.warnings;
    "nixos: a newer system has the new names" = has n "User=teamrouter" && has n "Group=teamrouter"
      && has n "StateDirectory=teamrouter" && envLine n "TEAMROUTER_CONFIG=/var/lib/teamrouter/teamrouter.json"
      && n.users.users.teamrouter.home == "/var/lib/teamrouter" && !(n.users.users ? teamclaude);
    "nixos: a variable given under its old name is not outranked" = envLine v "TEAMCLAUDE_CONFIG=/old.json"
      && envLine v "TEAMCLAUDE_HOST=::" && !(lib.hasInfix "TEAMROUTER_CONFIG" (unit v))
      && !(lib.hasInfix "TEAMROUTER_HOST" (unit v));
    "nixos: disabled means no unit" = !((ours { enable = false; }).systemd.services ? teamclaude);

    "home: ExecStart" = lib.toList (service h).ExecStart == [ "${exe} server --headless" ];
    "home: default paths" = (service h).WorkingDirectory == "/work/hm/.local/state/teamclaude"
      && (service h).Environment == [
        "\"TEAMROUTER_CONFIG=/work/hm/.config/teamclaude.json\"" "\"TEAMROUTER_DISABLE_AUTOUPDATE=1\"" ];
    "home: unit" = h.systemd.user.services.teamrouter.Install.WantedBy == [ "default.target" ]
      && (service h).Restart == "on-failure" && (service h).RestartSec == "5s" && (service h).Type == "simple";
    "home: the old options do the same, with a warning" = service oldHome == service (oursHome { host = "127.0.0.1"; })
      && lib.any (lib.hasInfix "services.teamrouter.enable") oldHome.warnings;
    "home: package installed" = installed h.home.packages;
    "home: options" = lib.toList (service hf).ExecStart == [ "${exe} server --headless --log-to /work/hm/logs --no-tui" ]
      && (service hf).WorkingDirectory == "/work/hm/state" && (service hf).RestartSec == "10s"
      && lib.all (x: lib.elem (builtins.toJSON x) (service hf).Environment) [
        "TEAMROUTER_CONFIG=/work/hm/secrets/teamclaude.json" "TEAMROUTER_HOST=127.0.0.1"
        "TEAMROUTER_UPSTREAM_HEADERS_TIMEOUT_MS=120000" ];
  } // lib.optionalAttrs (sample != "") (
    let
      # The sample's modules have the name up to 0.1.0: in the options, the unit, the variables and the descriptions.
      theirs = settings: nixosFrom "26.05" (import (/. + sample + "/module.nix")) {
        teamclaude = { enable = true; inherit package; } // oldVariables settings;
      };
      theirsHome = settings: homeWith (import (/. + sample + "/home-manager-module.nix")) {
        teamclaude = { enable = true; inherit package; } // oldVariables settings;
      };
      oldVariables = settings: settings // lib.optionalAttrs (settings ? environment) {
        environment = lib.mapAttrs' (n: lib.nameValuePair (lib.replaceStrings [ "TEAMROUTER_" ] [ "TEAMCLAUDE_" ] n)) settings.environment;
      };
      renamed = lib.replaceStrings [ "TEAMCLAUDE_" "TeamClaude" ] [ "TEAMROUTER_" "TeamRouter" ];
      theirUnit = c: renamed c.systemd.units."teamclaude.service".text;
      theirService = c: c.systemd.user.services.teamclaude.Service;
      withoutPreStart = text: lib.filter (l: !(lib.hasPrefix "ExecStartPre=" l)) (lines text);
      sameUnit = settings: withoutPreStart (unit (ours settings)) == withoutPreStart (theirUnit (theirs settings));
      preStartLines = lib.filter (l: !(lib.hasPrefix "#" (lib.trim l)));
      preStart = c: preStartLines (lines c.systemd.services.teamrouter.preStart);
      theirPreStart = c: preStartLines (lines c.systemd.services.teamclaude.preStart);
      changed = a: b: lib.length (lib.subtractLists b a);
      homeSettings = [ { } { configSource = "/run/secrets/x"; logDirectory = "/work/hm/logs"; host = "127.0.0.1"; } ];
    in
    {
      "sample: same NixOS unit but for the preStart script" = lib.all sameUnit [ { } full elsewhere ];
      "sample: preStart differs in the one line" =
        changed (preStart f) (theirPreStart (theirs full)) == 1 && changed (theirPreStart (theirs full)) (preStart f) == 1;
      # Ours quotes the Environment lines; the Node version's module does not.
      "sample: same Home Manager service but for the preStart script and the quoting" = lib.all (s:
        let
          a = removeAttrs (service (oursHome s)) [ "ExecStartPre" ];
          b = removeAttrs (theirService (theirsHome s)) [ "ExecStartPre" ];
        in
        a == b // { Environment = map (v: builtins.toJSON (renamed v)) b.Environment; }
      ) homeSettings;
    }
  );

  runnable = {
    # The preStart of the NixOS unit on its own, as root: a directory which exists, then a seed.
    nixosPreStart = pkgs.writeShellScript "nixos-prestart" ("set -e\n" + (ours {
      user = "root";
      group = "root";
      configFile = "/work/existing/teamrouter.json";
      configSource = "/work/seed.json";
      logDirectory = "/work/logs";
    }).systemd.services.teamrouter.preStart);
    # The Home Manager unit as systemd would start it: a shell reads these quoted lines as systemd does.
    homeService =
      let s = service (oursHome { configSource = "/work/seed.json"; });
      in pkgs.writeShellScript "home-service" ''
        set -e
        ${lib.concatMapStringsSep "\n" (v: "export ${v}") s.Environment}
        ${s.ExecStartPre}
        cd ${lib.escapeShellArg s.WorkingDirectory}
        exec ${toString (lib.toList s.ExecStart)}
      '';
    nixosUnit = d.systemd.units."teamrouter.service".unit;
    homeUnit = copiedUnit h;
    spacedUnit = copiedUnit (oursHome {
      configFile = "/work/hm/with space/teamclaude.json";
      environment.SPACED = "a b";
    });
    # `.out` alone: the package has a second output, and `nix build` would print both.
    systemd = pkgs.systemd.out;
  };
in
{
  inherit runnable;
  failed = lib.attrNames (lib.filterAttrs (_: ok: !ok) checks);
  passed = lib.attrNames (lib.filterAttrs (_: ok: ok) checks);
  units = "==== NixOS, default\n${unit d}\n==== NixOS, options\n${unit f}\n==== preStart, options\n${f.systemd.services.teamrouter.preStart}";
}
