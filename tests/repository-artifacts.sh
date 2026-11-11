#!/usr/bin/env bash
set -euo pipefail
mkdir -p target
work=$(mktemp -d "$PWD/target/repository-artifacts.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/source" "$work/fixture/source"
while IFS= read -r -d '' path; do
  if [[ -f "$path" ]]; then
    cp --parents "$path" "$work/source"
  fi
done < <(git ls-files --cached --others --exclude-standard -z | sort -zu)

export NIX_CONFIG=$'builders =\nmax-jobs = 0\nextra-platforms =\nallow-import-from-derivation = false\naccept-flake-config = false'
flake="path:$work/source"
nix-eval-jobs --workers 1 --max-memory-size 1024 --force-recurse \
  --flake "$flake#artifacts.x86_64-linux" > "$work/jobs.jsonl"
drv=$(nix eval --raw "$flake#packages.x86_64-linux.muros.drvPath")
jq -se --arg drv "$drv" '
  length == 1 and .[0].attr == "muros" and .[0].system == "x86_64-linux"
  and .[0].drvPath == $drv and (.[0].outputs | keys) == ["out"]
' "$work/jobs.jsonl" > /dev/null

cp -R "$work/source/." "$work/fixture/source/"
cp "$work/source/integration-tests/selfhost.muros.lua" "$work/fixture/.muros.lua"
cmp "$work/source/.muros.lua" "$work/fixture/source/.muros.lua"
for root in source fixture/source; do
  nix eval --json "path:$work/$root#ci.x86_64-linux" \
    --apply 'builtins.mapAttrs (_: check: check.drvPath)' > "$work/${root//\//-}.json"
done
cmp "$work/source.json" "$work/fixture-source.json"
jq -e 'keys == ["clippy", "fmt", "tests"]' "$work/source.json" > /dev/null
printf 'One native Muros artifact selected; fixture preserves all three CI derivations.\n'
