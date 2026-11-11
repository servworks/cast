#!/usr/bin/env bash
set -euo pipefail
export PATH=/run/current-system/sw/bin:/run/wrappers/bin
[[ $EUID -eq 0 && $(hostname -s) == hive ]]
sleep 2
old=/nix/store/9z9l41d6f0kxmb2ya85cz1l5q7hiasq8-nixos-system-hive-26.05.20261105.c56a87d
new=/nix/store/ss2zwiiam15b1fwg7y64w8h3ly4z1zkv-nixos-system-hive-26.05.20261105.c56a87d
[[ $(readlink -f /run/current-system) == "$new" ]]
[[ $(readlink -f /nix/var/nix/profiles/system) == "$old" ]]
restore() {
  local code=$?
  trap - EXIT
  set +e
  bash /home/bresilla/muros-hive-sudo.sh revoke
  nix-env --profile /nix/var/nix/profiles/system --set "$old"
  "$old/bin/switch-to-configuration" boot
  "$old/bin/switch-to-configuration" test
  bash /home/bresilla/muros-hive-sudo.sh enable
  exit "$code"
}
trap restore EXIT
bash /home/bresilla/muros-hive-sudo.sh revoke
nix-env --profile /nix/var/nix/profiles/system --set "$new"
"$new/bin/switch-to-configuration" boot
[[ $(readlink -f /run/current-system) == "$new" ]]
[[ $(readlink -f /nix/var/nix/profiles/system) == "$new" ]]
! findmnt -rn -M /etc/sudoers >/dev/null
trap - EXIT
printf 'SHARED_UI_PERSISTENT_BOOT_OK_TEMPORARY_SUDO_REVOKED\n'
