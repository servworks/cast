{ pkgs
, cores ? 1
, maxJobs ? 1
, jobMemoryMax ? "8G"
, jobTasksMax ? 4096
, jobCpusMax ? 256
, jobTimeoutMax ? 86400
, jobFeatures ? [ ]
, cacheSize ? "50G"
, cacheAge ? "14d"
}:
let
  sessionBuild = import ./worker-session.nix { inherit pkgs cores maxJobs; jobs = false; };
  sessionJobs = import ./worker-session.nix {
    inherit pkgs cores maxJobs jobMemoryMax jobTasksMax jobCpusMax jobTimeoutMax jobFeatures;
    jobs = true;
  };
  scaled = units: text:
    let parts = builtins.match "([0-9]+)([a-zA-Z]*)" text;
    in pkgs.lib.toInt (builtins.head parts) * units.${builtins.elemAt parts 1};
  caches = import ./worker-caches.nix {
    inherit pkgs;
    limitBytes = scaled { "" = 1; K = 1024; M = 1048576; G = 1073741824; T = 1099511627776; } cacheSize;
    maxAgeSeconds = scaled { s = 1; min = 60; h = 3600; d = 86400; w = 604800; } cacheAge;
  };
in pkgs.stdenvNoCC.mkDerivation {
  pname = "cast-worker-setup";
  version = "1";
  dontUnpack = true;
  nativeBuildInputs = [ pkgs.shellcheck ];
  installPhase = ''
    install -Dm755 ${../scripts/worker-setup.sh} "$out/bin/cast-worker-setup"
    substituteInPlace "$out/bin/cast-worker-setup" \
      --replace-fail '@bash@' '${pkgs.bash}' \
      --replace-fail '@session_build@' '${sessionBuild}' \
      --replace-fail '@session_jobs@' '${sessionJobs}' \
      --replace-fail '@caches@' '${caches}' \
      --replace-fail '@package@' "$out" \
      --replace-fail '@tools@' '${pkgs.lib.makeBinPath [ pkgs.coreutils pkgs.gnugrep pkgs.gawk pkgs.jq pkgs.openssh pkgs.util-linux pkgs.iproute2 pkgs.findutils pkgs.glibc.bin ]}'
    ${pkgs.bash}/bin/bash -n "$out/bin/cast-worker-setup"
    shellcheck "$out/bin/cast-worker-setup"
  '';
  meta = { platforms = pkgs.lib.platforms.linux; mainProgram = "cast-worker-setup"; };
}
