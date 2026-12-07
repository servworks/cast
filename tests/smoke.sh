#!/usr/bin/env bash
set -e
set -Eeuo pipefail

state=$(mktemp -d)
bin=${1:-${MUROS_BIN_DIR:-target/debug}}
pid=""
cleanup() {
  if [[ -n "$pid" ]]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  rm -rf "$state"
}
trap cleanup EXIT
trap 'echo "Smoke test failed at line $LINENO" >&2; cat "$state/server.log" 2>/dev/null || true' ERR
head -c 32 /dev/urandom > "$state/secret"
chmod 600 "$state/secret"
cat > "$state/server.toml" <<EOF
listen = "127.0.0.1:0"
api-endpoint = "http://localhost/"
allowed-hosts = ["127.0.0.1"]
[database]
url = "sqlite://$state/server.db?mode=rwc"
[state]
path = "$state"
[token]
hs256-secret-file = "$state/secret"
EOF

"$bin/muros" admin -f "$state/server.toml" db migrate
token=$("$bin/muros" admin -f "$state/server.toml" make-token --sub smoke --admin '*/*' --validity 1h)

start() {
  "$bin/muros" serve -f "$state/server.toml" > "$state/server.log" 2>&1 &
  pid=$!
  address=""
  for _ in $(seq 1 100); do
    address=$(grep -oE '127\.0\.0\.1:[0-9]+' "$state/server.log" | tail -1 || true)
    if [[ -n "$address" ]] && curl -fsS "http://$address/health" > /dev/null; then
      return
    fi
    if ! kill -0 "$pid" 2>/dev/null; then
      cat "$state/server.log"
      return 1
    fi
    sleep 0.1
  done
  cat "$state/server.log"
  return 1
}

start
export MUROS_CONFIG="$state/client/config.toml"
"$bin/muros" login smoke "http://$address" "$token"
test "$(stat -c '%a' "$MUROS_CONFIG")" = 600
"$bin/muros" health | grep '"ok"'
"$bin/muros" repo add https://example.org/team/project.git --interval 30s
"$bin/muros" repo list | grep '"project"'
"$bin/muros" repo disable team/project | grep '"enabled": false'
"$bin/muros" repo enable team/project | grep '"enabled": true'
test "$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: bad.example' "http://$address/health")" = 400
test "$(curl -s -o /dev/null -w '%{http_code}' -X DELETE "http://$address/api/v1/repos/team/project")" = 401

kill "$pid"
wait "$pid"
pid=""
start
"$bin/muros" login smoke "http://$address" "$token"
"$bin/muros" repo list | grep '"project"'
"$bin/muros" repo remove team/project
test "$("$bin/muros" repo list)" = '[]'
kill "$pid"
wait "$pid"
pid=""
mkdir "$state/import"
cat > "$state/import/repos.json" <<'EOF'
{"legacy/imported":{"name":"legacy/imported","url":"https://example.org/legacy/imported.git","default_branch":"main","poll_interval":60}}
EOF
cat > "$state/import/builders.json" <<'EOF'
{"machines":{"unpinned":{"address":"unused.example","user":"nix-ssh","jobs":1,"speed":1,"features":"","enabled":true}},"systems":{}}
EOF
"$bin/muros" admin -f /nonexistent import-state "$state/import" --dry-run | grep 'staged disabled'
"$bin/muros" admin -f "$state/server.toml" import-state "$state/import" | grep '"repositories": 1'
"$bin/muros" admin -f "$state/server.toml" import-state "$state/import" | grep '"repositories": 0'
start
"$bin/muros" login smoke "http://$address" "$token"
"$bin/muros" repo list | grep '"name": "imported"'
"$bin/muros" repo list | grep '"enabled": false'
"$bin/muros" builder list | grep '"enabled": false'
test "$("$bin/muros" run list --all)" = '[]'
echo 'MUROS_SMOKE_OK'
