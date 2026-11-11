#!/usr/bin/env bash
set -euo pipefail
export PATH=/run/current-system/sw/bin:/run/wrappers/bin
[[ $EUID -eq 0 && $(hostname -s) == hive ]]
sleep 2
backup=$(cat /var/backups/muros-recipes/latest)
[[ $backup == /var/backups/muros-recipes/* ]]
old=$(cat "$backup/old-system")
new=$(cat "$backup/new-system")
[[ $(readlink -f /run/current-system) == "$new" ]]
[[ $(readlink -f /nix/var/nix/profiles/system) == "$old" ]]
restore() {
  local status=$?
  trap - EXIT
  set +e
  bash /home/bresilla/muros-hive-sudo.sh revoke
  nix-env --profile /nix/var/nix/profiles/system --set "$old"
  "$old/bin/switch-to-configuration" boot
  "$old/bin/switch-to-configuration" test
  bash /home/bresilla/muros-hive-sudo.sh enable
  exit "$status"
}
trap restore EXIT
bash /home/bresilla/muros-hive-sudo.sh revoke
nix-env --profile /nix/var/nix/profiles/system --set "$new"
"$new/bin/switch-to-configuration" boot
[[ $(readlink -f /run/current-system) == "$new" ]]
[[ $(readlink -f /nix/var/nix/profiles/system) == "$new" ]]
! findmnt -rn -M /etc/sudoers >/dev/null
trap - EXIT
printf 'MUROS_ROOT_INFERENCE_PERSISTENT_TEMPORARY_SUDO_REVOKED\n'
