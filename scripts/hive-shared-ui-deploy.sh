#!/usr/bin/env bash
set -euo pipefail
export PATH=/run/current-system/sw/bin:/run/wrappers/bin
[[ $EUID -eq 0 && $(hostname -s) == hive ]]
sleep 2
umask 077
old=/nix/store/9z9l41d6f0kxmb2ya85cz1l5q7hiasq8-nixos-system-hive-26.05.20261105.c56a87d
new=/nix/store/ss2zwiiam15b1fwg7y64w8h3ly4z1zkv-nixos-system-hive-26.05.20261105.c56a87d
sqlite=/nix/store/zkkfmzdlzwj06fi70qfwx6ky8f8xh670-sqlite-3.53.3-bin/bin/sqlite3
prefix=/var/lib/nixos-containers
[[ $(readlink -f /run/current-system) == "$old" ]]
[[ $(readlink -f /nix/var/nix/profiles/system) == "$old" ]]
[[ $(readlink -f /home/bresilla/shared-ui/result) == "$new" ]]
[[ $("$sqlite" "$prefix/ci/var/lib/murosd/server.db" "select count(*) from run where status in ('queued','evaluating','building');") == 0 ]]
backup=/var/backups/shared-site-ui/$(date -u +%Y%m%dT%H%M%SZ)
mkdir -p "$backup"
printf '%s\n' "$old" > "$backup/old-system"
printf '%s\n' "$new" > "$backup/new-system"
nix-store --add-root "$backup/old-root" --indirect --realise "$old" >/dev/null
nix-store --add-root "$backup/new-root" --indirect --realise "$new" >/dev/null
cp -L /etc/nixos-containers/{ci,cache,gitea,id}.conf "$backup/"
"$sqlite" "$prefix/ci/var/lib/murosd/server.db" ".backup $backup/muros-server.db"
"$sqlite" "$prefix/ci/var/lib/muros-ui/frontend.db" ".backup $backup/muros-frontend.db"
backends() {
  for pair in ci:murosd cache:atticd gitea:gitea id:kanidm; do
    nixos-container run "${pair%:*}" -- bash -c 'readlink -f /proc/$(systemctl show -p MainPID --value "$1")/exe' _ "${pair#*:}"
  done
}
backends > "$backup/backends-before"
restore() {
  local code=$?
  trap - EXIT
  set +e
  bash /home/bresilla/muros-hive-sudo.sh revoke
  "$old/bin/switch-to-configuration" test
  bash /home/bresilla/muros-hive-sudo.sh enable
  printf 'SHARED_UI_DEPLOY_FAILED status=%s backup=%s\n' "$code" "$backup" >&2
  exit "$code"
}
trap restore EXIT
bash /home/bresilla/muros-hive-sudo.sh revoke
"$new/bin/switch-to-configuration" test
for spec in 'ci muros-ui murosd caddy oauth2-proxy' 'cache cache-ui atticd caddy oauth2-proxy' 'gitea gitea caddy' 'id kanidm caddy'; do
  read -r -a fields <<< "$spec"
  for attempt in $(seq 1 60); do
    if nixos-container run "${fields[0]}" -- systemctl is-active --quiet "${fields[@]:1}"; then break; fi
    sleep 1
  done
  nixos-container run "${fields[0]}" -- systemctl is-active --quiet "${fields[@]:1}"
done
for spec in 'ci build.bresilla.com 80 /' 'cache cache.bresilla.com 8080 /' 'gitea git.bresilla.com 80 /explore/repos' 'id id.bresilla.com 80 /pkg/style.js'; do
  read -r container host port route <<< "$spec"
  nixos-container run "$container" -- curl -fsS --retry 30 --retry-all-errors --retry-delay 1 -H "Host: $host" "http://127.0.0.1:$port$route" > "$backup/$container-response"
  grep -q BresillaUI "$backup/$container-response"
done
theme=$(nix-store -qR "$new" | grep -- '-id-theme$')
cmp "$backup/id-response" "$theme/style.js"
backends > "$backup/backends-after"
cmp "$backup/backends-before" "$backup/backends-after"
[[ $(readlink -f /run/current-system) == "$new" ]]
bash /home/bresilla/muros-hive-sudo.sh enable
trap - EXIT
printf '%s\n' "$backup" > /var/backups/shared-site-ui/latest
printf 'SHARED_UI_TEST_ACTIVATION_OK backup=%s\n' "$backup"
