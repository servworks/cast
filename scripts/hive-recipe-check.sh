#!/usr/bin/env bash
set -euo pipefail
[[ $EUID -eq 0 && $(hostname -s) == ci ]]
umask 077
package=${1:?verified package required}
[[ $package == /nix/store/*-muros-static-* ]]
actual=$(readlink -f "/proc/$(systemctl show -p MainPID --value murosd)/exe")
[[ $actual == "$package/bin/murosd" ]]
service_path=$(systemctl show murosd -p Environment --value | tr ' ' '\n' | sed -n 's/^PATH=//p')
[[ -n $service_path ]]
export PATH="$service_path:$PATH"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -C "$work" init -q -b main
printf '%s\n' 'attribute = "checks"' > "$work/.muros.toml"
printf '%s\n' 'muros.recipe { name = "alternate" }' > "$work/muros.lua"
git -C "$work" add .
git -C "$work" -c user.name=fixture -c user.email=fixture@example.test -c commit.gpgsign=false commit -q -m 'test:required recipe fixture'
chown -R murosd:murosd "$work"
check() {
  runuser -u murosd -- env PATH="$service_path" "$package/bin/murosadm" -f /nonexistent-config check-recipes "$work"
}
if check > "$work/report" 2> "$work/error"; then
  echo 'repository without flake or recipe unexpectedly accepted' >&2
  exit 1
fi
grep -q 'repository needs a root flake.nix or .muros.lua' "$work/error"
python=/nix/store/kp6p38x6zb21n7gdlnp9nsm2aagq7sg2-python3-3.13.17/bin/python
printf '%s\n' '{ outputs = _: {}; }' > "$work/flake.nix"
chmod 644 "$work/flake.nix"
check > "$work/report"
"$python" -c 'import json, sys; r = json.load(sys.stdin); p = r["plan"]; assert r["error"] is None and p["attribute"] == "checks" and p["flake_dir"] == "." and "recipes" not in p' < "$work/report"
printf '%s\n' 'muros.recipe { name = "required", attribute = "checks" }' > "$work/.muros.lua"
chmod 644 "$work/.muros.lua"
check > "$work/report"
"$python" -c 'import json, sys; r = json.load(sys.stdin); assert r["error"] is None and r["plan"]["recipes"][0]["name"] == "required"' < "$work/report"
curl -fsS -H 'Host: build.bresilla.com' -H 'X-Forwarded-Preferred-Username: bresilla' -H 'X-Forwarded-Groups: admin' http://127.0.0.1:8091/-/settings > "$work/settings"
grep -q 'Save and restart Muros' "$work/settings"
! grep -qi nixbot "$work/settings"
! systemctl list-unit-files --no-legend | grep -qi nixbot
printf 'MUROS_LIVE_ROOT_INFERENCE_LUA_OVERRIDE_AND_UI_OK\n'
