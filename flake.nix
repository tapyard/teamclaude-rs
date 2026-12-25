{
  description = "TeamRouter, the Rust port of TeamClaude, packaged with buildRustPackage";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ]
      # nixpkgs 26.11 dropped Intel macs, and asking it for their packages is an error; an input which follows an
      # older nixpkgs still has them.
      ++ nixpkgs.lib.optional (nixpkgs.lib.versionOlder nixpkgs.lib.trivial.release "26.11") "x86_64-darwin";
      forAllSystems =
        f:
        builtins.listToAttrs (
          map (system: {
            name = system;
            value = f system;
          }) systems
        );
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          teamrouter = pkgs.callPackage ./nix/package.nix { };
        in
        {
          inherit teamrouter;
          default = teamrouter;
          # Here and below: the name up to 0.1.0.
          teamclaude = teamrouter;
        }
      );

      checks = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          # `nix flake check` builds the package on every system.
          package = self.packages.${system}.teamrouter;
        }
        # The NixOS VM test only runs on Linux (nixosTest requires a Linux host).
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          nixos-module = import ./nix/tests/module.nix { inherit pkgs self system; };
        }
      );

      apps = forAllSystems (system: {
        teamrouter = {
          type = "app";
          program = "${self.packages.${system}.teamrouter}/bin/teamrouter";
          meta = {
            inherit (self.packages.${system}.teamrouter.meta) description;
          };
        };
        teamclaude = self.apps.${system}.teamrouter;
        default = self.apps.${system}.teamrouter;
      });

      nixosModules = {
        teamrouter = import ./nix/module.nix;
        teamclaude = self.nixosModules.teamrouter;
        default = self.nixosModules.teamrouter;
      };

      homeManagerModules = {
        teamrouter = import ./nix/home-manager-module.nix;
        teamclaude = self.homeManagerModules.teamrouter;
        default = self.homeManagerModules.teamrouter;
      };
    };
}
