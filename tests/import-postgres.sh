#!/usr/bin/env bash
set -Eeuo pipefail

postgres=$CAST_TEST_POSTGRES_BIN
state=$(mktemp -d /tmp/cast-import-postgres.XXXXXX)
cleanup() {
  "$postgres/pg_ctl" -D "$state/data" -m immediate stop >/dev/null 2>&1 || true
  rm -rf "$state"
}
trap cleanup EXIT
trap 'cat "$state/postgres.log" 2>/dev/null || true' ERR
"$postgres/initdb" -D "$state/data" --username=cast_fixture --auth=trust --no-locale --encoding=UTF8 > "$state/init.log"
"$postgres/pg_ctl" -D "$state/data" -l "$state/postgres.log" -o "-h '' -k $state -F" -w start
export CAST_TEST_IMPORT_POSTGRES="postgresql:///postgres?host=$state&user=cast_fixture"
cargo test --locked -p cast --test import_state
CAST_TEST_SCHEMA_POSTGRES="$CAST_TEST_IMPORT_POSTGRES" cargo test --locked -p cast --test schema
echo CAST_IMPORT_POSTGRES_OK
