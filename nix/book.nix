{ pkgs, root ? ./.. }:
pkgs.stdenvNoCC.mkDerivation {
  pname = "cast-book";
  version = "0.1.6";
  src = pkgs.lib.fileset.toSource {
    inherit root;
    fileset = pkgs.lib.fileset.unions [
      (root + "/book")
      (root + "/src/server/config-template.toml")
      (root + "/tests/docs.cjs")
    ];
  };
  nativeBuildInputs = [ pkgs.mdbook pkgs.nodejs ];
  buildPhase = ''
    runHook preBuild
    mdbook build book --dest-dir "$out"
    node tests/docs.cjs "$out"
    runHook postBuild
  '';
  dontInstall = true;
}
