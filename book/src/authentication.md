# Authentication

API tokens and browser identity share authorization rules, but browser forms
require a session and CSRF token. Anonymous and non-admin browser users are
read-only. Configure either OIDC or proxy authentication, not both.

## API tokens

```sh
murosadm -f /secure/admin.toml make-token --sub automation \
  --name nightly --validity 30d --read 'team/*' --control 'team/project'
```

Scopes are repository globs with read, control and admin permissions. Server-wide
administration requires admin on `*/*`. Tokens have issuer/audience checks,
expiry and database-backed revocation. The signing key and database must match
the daemon. Settings in the web interface creates/revokes tokens; the encoded
value is displayed only at creation. The database stores metadata, not the token.

Send `Authorization: Bearer TOKEN` for API writes. An invalid bearer credential
is rejected without falling back to a browser or proxy identity. Bearer clients
do not need CSRF headers. Do not send bearer tokens to browser forms.

## Built-in OIDC

```toml
[auth.oidc]
issuer = "https://id.example.org/oauth2/openid/muros"
client-id = "muros"
client-secret-file = "/run/credentials/murosd.service/oidc-secret"
admin-claim = "build_role"
admin-value = "admin"
```

Register the exact public `api-endpoint` plus `auth/callback` as the redirect URI.
Use the issuer exactly as discovery publishes it, including trailing slashes.
An existing oauth2-proxy client uses a different callback; create a separate
registration or coordinate the change instead of silently repurposing it.

Muros uses authorization code flow, S256 PKCE, a browser-bound nonce and single-use
login state with a ten-minute lifetime. Discovery selects Basic or POST client
authentication. ID-token signature, issuer, audience, authorized party, nonce
and times are checked. Only an exact configured admin value in a string or
string-array claim grants administrator access.

Provider metadata and signing keys are cached for ten minutes and fetched again
when an ID token names a key the cache does not have. Logins and callbacks use
separate pools of eight concurrent requests, and each client address may hold at
most 20 unfinished logins (a finished login frees its place), so a flood of
anonymous login requests cannot lock real users out. Behind a reverse proxy,
list it in `auth.oidc.trusted-proxies` so the limit applies to the browser
address in `X-Forwarded-For` rather than to the proxy.

Sessions survive daemon restarts and expire at the earlier of twelve hours or
ID-token expiry. Role changes apply at the next sign-in or session expiry.
Changing issuer, client ID or claim policy invalidates old sessions. Access,
refresh and ID tokens are not persisted. Logout ends the local Muros session,
not the identity provider's session in other applications.

HTTPS and certificate/hostname verification are required, except for loopback
development URLs. Install private CAs in the system trust store, or configure
a readable `SSL_CERT_FILE` PEM bundle in the service environment. The NixOS
option `security.pki.certificateFiles` can provision trust without TLS bypasses.

## Trusted proxy

```toml
[auth.proxy]
header = "X-Forwarded-Preferred-Username"
groups-header = "X-Forwarded-Groups"
trusted-proxies = ["127.0.0.1", "::1"]
admin-group = "admin"
```

Trust only direct peer IP addresses. The proxy must remove incoming identity
headers and replace them with authenticated values. Forwarded client IP headers
do not establish trust. Groups are comma-separated and matched exactly.
The current proxy identity is checked on every request; a Muros cookie alone
does not authenticate a proxy user.

Mount oauth2-proxy's `/oauth2/start` and `/oauth2/sign_out` endpoints on the same
public origin. Muros login redirects to the start endpoint; logout revokes the
local session and redirects to sign-out. Provider-wide logout is separate.

## Browser writes

`GET /auth/me` returns the identity and bootstraps a session and CSRF token.
Browser API writes require the session cookie, `X-CSRF-Token`, and public Origin
or a same-origin Referer. HTML forms use the `csrf` field and the same origin
checks. `POST /auth/logout` also requires CSRF protection. Configure the correct
public URL and allowed Host names; do not disable these checks to fix a proxy.

