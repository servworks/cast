#!/usr/bin/env bash
set -euo pipefail
[[ $EUID -eq 0 && $(hostname -s) == ci ]]
umask 077
package=${1:?verified package required}
[[ $package == /nix/store/*-muros-static-* && -x $package/bin/murosd ]]
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/attic"
cat > "$work/attic/config.toml" <<'EOF'
default-server = "hive"
[servers.hive]
endpoint = "http://10.231.1.2:8080/"
token-file = "/var/lib/ci/secrets/attic-token"
EOF
XDG_CONFIG_HOME="$work" /nix/store/iassghi279ag8qhxp2h5xv4hi71jkplz-attic-0-unstable-2025-09-24/bin/attic push hive:packages "$package"
hash=${package##*/}
hash=${hash%%-*}
curl -fsS "http://10.231.1.2:8080/packages/$hash.narinfo" > "$work/narinfo"
grep -Fqx "StorePath: $package" "$work/narinfo"
grep -q '^Sig: ' "$work/narinfo"
token=$(cat /var/lib/ci/secrets/pin-token)
printf 'header = "Authorization: Bearer %s"\n' "$token" > "$work/curl.conf"
unset token
curl -fsS --config "$work/curl.conf" -X PUT --data-binary "$package" http://10.231.1.2:8080/-/pins/muros-x86_64-linux
curl -fsS http://10.231.1.2:8080/-/pins | /nix/store/kp6p38x6zb21n7gdlnp9nsm2aagq7sg2-python3-3.13.17/bin/python -c 'import json, sys; assert any(p["name"] == "muros-x86_64-linux" and p["lastRevision"]["storePath"] == sys.argv[1] and "packages" in p["caches"] for p in json.load(sys.stdin))' "$package"
printf 'MUROS_ROOT_INFERENCE_PACKAGE_PUBLISHED_AND_PINNED\n'
