#!/usr/bin/env bash
set -euo pipefail
trap 'printf "Authentication audit failed at line %s\n" "$LINENO" >&2' ERR
[[ $EUID -eq 0 && $(hostname -s) == ci ]]
umask 077
work=$(mktemp -d /var/lib/muros-migration/auth-audit.XXXXXX)
trap 'rm -rf -- "$work"' EXIT
url=http://127.0.0.1:8090
identity=(-H 'Host: build.bresilla.com' -H 'X-Forwarded-Preferred-Username: muros-migration-audit' -H 'X-Forwarded-Groups: admin')
curl -fsS "${identity[@]}" -D "$work/headers" "$url/settings" > "$work/settings.html"
cookie=$(sed -n -E 's/^[Ss]et-[Cc]ookie: ((__Host-muros|muros_session)=[^;]*).*/\1/p' "$work/headers")
test -n "$cookie"
curl -fsS "${identity[@]}" -H "Cookie: $cookie" "$url/auth/me" > "$work/me.json"
grep -q '"admin":true' "$work/me.json"
csrf=$(sed -n 's/.*"csrf":"\([^"]*\)".*/\1/p' "$work/me.json")
test -n "$csrf"
jwt=$(sed -n 's/^token = "\(.*\)"/\1/p' /var/lib/muros-migration/client.toml)
printf 'header = "Authorization: Bearer %s"\n' "$jwt" > "$work/bearer.conf"
payload=${jwt#*.}; payload=${payload%%.*}
unset jwt
while (( ${#payload} % 4 )); do payload+=\=; done
id=$(printf %s "$payload" | tr '_-' '/+' | base64 -d | sed -n 's/.*"jti":"\([^"]*\)".*/\1/p')
[[ "$id" =~ ^[a-f0-9-]{36}$ ]]
code=$(curl -sS "${identity[@]}" -H "Cookie: $cookie" -H 'Origin: https://build.bresilla.com' \
  --data-urlencode "csrf=$csrf" -o "$work/revoke.html" -w '%{http_code}' "$url/actions/tokens/$id/revoke")
test "$code" = 303
code=$(curl -sS -K "$work/bearer.conf" -o /dev/null -w '%{http_code}' "$url/auth/me")
test "$code" = 401
code=$(curl -sS "${identity[@]}" -H "Cookie: $cookie" -H 'Origin: https://build.bresilla.com' \
  --data-urlencode "csrf=$csrf" -o /dev/null -w '%{http_code}' "$url/auth/logout")
test "$code" = 303
rm /var/lib/muros-migration/client.toml
printf 'MUROS_TRUSTED_PROXY_CSRF_AND_TOKEN_REVOCATION_OK\n'
