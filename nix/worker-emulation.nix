{ pkgs }:
let
  inherit (pkgs) lib;
  magics = import (pkgs.path + "/nixos/lib/binfmt-magics.nix");
  systems = builtins.filter (system:
    lib.hasSuffix "-linux" system
    && !(pkgs.stdenv.hostPlatform.canExecute (lib.systems.elaborate system))
  ) (builtins.attrNames magics);
  formats = pkgs.writeText "cast-emulation-formats.json" (builtins.toJSON (
    lib.genAttrs systems (system: magics.${system} // {
      interpreter = "${pkgs.pkgsStatic.qemu-user}/bin/qemu-${(lib.systems.elaborate system).qemuArch}";
    })
  ));
in pkgs.stdenvNoCC.mkDerivation {
  pname = "cast-worker-emulation";
  version = "1";
  dontUnpack = true;
  nativeBuildInputs = [ pkgs.shellcheck ];
  installPhase = ''
    install -Dm755 ${../scripts/worker-emulation.sh} "$out/bin/cast-worker-emulation"
    substituteInPlace "$out/bin/cast-worker-emulation" \
      --replace-fail '@bash@' '${pkgs.bash}' \
      --replace-fail '@formats@' '${formats}' \
      --replace-fail '@native@' '${pkgs.stdenv.hostPlatform.system}' \
      --replace-fail '@package@' "$out" \
      --replace-fail '@tools@' '${lib.makeBinPath [ pkgs.coreutils pkgs.gnugrep pkgs.gawk pkgs.gnused pkgs.jq pkgs.util-linux pkgs.findutils pkgs.binutils ]}'
    ${pkgs.bash}/bin/bash -n "$out/bin/cast-worker-emulation"
    shellcheck "$out/bin/cast-worker-emulation"
  '';
  meta = { platforms = lib.platforms.linux; mainProgram = "cast-worker-emulation"; };
}
