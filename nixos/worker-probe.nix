{ nixpkgs }:
''
  { system, nonce, native ? system }:
  let
    pkgs = import ${nixpkgs} { inherit system; };
    # An emulated system runs a static shell cross-built on the native one, so it needs no target toolchain.
    shell = if native == system then pkgs.bash
      else (import ${nixpkgs} { localSystem = native; crossSystem = system; }).pkgsStatic.bash;
  in builtins.derivation {
    name = "muros-execution-probe-" + nonce;
    inherit system nonce;
    builder = "''${shell}/bin/bash";
    preferLocalBuild = true;
    allowSubstitutes = false;
    args = [ "-eu" "-c" "printf '{\"schema_version\":1,\"nonce\":\"%s\",\"system\":\"%s\",\"bash_hosttype\":\"%s\",\"build_cores\":%s}\\n' \"$nonce\" \"$system\" \"$HOSTTYPE\" \"$NIX_BUILD_CORES\" > \"$out\"" ];
  }
''
