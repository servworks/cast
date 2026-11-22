pkgs: pkgs.mkShell { packages = with pkgs; [ binutils bubblewrap curl git jq ]; }
