#!/usr/bin/env bash
set -euo pipefail
export PATH=/run/current-system/sw/bin:/run/wrappers/bin
[[ $EUID -eq 0 && $(hostname -s) == hive ]]
sleep 2
backup=$(cat /var/backups/muros-rules/latest)
[[ $backup == /var/backups/muros-rules/* ]]
old=$(cat "$backup/old-system")
new=$(cat "$backup/new-system")
[[ $(readlink -f /run/current-system) == "$new" ]]
[[ $(readlink -f /nix/var/nix/profiles/system) == "$old" ]]
restore() {
  local status=$?
  trap - EXIT
  set +e
  bash /home/bresilla/shared-ui/hive-rules-rollback.sh "$backup"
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
printf 'MUROS_RULES_PERSISTENT_TEMPORARY_SUDO_REVOKED\n'
