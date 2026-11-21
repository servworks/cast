#!/usr/bin/env bash
set -euo pipefail
directory=${1:-result/bin}
architecture=${2:-$(uname -m)}
export LC_ALL=C
case "$architecture" in
  x86_64) machine="Advanced Micro Devices X86-64" ;;
  aarch64) machine="AArch64" ;;
  *) echo "unsupported ELF target: $architecture" >&2; exit 1 ;;
esac
for name in muros murosd murosadm; do
  binary="$directory/$name"
  test -x "$binary"
  header=$(readelf -h "$binary")
  grep -q "Machine:.*$machine" <<< "$header"
  grep -q 'Class:.*ELF64' <<< "$header"
  segments=$(readelf -l "$binary")
  dynamic=$(readelf -d "$binary")
  if grep -q INTERP <<< "$segments" || grep -q NEEDED <<< "$dynamic"; then
    echo "$binary is not fully static" >&2
    exit 1
  fi
  env -i HOME=/tmp PATH=/usr/bin:/bin "$binary" --help > /dev/null
  env -i HOME=/tmp PATH=/usr/bin:/bin "$binary" --version
  stat -c '%n %s bytes' "$binary"
  echo "$name: $architecture static ELF, sparse-environment execution passed"
done
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
mkdir -p "$fixture/.muros/lua"
printf '%s\n' "return { attribute = 'checks' }" > "$fixture/.muros/lua/target.lua"
printf '%s\n' \
  'assert(muros.files.changed(".muros.lua"))' \
  'assert(muros.files.is_file(".muros.lua"))' \
  'assert(os == nil and io == nil)' \
  'muros.recipe { name = "release", attribute = require("target").attribute }' > "$fixture/.muros.lua"
git -C "$fixture" init -q -b main
git -C "$fixture" add .
git -C "$fixture" -c user.name=fixture -c user.email=fixture@example.org \
  -c commit.gpgsign=false commit -q -m 'test:static Lua worker'
"$directory/murosadm" -f /nonexistent-config check-recipes "$fixture" > "$fixture/report.json"
jq -e '.error == null and .plan.recipes[0].name == "release" and .plan.recipes[0].attribute == "checks"' "$fixture/report.json"
echo "$architecture: isolated upstream Luna worker and module smoke passed"
mv "$fixture/.muros.lua" "$fixture/muros.lua"
printf '%s\n' 'attribute = "checks"' > "$fixture/.muros.toml"
if "$directory/murosadm" -f /nonexistent-config check-recipes "$fixture" > "$fixture/missing.out" 2> "$fixture/missing.err"; then
  echo 'repository without flake or recipe unexpectedly accepted' >&2
  exit 1
fi
grep -q 'repository needs a root flake.nix or .muros.lua' "$fixture/missing.err"
printf '%s\n' '{ outputs = _: {}; }' > "$fixture/flake.nix"
"$directory/murosadm" -f /nonexistent-config check-recipes "$fixture" > "$fixture/report.json"
jq -e '.error == null and .plan.flake_dir == "." and .plan.discovery == ["packages", "checks"] and (.plan | has("attribute") or has("recipes") | not)' "$fixture/report.json"
if "$directory/murosadm" import-nixbot --help >/dev/null 2>&1; then
  echo 'retired administrative command unexpectedly accepted' >&2
  exit 1
fi
echo "$architecture: automatic root flake, ignored legacy config and retired-command rejection passed"
