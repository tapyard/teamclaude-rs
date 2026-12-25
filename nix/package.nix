{
  lib,
  rustPlatform,
  makeWrapper,
}:

let
  manifest = (lib.importTOML ../Cargo.toml).package;
in
rustPlatform.buildRustPackage {
  pname = "teamrouter";
  inherit (manifest) version;

  # Named files only: a checkout without the flake's git filtering would copy target/ too.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
      ../LICENSE
      ../README.md
      ../config.example.json
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;

  # The tests read tests/ and docs/ and run git and shells, none of which this build has. Run them with
  # `cargo test` in a checkout.
  doCheck = false;

  nativeBuildInputs = [ makeWrapper ];

  postInstall = ''
    mkdir -p $out/share/teamrouter
    cp LICENSE README.md config.example.json $out/share/teamrouter/

    wrapProgram $out/bin/teamrouter \
      --set-default TEAMROUTER_DISABLE_AUTOUPDATE 1
    # The name up to 0.1.0, for what calls it.
    ln -s teamrouter $out/bin/teamclaude
  '';

  meta = {
    inherit (manifest) description;
    homepage = manifest.repository;
    license = lib.licenses.mit;
    mainProgram = "teamrouter";
    platforms = lib.platforms.linux ++ lib.platforms.darwin;
  };
}
