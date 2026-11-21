pkgs: pkgs.mkShell { packages = with pkgs; [ binutils curl git jq ]; }
