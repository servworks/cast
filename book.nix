{ pkgs }:
pkgs.stdenvNoCC.mkDerivation {
  pname = "muros-book";
  version = "0.1.0";
  src = pkgs.lib.fileset.toSource {
    root = ./.;
    fileset = pkgs.lib.fileset.unions [ ./book ./server/src/config-template.toml ./tests/docs.cjs ];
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
