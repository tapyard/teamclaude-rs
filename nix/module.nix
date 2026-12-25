{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.teamrouter;

  inherit (lib)
    literalExpression
    mkEnableOption
    mkIf
    mkOption
    optional
    optionalAttrs
    optionalString
    types
    ;

  # The options before 0.2.0 were services.teamclaude.*: they go on working, with a warning that names the new ones.
  optionNames = [
    "enable"
    "package"
    "installPackage"
    "user"
    "group"
    "stateDirectory"
    "configFile"
    "configSource"
    "host"
    "port"
    "openFirewall"
    "logDirectory"
    "extraArgs"
    "environment"
    "serviceConfig"
  ];

  # What an installation has on disk keeps its name when the option is renamed: `teamclaude` where the system began before
  # the rename (system.stateVersion, the way NixOS keeps defaults of old installations), `teamrouter` on newer ones.
  legacyNames = lib.versionOlder config.system.stateVersion "27.05";
  name = if legacyNames then "teamclaude" else "teamrouter";

  # A variable of ours that cfg.environment sets under its old name is not set here too: the new name would win.
  unlessGiven = lib.filterAttrs (
    variable: _: !(cfg.environment ? "TEAMCLAUDE_${lib.removePrefix "TEAMROUTER_" variable}")
  );

  defaultPackage = pkgs.callPackage ./package.nix { };
  configFile =
    if cfg.configFile == null then "/var/lib/${cfg.stateDirectory}/${name}.json" else cfg.configFile;

  serverArgs = [
    "server"
    "--headless"
  ]
  ++ lib.optionals (cfg.logDirectory != null) [
    "--log-to"
    cfg.logDirectory
  ]
  ++ cfg.extraArgs;
in
{
  imports = map (
    option: lib.mkRenamedOptionModule [ "services" "teamclaude" option ] [ "services" "teamrouter" option ]
  ) optionNames;

  options.services.teamrouter = {
    enable = mkEnableOption "TeamRouter proxy service";

    package = mkOption {
      type = types.package;
      default = defaultPackage;
      defaultText = literalExpression "pkgs.callPackage ./nix/package.nix { }";
      description = "TeamRouter package to run.";
    };

    installPackage = mkOption {
      type = types.bool;
      default = true;
      description = "Whether to add the TeamRouter CLI package to systemPackages.";
    };

    user = mkOption {
      type = types.str;
      default = name;
      defaultText = literalExpression ''"teamrouter", or "teamclaude" when system.stateVersion is older than 27.05'';
      description = "User account that runs the TeamRouter service.";
    };

    group = mkOption {
      type = types.str;
      default = name;
      defaultText = literalExpression ''"teamrouter", or "teamclaude" when system.stateVersion is older than 27.05'';
      description = "Group account that runs the TeamRouter service.";
    };

    stateDirectory = mkOption {
      type = types.str;
      default = name;
      defaultText = literalExpression ''"teamrouter", or "teamclaude" when system.stateVersion is older than 27.05'';
      description = "systemd StateDirectory name used for mutable TeamRouter state.";
    };

    configFile = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/var/lib/teamrouter/teamrouter.json";
      description = ''
        Mutable TeamRouter config path. When null, the module uses
        /var/lib/<stateDirectory>/teamrouter.json, or teamclaude.json there when
        system.stateVersion is older than 27.05.

        This should be writable by the service because TeamRouter persists
        refreshed OAuth tokens, account changes, routes, quota settings, and
        runtime state next to the config.
      '';
    };

    configSource = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/run/secrets/teamrouter.json";
      description = ''
        Optional seed config copied to configFile only when configFile does not
        already exist. This is intended for sops-nix or another secret provider.

        The source must be readable during service pre-start; normal sops-nix
        root-readable secrets work. It is not copied again after the mutable
        config exists, so runtime token refreshes are not overwritten on
        restart.
      '';
    };

    host = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "0.0.0.0";
      description = ''
        Optional bind host override passed through TEAMROUTER_HOST. Leave null
        to use TeamRouter's config/default behavior. Set 0.0.0.0 for LAN access
        and make sure the proxy config has a secret proxy.apiKey.
      '';
    };

    port = mkOption {
      type = types.port;
      default = 3456;
      description = ''
        Proxy port used only for firewall opening. TeamRouter reads its actual
        listen port from configFile.
      '';
    };

    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = "Whether to open services.teamrouter.port in the NixOS firewall.";
    };

    logDirectory = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/var/log/teamrouter";
      description = "Optional request/response log directory passed via --log-to.";
    };

    extraArgs = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "--no-tui" ];
      description = "Extra command-line arguments appended to teamrouter server --headless.";
    };

    environment = mkOption {
      type = types.attrsOf types.str;
      default = { };
      example = {
        TEAMROUTER_UPSTREAM_HEADERS_TIMEOUT_MS = "120000";
      };
      description = "Extra environment variables for the TeamRouter service.";
    };

    serviceConfig = mkOption {
      type = types.attrsOf types.anything;
      default = { };
      example = literalExpression ''
        {
          RestartSec = "10s";
        }
      '';
      description = "Extra systemd serviceConfig values merged into teamrouter.service.";
    };
  };

  config = mkIf cfg.enable {
    warnings = optional (cfg.openFirewall && cfg.host == null) ''
      services.teamrouter.openFirewall is true, but services.teamrouter.host is
      null. TeamRouter may still bind only to 127.0.0.1 unless the config file
      sets proxy.host or TEAMROUTER_HOST is set elsewhere.
    '';

    environment.systemPackages = mkIf cfg.installPackage [ cfg.package ];

    networking.firewall.allowedTCPPorts = mkIf cfg.openFirewall [ cfg.port ];

    users.groups = mkIf (cfg.group == name) {
      ${name} = { };
    };

    users.users = mkIf (cfg.user == name) {
      ${name} = {
        isSystemUser = true;
        group = cfg.group;
        home = "/var/lib/${cfg.stateDirectory}";
        createHome = true;
      };
    };

    systemd.services.teamrouter = {
      description = "TeamRouter proxy";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];

      environment = unlessGiven (
        {
          TEAMROUTER_CONFIG = configFile;
          TEAMROUTER_DISABLE_AUTOUPDATE = "1";
        }
        // optionalAttrs (cfg.host != null) {
          TEAMROUTER_HOST = cfg.host;
        }
      )
      // cfg.environment;

      preStart = ''
        config_dir="$(${pkgs.coreutils}/bin/dirname ${lib.escapeShellArg configFile})"
        # Only a missing one: `install -d` would take over an existing directory such as /etc.
        [ -d "$config_dir" ] || ${pkgs.coreutils}/bin/install -d -m 0700 -o ${lib.escapeShellArg cfg.user} -g ${lib.escapeShellArg cfg.group} "$config_dir"
      ''
      + optionalString (cfg.configSource != null) ''
        if [ ! -e ${lib.escapeShellArg configFile} ]; then
          ${pkgs.coreutils}/bin/install -m 0600 -o ${lib.escapeShellArg cfg.user} -g ${lib.escapeShellArg cfg.group} \
            ${lib.escapeShellArg cfg.configSource} ${lib.escapeShellArg configFile}
        fi
      ''
      + optionalString (cfg.logDirectory != null) ''
        ${pkgs.coreutils}/bin/install -d -m 0700 -o ${lib.escapeShellArg cfg.user} -g ${lib.escapeShellArg cfg.group} \
          ${lib.escapeShellArg cfg.logDirectory}
      '';

      serviceConfig = {
        Type = "simple";
        ExecStart = "${lib.getExe cfg.package} ${lib.escapeShellArgs serverArgs}";
        Restart = "on-failure";
        RestartSec = "5s";
        PermissionsStartOnly = true;
        User = cfg.user;
        Group = cfg.group;
        StateDirectory = cfg.stateDirectory;
        StateDirectoryMode = "0700";
        WorkingDirectory = "/var/lib/${cfg.stateDirectory}";
      }
      // cfg.serviceConfig;
    };
  };
}
