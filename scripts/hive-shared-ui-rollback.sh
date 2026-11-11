#!/usr/bin/env bash
set -euo pipefail
export PATH=/run/current-system/sw/bin:/run/wrappers/bin
[[ $EUID -eq 0 && $(hostname -s) == hive ]]
sleep 2
bash /home/bresilla/muros-hive-sudo.sh revoke
/nix/store/9z9l41d6f0kxmb2ya85cz1l5q7hiasq8-nixos-system-hive-26.05.20261105.c56a87d/bin/switch-to-configuration test
bash /home/bresilla/muros-hive-sudo.sh enable
printf 'SHARED_UI_ORIGINAL_GENERATION_RESTORED\n'
