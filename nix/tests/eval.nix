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

  nixos = module: settings:
    (lib.nixosSystem {
      inherit system;
      modules = [
        module
        {
          boot.isContainer = true;
          system.stateVersion = "26.05";
          services.teamclaude = { enable = true; inherit package; } // settings;
        }
      ];
    }).config;
  home = module: settings:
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
          services.teamclaude = { enable = true; inherit package; } // settings;
        }
      ];
    }).config;

  ours = nixos flake.nixosModules.default;
  oursHome = home flake.homeManagerModules.default;

  full = {
    host = "0.0.0.0";
    port = 4567;
    openFirewall = true;
    configSource = "/run/secrets/teamclaude.json";
    logDirectory = "/var/log/team claude";
    extraArgs = [ "--no-tui" ];
    environment.TEAMCLAUDE_UPSTREAM_HEADERS_TIMEOUT_MS = "120000";
    serviceConfig.RestartSec = "10s";
  };
  elsewhere = {
    user = "alice";
    group = "users";
    configFile = "/srv/tc/teamclaude.json";
    installPackage = false;
  };

  unit = c: c.systemd.units."teamclaude.service".text;
  # `source` is a file inside another derivation, which `nix build` does not take as it is.
  copiedUnit = c: pkgs.runCommand "teamclaude-user-unit" { } ''
    mkdir $out
    cp ${c.xdg.configFile."systemd/user/teamclaude.service".source} $out/teamclaude.service
  '';
  service = c: c.systemd.user.services.teamclaude.Service;
  lines = text: lib.filter (l: l != "") (lib.splitString "\n" text);
  has = c: line: lib.elem line (lines (unit c));
  envLine = c: e: has c "Environment=\"${e}\"";
  installed = list: lib.any (p: (p.pname or "") == "teamclaude") list;
  failedAssertions = c: map (a: a.message) (lib.filter (a: !a.assertion) c.assertions);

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
    environment.TEAMCLAUDE_UPSTREAM_HEADERS_TIMEOUT_MS = "120000";
    serviceConfig.RestartSec = "10s";
  };

  checks = {
    "nixos: no failed assertion" = failedAssertions d == [ ] && failedAssertions f == [ ];
    "nixos: ExecStart" = has d "ExecStart=${exe} server --headless";
    "nixos: config path" = envLine d "TEAMCLAUDE_CONFIG=/var/lib/teamclaude/teamclaude.json";
    "nixos: self-update off" = envLine d "TEAMCLAUDE_DISABLE_AUTOUPDATE=1";
    "nixos: no host unless set" = !(lib.hasInfix "TEAMCLAUDE_HOST" (unit d));
    "nixos: service settings" = lib.all (has d) [
      "Type=simple" "Restart=on-failure" "RestartSec=5s" "PermissionsStartOnly=true" "User=teamclaude"
      "Group=teamclaude" "StateDirectory=teamclaude" "StateDirectoryMode=0700"
      "WorkingDirectory=/var/lib/teamclaude"
      "After=network-online.target" "Wants=network-online.target"
    ];
    "nixos: wanted by multi-user" = d.systemd.services.teamclaude.wantedBy == [ "multi-user.target" ];
    "nixos: system user" = d.users.users.teamclaude.isSystemUser && d.users.users.teamclaude.group == "teamclaude"
      && d.users.users.teamclaude.home == "/var/lib/teamclaude" && d.users.groups ? teamclaude;
    "nixos: package installed, port closed, no warning" =
      installed d.environment.systemPackages && d.networking.firewall.allowedTCPPorts == [ ]
      && !(lib.any (lib.hasInfix "teamclaude") d.warnings);
    "nixos: ExecStart with options" = has f "ExecStart=${exe} server --headless --log-to '/var/log/team claude' --no-tui";
    "nixos: host, environment, serviceConfig" = envLine f "TEAMCLAUDE_HOST=0.0.0.0"
      && envLine f "TEAMCLAUDE_UPSTREAM_HEADERS_TIMEOUT_MS=120000" && has f "RestartSec=10s";
    "nixos: firewall opened" = f.networking.firewall.allowedTCPPorts == [ 4567 ];
    "nixos: open firewall without host warns" = lib.any (lib.hasInfix "services.teamclaude.openFirewall") w.warnings;
    "nixos: other user, group and config" = has e "User=alice" && has e "Group=users"
      && envLine e "TEAMCLAUDE_CONFIG=/srv/tc/teamclaude.json" && !(e.users.users ? teamclaude)
      && !(installed e.environment.systemPackages);
    "nixos: disabled means no unit" = !((ours { enable = false; }).systemd.services ? teamclaude);

    "home: ExecStart" = lib.toList (service h).ExecStart == [ "${exe} server --headless" ];
    "home: default paths" = (service h).WorkingDirectory == "/work/hm/.local/state/teamclaude"
      && (service h).Environment == [
        "\"TEAMCLAUDE_CONFIG=/work/hm/.config/teamclaude.json\"" "\"TEAMCLAUDE_DISABLE_AUTOUPDATE=1\"" ];
    "home: unit" = h.systemd.user.services.teamclaude.Install.WantedBy == [ "default.target" ]
      && (service h).Restart == "on-failure" && (service h).RestartSec == "5s" && (service h).Type == "simple";
    "home: package installed" = installed h.home.packages;
    "home: options" = lib.toList (service hf).ExecStart == [ "${exe} server --headless --log-to /work/hm/logs --no-tui" ]
      && (service hf).WorkingDirectory == "/work/hm/state" && (service hf).RestartSec == "10s"
      && lib.all (x: lib.elem (builtins.toJSON x) (service hf).Environment) [
        "TEAMCLAUDE_CONFIG=/work/hm/secrets/teamclaude.json" "TEAMCLAUDE_HOST=127.0.0.1"
        "TEAMCLAUDE_UPSTREAM_HEADERS_TIMEOUT_MS=120000" ];
  } // lib.optionalAttrs (sample != "") (
    let
      theirs = nixos (import (/. + sample + "/module.nix"));
      theirsHome = home (import (/. + sample + "/home-manager-module.nix"));
      withoutPreStart = text: lib.filter (l: !(lib.hasPrefix "ExecStartPre=" l)) (lines text);
      sameUnit = settings: withoutPreStart (unit (ours settings)) == withoutPreStart (unit (theirs settings));
      preStart = c: lib.filter (l: !(lib.hasPrefix "#" (lib.trim l))) (lines c.systemd.services.teamclaude.preStart);
      changed = a: b: lib.length (lib.subtractLists b a);
      homeSettings = [ { } { configSource = "/run/secrets/x"; logDirectory = "/work/hm/logs"; host = "127.0.0.1"; } ];
    in
    {
      "sample: same NixOS unit but for the preStart script" = lib.all sameUnit [ { } full elsewhere ];
      "sample: preStart differs in the one line" =
        changed (preStart f) (preStart (theirs full)) == 1 && changed (preStart (theirs full)) (preStart f) == 1;
      # Ours quotes the Environment lines; the Node version's module does not.
      "sample: same Home Manager service but for the preStart script and the quoting" = lib.all (s:
        let
          a = removeAttrs (service (oursHome s)) [ "ExecStartPre" ];
          b = removeAttrs (service (theirsHome s)) [ "ExecStartPre" ];
        in
        a == b // { Environment = map builtins.toJSON b.Environment; }
      ) homeSettings;
    }
  );

  runnable = {
    # The preStart of the NixOS unit on its own, as root: a directory which exists, then a seed.
    nixosPreStart = pkgs.writeShellScript "nixos-prestart" ("set -e\n" + (ours {
      user = "root";
      group = "root";
      configFile = "/work/existing/teamclaude.json";
      configSource = "/work/seed.json";
      logDirectory = "/work/logs";
    }).systemd.services.teamclaude.preStart);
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
    nixosUnit = d.systemd.units."teamclaude.service".unit;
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
  units = "==== NixOS, default\n${unit d}\n==== NixOS, options\n${unit f}\n==== preStart, options\n${f.systemd.services.teamclaude.preStart}";
}
