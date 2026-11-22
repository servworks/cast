pkgs:
let
  # Under user-mode QEMU bubblewrap cannot create namespaces; use the x86_64 host's instead.
  host = (import pkgs.path { system = "x86_64-linux"; }).bubblewrap;
  bwrap = if pkgs.stdenv.hostPlatform.isAarch64 then pkgs.writeShellScriptBin "bwrap" ''
    if ${pkgs.bubblewrap}/bin/bwrap --ro-bind / / true 2>/dev/null; then
      exec ${pkgs.bubblewrap}/bin/bwrap "$@"
    fi
    exec ${host}/bin/bwrap "$@"
  '' else pkgs.bubblewrap;
in pkgs.mkShell { packages = with pkgs; [ binutils bwrap curl git jq ]; }
