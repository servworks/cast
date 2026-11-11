#!/usr/bin/env bash
set -euo pipefail
output=$1
shift
mkdir -p target
snapshot=$(mktemp -d "$PWD/target/nix-source.XXXXXX")
trap 'rm -rf "$snapshot"' EXIT
while IFS= read -r -d '' path; do
  if [[ -f "$path" ]]; then
    cp --parents "$path" "$snapshot"
  fi
done < <(git ls-files --cached --others --exclude-standard -z | sort -zu)
nix build "path:$snapshot#$output" -L "$@"
