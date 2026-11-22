{ pkgs, craneLib, extra ? { } }:
let
  src = pkgs.lib.cleanSourceWith {
    src = ./.;
    filter = path: type:
      (craneLib.filterCargoSources path type)
      || path == toString ./README.md
      || pkgs.lib.hasPrefix (toString ./book + "/") path
      || pkgs.lib.hasSuffix ".toml" path
      || pkgs.lib.hasSuffix ".html" path
      || pkgs.lib.hasSuffix ".css" path
      || pkgs.lib.hasSuffix ".svg" path
      || pkgs.lib.hasSuffix ".js" path
      || pkgs.lib.hasSuffix ".lua" path
      || pkgs.lib.hasSuffix ".sql" path;
  };
  common = {
    inherit src;
    cargoVendorDir = craneLib.vendorCargoDeps {
      inherit src;
      outputHashes."git+https://github.com/onix-os/luna?rev=8b370fc7975cc9a3fbf18c07d9250d63aa2bbca6#8b370fc7975cc9a3fbf18c07d9250d63aa2bbca6" =
        "sha256-gCdX/Ni2RbK69KMJFVzK72QSuDFVVQM2deiKXH3AvoI=";
    };
    pname = "muros";
    version = "0.1.2";
    strictDeps = true;
    cargoExtraArgs = "--workspace";
    nativeBuildInputs = [ pkgs.buildPackages.pkg-config ];
    nativeCheckInputs = [ pkgs.buildPackages.git ];
  } // extra;
  cargoArtifacts = craneLib.buildDepsOnly common;
in {
  vendor = common.cargoVendorDir;
  package = craneLib.buildPackage (common // {
    inherit cargoArtifacts;
    doCheck = false;
    meta.mainProgram = "murosd";
  });
  tests = craneLib.cargoTest (common // { inherit cargoArtifacts; });
  clippy = craneLib.cargoClippy (common // {
    inherit cargoArtifacts;
    cargoClippyExtraArgs = "--all-targets --all-features -- -D warnings";
  });
  fmt = craneLib.cargoFmt { inherit src; };
}
