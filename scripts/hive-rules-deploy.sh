#!/usr/bin/env bash
set -euo pipefail
export PATH=/run/current-system/sw/bin:/run/wrappers/bin
[[ $EUID -eq 0 && $(hostname -s) == hive ]]
sleep 2
umask 077
old=/nix/store/r5djqsca2mp5c2j2p9zyrvsygzj2cwn6-nixos-system-hive-26.05.20261105.c56a87d
previous=$old
new=${1:?new system required}
binary=${2:?verified package required}
[[ $new == /nix/store/*-nixos-system-hive-* && $binary == /nix/store/*-muros-static-* ]]
[[ $(readlink -f /run/current-system) == "$previous" ]]
[[ $(readlink -f /nix/var/nix/profiles/system) == "$old" ]]
[[ $(readlink -f /home/bresilla/shared-ui/result) == "$new" ]]
sqlite=/nix/store/zkkfmzdlzwj06fi70qfwx6ky8f8xh670-sqlite-3.53.3-bin/bin/sqlite3
db=/var/lib/nixos-containers/ci/var/lib/murosd/server.db
[[ $("$sqlite" "$db" "select count(*) from run where status in ('queued','evaluating','building');") == 0 ]]
for service in cache gitea id; do
  cmp "$old/etc/nixos-containers/$service.conf" "$new/etc/nixos-containers/$service.conf"
done
backup=/var/backups/muros-rules/$(date -u +%Y%m%dT%H%M%SZ)
mkdir -p "$backup"
printf '%s\n' "$old" > "$backup/old-system"
printf '%s\n' "$previous" > "$backup/prior-runtime"
printf '%s\n' "$new" > "$backup/new-system"
printf '%s\n' "$binary" > "$backup/package"
nix-store --add-root "$backup/old-root" --indirect --realise "$old" >/dev/null
nix-store --add-root "$backup/new-root" --indirect --realise "$new" >/dev/null
nixos-container run ci -- systemctl stop murosd
trap 'nixos-container run ci -- systemctl start murosd' EXIT
[[ $("$sqlite" "$db" "select count(*) from run where status in ('queued','evaluating','building');") == 0 ]]
"$sqlite" "$db" ".backup $backup/server.db"
"$sqlite" /var/lib/nixos-containers/ci/var/lib/muros-ui/frontend.db ".backup $backup/frontend.db"
restore() {
  local status=$?
  trap - EXIT
  set +e
  bash /home/bresilla/shared-ui/hive-rules-rollback.sh "$backup"
  printf 'MUROS_RULES_DEPLOY_FAILED status=%s backup=%s\n' "$status" "$backup" >&2
  exit "$status"
}
trap restore EXIT
bash /home/bresilla/muros-hive-sudo.sh revoke
"$new/bin/switch-to-configuration" test
for attempt in $(seq 1 60); do
  if nixos-container run ci -- systemctl is-active --quiet murosd muros-ui caddy oauth2-proxy; then break; fi
  sleep 1
done
nixos-container run ci -- systemctl is-active --quiet murosd muros-ui caddy oauth2-proxy
actual=$(nixos-container run ci -- bash -c 'readlink -f /proc/$(systemctl show -p MainPID --value murosd)/exe')
[[ $actual == "$binary/bin/murosd" ]]
nixos-container run ci -- curl -fsS --retry 20 --retry-all-errors --retry-delay 1 http://127.0.0.1:8090/health
for service in cache gitea id; do systemctl is-active --quiet "container@$service"; done
[[ $(readlink -f /run/current-system) == "$new" ]]
bash /home/bresilla/muros-hive-sudo.sh enable
trap - EXIT
printf '%s\n' "$backup" > /var/backups/muros-rules/latest
printf 'MUROS_RULES_TEST_ACTIVATION_OK backup=%s\n' "$backup"
