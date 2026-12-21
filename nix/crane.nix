{ pkgs, craneLib, root ? ./.., extra ? { } }:
let
  src = pkgs.lib.cleanSourceWith {
    src = root;
    filter = path: type:
      (craneLib.filterCargoSources path type)
      || path == toString (root + "/README.md")
      || pkgs.lib.hasPrefix (toString (root + "/book") + "/") path
      || pkgs.lib.hasSuffix ".toml" path
      || pkgs.lib.hasSuffix ".lua" path
      || pkgs.lib.hasSuffix ".sql" path;
  };
  common = {
    inherit src;
    cargoVendorDir = craneLib.vendorCargoDeps {
      inherit src;
      outputHashes = {
        "git+https://github.com/onix-os/luna?rev=8b370fc7975cc9a3fbf18c07d9250d63aa2bbca6#8b370fc7975cc9a3fbf18c07d9250d63aa2bbca6" =
          "sha256-gCdX/Ni2RbK69KMJFVzK72QSuDFVVQM2deiKXH3AvoI=";
        "git+https://github.com/servworks/gate.git?tag=v0.4.1#0e81becfb74c9d7c6d8d1a181b4e86d5233381bd" =
          "sha256-6AdyIcFIwOp/QNw0pL5R5MYiQZ6ObxuDT1BQ69aKy8Q=";
      };
    };
    pname = "cast";
    version = (builtins.fromTOML (builtins.readFile (root + "/Cargo.toml"))).package.version;
    strictDeps = true;
    nativeBuildInputs = [
      pkgs.buildPackages.pkg-config
      pkgs.installShellFiles
    ];
    nativeCheckInputs = [ pkgs.buildPackages.git ];
  } // extra;
  cargoArtifacts = craneLib.buildDepsOnly common;
in {
  package = craneLib.buildPackage (common // {
    inherit cargoArtifacts;
    doCheck = false;
    postInstall = pkgs.lib.optionalString (pkgs.stdenv.hostPlatform == pkgs.stdenv.buildPlatform) ''
      installShellCompletion --cmd cast \
        --bash <($out/bin/cast system completions bash) \
        --zsh <($out/bin/cast system completions zsh) \
        --fish <($out/bin/cast system completions fish)
    '';
    meta.mainProgram = "cast";
  });
}
