{ nixpkgs }:
''
  { system, nonce }:
  let pkgs = import ${nixpkgs} { inherit system; };
  in builtins.derivation {
    name = "muros-execution-probe-" + nonce;
    inherit system nonce;
    builder = "''${pkgs.bash}/bin/bash";
    preferLocalBuild = true;
    allowSubstitutes = false;
    args = [ "-eu" "-c" "printf '{\"schema_version\":1,\"nonce\":\"%s\",\"system\":\"%s\",\"bash_hosttype\":\"%s\",\"build_cores\":%s}\\n' \"$nonce\" \"$system\" \"$HOSTTYPE\" \"$NIX_BUILD_CORES\" > \"$out\"" ];
  }
''
