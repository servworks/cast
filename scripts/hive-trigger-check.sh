#!/usr/bin/env bash
set -euo pipefail
[[ $EUID -eq 0 && $(hostname -s) == ci ]]
umask 077
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
python=/nix/store/kp6p38x6zb21n7gdlnp9nsm2aagq7sg2-python3-3.13.17/bin/python
run=e4069d6d-203f-4523-8a8c-695d2fb6f534
base=/-/repo/pull_based/bresilla/nixbuildtest
api=http://127.0.0.1:8090/api/v1
headers=(-H 'Host: build.bresilla.com' -H 'X-Forwarded-Preferred-Username: bresilla' -H 'X-Forwarded-Groups: admin')
curl -fsS "$api/runs/$run" > "$work/before"
"$python" -c 'import json, sys; r=json.load(sys.stdin); assert r["status"]=="succeeded" and r["commit"]=="69b107f519d031688d75998ea800f3d7b5bae927"' < "$work/before"
curl -fsS "${headers[@]}" -D "$work/headers" "http://127.0.0.1:8091$base" > "$work/page"
grep -q "action=\"$base/trigger\"" "$work/page"
grep -q '>Build now</button>' "$work/page"
cookie=$(sed -n 's/^Set-Cookie: \([^;]*\);.*/\1/p' "$work/headers" | tr -d '\r')
csrf=$(grep -o 'name=csrf value="[a-f0-9]*"' "$work/page" | head -1 | cut -d '"' -f2)
[[ -n $cookie && $csrf =~ ^[a-f0-9]{64}$ ]]
printf 'header = "Cookie: %s"\n' "$cookie" > "$work/curl.conf"
printf 'csrf=%s' "$csrf" > "$work/form"
unset cookie csrf
[[ $(curl -sS -o /dev/null -w '%{http_code}' -X POST "$api/repos/bresilla/nixbuildtest/trigger") == 401 ]]
[[ $(curl -sS "${headers[@]}" --config "$work/curl.conf" -H 'Origin: https://build.bresilla.com' -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:8091$base/trigger") == 403 ]]
[[ $(curl -sS "${headers[@]}" --config "$work/curl.conf" -H 'Origin: https://build.bresilla.com' -D "$work/redirect" -o /dev/null -w '%{http_code}' --data-binary @"$work/form" "http://127.0.0.1:8091$base/trigger") == 303 ]]
location=$(sed -n 's/^Location: //p' "$work/redirect" | tr -d '\r')
[[ $location == "$base/"*restarted ]]
printf 'MANUAL_TRIGGER_REDIRECT %s\n' "$location"
for attempt in $(seq 1 120); do
  curl -fsS "$api/runs/$run" > "$work/after"
  status=$("$python" -c 'import json, sys; print(json.load(sys.stdin)["status"])' < "$work/after")
  if [[ $status == succeeded || $status == failed || $status == cancelled ]]; then break; fi
  sleep 2
done
"$python" -c 'import json, sys; old=json.load(open(sys.argv[1])); new=json.load(sys.stdin); assert new["status"]=="succeeded" and new["started_at"]>old["started_at"] and new["commit"]==old["commit"]; print("MANUAL_TRIGGER_SUCCEEDED", new["id"], new["commit"])' "$work/before" < "$work/after"
for attempt in $(seq 1 60); do
  curl -fsS "$api/runs/$run/jobs" > "$work/jobs"
  if "$python" -c 'import json, sys; jobs=json.load(sys.stdin); assert len(jobs)==3 and all(j["status"] in ("succeeded", "cached") and j["publications"] and all(p["status"]=="succeeded" for p in j["publications"]) for j in jobs)' < "$work/jobs" 2>/dev/null; then break; fi
  sleep 2
done
"$python" -c 'import json, sys; jobs=json.load(sys.stdin); assert len(jobs)==3 and all(j["status"] in ("succeeded", "cached") and j["publications"] and all(p["status"]=="succeeded" for p in j["publications"]) for j in jobs); print("MANUAL_TRIGGER_JOBS_OK", [(j["attr"], j["status"]) for j in jobs])' < "$work/jobs"
printf 'MUROS_LIVE_MANUAL_TRIGGER_AND_CSRF_OK\n'
