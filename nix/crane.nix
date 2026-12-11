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
        "git+https://github.com/servworks/gate.git?tag=v0.2.0#16f3512f23bc88891c1c1653894f047bdb5bda1e" =
          "sha256-P81xjWxOOW6L1+zKseHqxkYerIS1N8Bq2daVXaXt1fM=";
      };
    };
    pname = "cast";
    version = "0.1.7";
    strictDeps = true;
    nativeBuildInputs = [ pkgs.buildPackages.pkg-config ];
    nativeCheckInputs = [ pkgs.buildPackages.git ];
  } // extra;
  cargoArtifacts = craneLib.buildDepsOnly common;
in {
  package = craneLib.buildPackage (common // {
    inherit cargoArtifacts;
    doCheck = false;
    meta.mainProgram = "cast";
  });
}
