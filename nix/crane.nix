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
        "git+https://github.com/servworks/gate.git?tag=v0.3.0#fa43ad389b2e5b1fcc036eef173cf788e4887a20" =
          "sha256-Offa6JxegJhpM/qbBTpsMfiwmVdkBJbIz2bjUQw1v/Q=";
      };
    };
    pname = "cast";
    version = "0.1.8";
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
