{ pkgs }:
let
  inherit (pkgs) lib;
  magics = import (pkgs.path + "/nixos/lib/binfmt-magics.nix");
  systems = builtins.filter (system:
    lib.hasSuffix "-linux" system
    && !(pkgs.stdenv.hostPlatform.canExecute (lib.systems.elaborate system))
  ) (builtins.attrNames magics);
  formats = pkgs.writeText "muros-emulation-formats.json" (builtins.toJSON (
    lib.genAttrs systems (system: magics.${system} // {
      interpreter = "${pkgs.pkgsStatic.qemu-user}/bin/qemu-${(lib.systems.elaborate system).qemuArch}";
    })
  ));
in pkgs.stdenvNoCC.mkDerivation {
  pname = "muros-worker-emulation";
  version = "1";
  dontUnpack = true;
  nativeBuildInputs = [ pkgs.shellcheck ];
  installPhase = ''
    install -Dm755 ${../scripts/worker-emulation.sh} "$out/bin/muros-worker-emulation"
    substituteInPlace "$out/bin/muros-worker-emulation" \
      --replace-fail '@bash@' '${pkgs.bash}' \
      --replace-fail '@formats@' '${formats}' \
      --replace-fail '@native@' '${pkgs.stdenv.hostPlatform.system}' \
      --replace-fail '@package@' "$out" \
      --replace-fail '@tools@' '${lib.makeBinPath [ pkgs.coreutils pkgs.gnugrep pkgs.gawk pkgs.gnused pkgs.jq pkgs.util-linux pkgs.findutils pkgs.binutils ]}'
    ${pkgs.bash}/bin/bash -n "$out/bin/muros-worker-emulation"
    shellcheck "$out/bin/muros-worker-emulation"
  '';
  meta = { platforms = lib.platforms.linux; mainProgram = "muros-worker-emulation"; };
}
