{ pkgs, cores ? 1, maxJobs ? 1 }:
let
  session = import ./worker-session.nix { inherit pkgs cores maxJobs; };
in pkgs.stdenvNoCC.mkDerivation {
  pname = "muros-worker-setup";
  version = "1";
  dontUnpack = true;
  nativeBuildInputs = [ pkgs.shellcheck ];
  installPhase = ''
    install -Dm755 ${../scripts/worker-setup.sh} "$out/bin/muros-worker-setup"
    substituteInPlace "$out/bin/muros-worker-setup" \
      --replace-fail '@bash@' '${pkgs.bash}' \
      --replace-fail '@session@' '${session}' \
      --replace-fail '@package@' "$out" \
      --replace-fail '@tools@' '${pkgs.lib.makeBinPath [ pkgs.coreutils pkgs.gnugrep pkgs.gawk pkgs.jq pkgs.openssh pkgs.util-linux pkgs.iproute2 pkgs.findutils pkgs.glibc.bin ]}'
    ${pkgs.bash}/bin/bash -n "$out/bin/muros-worker-setup"
    shellcheck "$out/bin/muros-worker-setup"
  '';
  meta = { platforms = pkgs.lib.platforms.linux; mainProgram = "muros-worker-setup"; };
}
