{ pkgs }:
pkgs.stdenvNoCC.mkDerivation {
  pname = "muros-book";
  version = "0.1.3";
  src = pkgs.lib.fileset.toSource {
    root = ./.;
    fileset = pkgs.lib.fileset.unions [ ./book ./src/server/config-template.toml ./tests/docs.cjs ];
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
