#!/usr/bin/env bash
set -Eeuo pipefail

postgres=${CAST_TEST_POSTGRES_BIN:?enter the Nix dev shell}
state=$(mktemp -d /tmp/cast-forge-postgres.XXXXXX)
cleanup() {
  "$postgres/pg_ctl" -D "$state/data" -m immediate stop >/dev/null 2>&1 || true
  rm -rf "$state"
}
trap cleanup EXIT
trap 'cat "$state/postgres.log" 2>/dev/null || true' ERR
"$postgres/initdb" -D "$state/data" --username=cast_fixture --auth=trust --no-locale --encoding=UTF8 > "$state/init.log"
"$postgres/pg_ctl" -D "$state/data" -l "$state/postgres.log" -o "-h '' -k $state -F" -w start
export CAST_TEST_FORGE_POSTGRES="postgresql:///postgres?host=$state&user=cast_fixture"
cargo test --locked -p cast --test rules --test api
cargo test --locked -p cast --lib scheduler::tests::dispatch_loads_a_bounded_window_of_the_lowest_ordinals
echo CAST_FORGE_POSTGRES_OK
