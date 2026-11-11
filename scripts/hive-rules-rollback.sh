#!/usr/bin/env bash
set -euo pipefail
export PATH=/run/current-system/sw/bin:/run/wrappers/bin
[[ $EUID -eq 0 && $(hostname -s) == hive ]]
umask 077
backup=${1:?backup directory required}
[[ $backup == /var/backups/muros-rules/* && -f $backup/server.db ]]
old=$(cat "$backup/old-system")
[[ $old == /nix/store/*-nixos-system-hive-* ]]
bash /home/bresilla/muros-hive-sudo.sh revoke
systemctl stop container@ci.service
! systemctl is-active --quiet container@ci.service
for entry in murosd/server muros-ui/frontend; do
  name=${entry##*/}
  directory=${entry%/*}
  db=/var/lib/nixos-containers/ci/var/lib/$directory/$name.db
  [[ -f $db && -f $backup/$name.db ]]
  cp "$db" "$backup/$name.before-rollback.db"
  cp "$backup/$name.db" "$db"
  rm -f "$db-wal" "$db-shm"
done
if [[ $(readlink -f /nix/var/nix/profiles/system) != "$old" ]]; then
  nix-env --profile /nix/var/nix/profiles/system --set "$old"
  "$old/bin/switch-to-configuration" boot
fi
"$old/bin/switch-to-configuration" test
bash /home/bresilla/muros-hive-sudo.sh enable
printf 'MUROS_RULES_ROLLBACK_WITH_DATABASES_OK\n'
