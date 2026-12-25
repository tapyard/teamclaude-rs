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
    optionalString
    types
    ;

  # The options before 0.2.0 were services.teamclaude.*: they go on working, with a warning that names the new ones.
  optionNames = [
    "enable"
    "package"
    "installPackage"
    "configFile"
    "configSource"
    "stateDirectory"
    "host"
    "logDirectory"
    "extraArgs"
    "environment"
    "serviceConfig"
  ];

  # What an installation has on disk keeps its name when the option is renamed: `teamclaude` where the system began before
  # the rename (home.stateVersion, the way NixOS keeps defaults of old installations), `teamrouter` on newer ones.
  legacyNames = lib.versionOlder config.home.stateVersion "27.05";
  name = if legacyNames then "teamclaude" else "teamrouter";

  # A variable of ours that cfg.environment sets under its old name is not set here too: the new name would win.
  unlessGiven = lib.filterAttrs (
    variable: _: !(cfg.environment ? "TEAMCLAUDE_${lib.removePrefix "TEAMROUTER_" variable}")
  );

  defaultPackage = pkgs.callPackage ./package.nix { };
  configFile =
    if cfg.configFile == null then "${config.xdg.configHome}/${name}.json" else cfg.configFile;
  stateDirectory =
    if cfg.stateDirectory == null then "${config.xdg.stateHome}/${name}" else cfg.stateDirectory;

  serverArgs = [
    "server"
    "--headless"
  ]
  ++ lib.optionals (cfg.logDirectory != null) [
    "--log-to"
    cfg.logDirectory
  ]
  ++ cfg.extraArgs;

  preStart = pkgs.writeShellScript "teamrouter-user-pre-start" (
    ''
      set -eu

      config_dir="$(${pkgs.coreutils}/bin/dirname ${lib.escapeShellArg configFile})"
      # Only a missing one: the default is xdg.configHome itself, whose mode is not ours to change.
      [ -d "$config_dir" ] || ${pkgs.coreutils}/bin/install -d -m 0700 "$config_dir"
      ${pkgs.coreutils}/bin/install -d -m 0700 ${lib.escapeShellArg stateDirectory}
    ''
    + optionalString (cfg.configSource != null) ''

      if [ ! -e ${lib.escapeShellArg configFile} ]; then
        ${pkgs.coreutils}/bin/install -m 0600 \
          ${lib.escapeShellArg cfg.configSource} ${lib.escapeShellArg configFile}
      fi
    ''
    + optionalString (cfg.logDirectory != null) ''

      ${pkgs.coreutils}/bin/install -d -m 0700 ${lib.escapeShellArg cfg.logDirectory}
    ''
  );
in
{
  imports = map (
    option: lib.mkRenamedOptionModule [ "services" "teamclaude" option ] [ "services" "teamrouter" option ]
  ) optionNames;

  options.services.teamrouter = {
    enable = mkEnableOption "TeamRouter user proxy service";

    package = mkOption {
      type = types.package;
      default = defaultPackage;
      defaultText = literalExpression "pkgs.callPackage ./nix/package.nix { }";
      description = "TeamRouter package to run.";
    };

    installPackage = mkOption {
      type = types.bool;
      default = true;
      description = "Whether to add the TeamRouter CLI package to home.packages.";
    };

    configFile = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = literalExpression ''"''${config.home.homeDirectory}/secrets/teamrouter.json"'';
      description = ''
        Mutable TeamRouter config path. When null, the module uses
        xdg.configHome/teamrouter.json, or teamclaude.json there when
        home.stateVersion is older than 27.05.

        This should be writable by the user service because TeamRouter persists
        refreshed OAuth tokens, account changes, routes, quota settings, and
        runtime state next to the config.
      '';
    };

    configSource = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = literalExpression "config.sops.secrets.teamrouter-config.path";
      description = ''
        Optional seed config copied to configFile only when configFile does not
        already exist. This is intended for sops-nix Home Manager integration or
        another user-readable secret provider.
      '';
    };

    stateDirectory = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = literalExpression ''"''${config.home.homeDirectory}/teamrouter"'';
      description = ''
        Working directory created for the user service. When null, the module
        uses xdg.stateHome/teamrouter, or teamclaude there when
        home.stateVersion is older than 27.05.
      '';
    };

    host = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "127.0.0.1";
      description = ''
        Optional bind host override passed through TEAMROUTER_HOST. Leave null
        to use TeamRouter's config/default behavior.
      '';
    };

    logDirectory = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = literalExpression ''"''${config.xdg.stateHome}/teamrouter/logs"'';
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
      description = "Extra environment variables for the TeamRouter user service.";
    };

    serviceConfig = mkOption {
      type = types.attrsOf types.anything;
      default = { };
      example = literalExpression ''
        {
          RestartSec = "10s";
        }
      '';
      description = "Extra systemd user service settings merged into Service.";
    };
  };

  config = mkIf cfg.enable {
    home.packages = mkIf cfg.installPackage [ cfg.package ];

    systemd.user.services.teamrouter = {
      Unit = {
        Description = "TeamRouter proxy";
      };

      Service = {
        Type = "simple";
        ExecStartPre = "${preStart}";
        ExecStart = "${lib.getExe cfg.package} ${lib.escapeShellArgs serverArgs}";
        Restart = "on-failure";
        RestartSec = "5s";
        WorkingDirectory = stateDirectory;
        # Quoted, as NixOS quotes its units: systemd splits an unquoted line at spaces.
        Environment = map builtins.toJSON (
          lib.mapAttrsToList (variable: value: "${variable}=${value}") (
            unlessGiven (
              {
                TEAMROUTER_CONFIG = configFile;
                TEAMROUTER_DISABLE_AUTOUPDATE = "1";
              }
              // lib.optionalAttrs (cfg.host != null) {
                TEAMROUTER_HOST = cfg.host;
              }
            )
          )
          ++ lib.mapAttrsToList (variable: value: "${variable}=${value}") cfg.environment
        );
      }
      // cfg.serviceConfig;

      Install = {
        WantedBy = [ "default.target" ];
      };
    };
  };
}
