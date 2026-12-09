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
      outputHashes."git+https://github.com/onix-os/luna?rev=8b370fc7975cc9a3fbf18c07d9250d63aa2bbca6#8b370fc7975cc9a3fbf18c07d9250d63aa2bbca6" =
        "sha256-gCdX/Ni2RbK69KMJFVzK72QSuDFVVQM2deiKXH3AvoI=";
    };
    pname = "cast";
    version = "0.1.4";
    strictDeps = true;
    nativeBuildInputs = [ pkgs.buildPackages.pkg-config ];
    nativeCheckInputs = [ pkgs.buildPackages.git ];
  } // extra;
  cargoArtifacts = craneLib.buildDepsOnly common;
in {
  vendor = common.cargoVendorDir;
  package = craneLib.buildPackage (common // {
    inherit cargoArtifacts;
    doCheck = false;
    meta.mainProgram = "cast";
  });
  tests = craneLib.cargoTest (common // { inherit cargoArtifacts; });
  clippy = craneLib.cargoClippy (common // {
    inherit cargoArtifacts;
    cargoClippyExtraArgs = "--all-targets --all-features -- -D warnings";
  });
  fmt = craneLib.cargoFmt { inherit src; };
}
