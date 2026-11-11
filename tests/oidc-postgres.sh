#!/usr/bin/env bash
set -Eeuo pipefail

postgres=${MUROS_TEST_POSTGRES_BIN:?enter the Nix dev shell}
state=$(mktemp -d /tmp/muros-oidc-postgres.XXXXXX)
cleanup() {
  "$postgres/pg_ctl" -D "$state/data" -m immediate stop >/dev/null 2>&1 || true
  rm -rf "$state"
}
trap cleanup EXIT
trap 'cat "$state/postgres.log" 2>/dev/null || true' ERR
"$postgres/initdb" -D "$state/data" --username=muros_fixture --auth=trust --no-locale --encoding=UTF8 > "$state/init.log"
"$postgres/pg_ctl" -D "$state/data" -l "$state/postgres.log" -o "-h '' -k $state -F" -w start
export MUROS_TEST_OIDC_POSTGRES="postgresql:///postgres?host=$state&user=muros_fixture"
cargo test --locked -p muros-server --test oidc
echo MUROS_OIDC_POSTGRES_OK
