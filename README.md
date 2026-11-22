# muros

Muros builds Nix flakes on remote builders and publishes their results to attic.
`murosd` is the daemon, `murosadm` administers it, and `muros` is the user CLI.

Implementation is in progress. See [the status page](book/src/status.md) for what
works today and what is not implemented yet.

## Commands

The build is `.make.lua`, read by [oslo](https://github.com/termworks/oslo). At an oslo prompt in
this directory `make` is enough; anywhere else it is `oslo make`.

```sh
make                      # the recipes, with what each of them says it does
make build
make run                  # reads server.toml
make test
make test-cli              # executable CLI workflows, watch exit codes and raw logs
make test-import           # snapshot validation and transactional state imports
make test-import-postgres  # importer acceptance on disposable PostgreSQL
make test-import-vm        # imported state through real SSH fetches and remote builds
make docs                  # mdBook and rendered local links in target/book
make verify
make test-nix             # isolated Rust tests, Clippy and fmt through crane
make test-selfhost        # Muros runs those same CI checks on a real SSH builder
make smoke                # daemon + admin + CLI over HTTP
make test-vm              # SQLite and PostgreSQL NixOS VMs
make test-auth            # trusted proxy, sessions, CSRF and crash recovery
make test-oidc-postgres   # OIDC protocol and concurrency on a disposable database
make test-oidc            # real Kanidm, verified TLS and Chromium sign-in
make test-ui              # Chromium pages, forms, SSE and screenshots on SQLite
make test-ui-postgres     # same UI acceptance on disposable PostgreSQL
make test-eval            # sandbox, cache states, and permanent OOM failure
make test-container       # deployment-style container, secret isolation, SSH build
make test-fairness        # nine builds across three repositories, round-robin cap
make test-builders        # pinned SSH and generated machines-file VMs
make test-pipeline        # scheduled remote builds, logs, controls and GC roots
make test-retry           # real cache transport errors and one-retry limit
make test-reuse           # failure reuse, provenance and manual restart bypass
make test-publish-queue   # durable post-build queue, crash recovery and GC roots
make test-publish         # real atticd, pin service, HTTP faults and 96 MB uploads
make verify-static        # static ELF checks and runtime smoke test
make verify-static-aarch64 # release ARM64 package; needs native ARM64 or binfmt
make release --type patch
```

The directory environment is `.env.lua`, loaded when you `cd` here and unloaded when you leave. It
brings up the flake's dev shell and defines `_b`, `_r`, `_t` and `_v` for the commands above.

## Requirements

`.make.lua` and `.env.lua` are read by [oslo](https://github.com/termworks/oslo), which provides
both the `make` task runner and the directory environment. Without it, `make` is whatever is on
your `$PATH` and `.env.lua` is never loaded.

```sh
# at an oslo prompt in this directory
make build

# anywhere else
oslo make build
```

## CLI

```sh
printf %s "$TOKEN" | muros login local https://build.example.org -
muros use local
muros repo add https://example.org/team/project.git --branch main --interval 60s
muros repo list
muros repo disable team/project
muros repo enable team/project
muros repo remove team/project
muros run list team/project --branch main
muros run list                 # registered origin in a checkout; all runs outside one
muros run list --all           # ignore the checkout
muros run show RUN_ID
muros run watch RUN_ID --interval 1s
muros run restart RUN_ID
muros run cancel RUN_ID
muros log JOB_ID --follow
muros log RUN_ID --eval
muros builder add remote --address builder.example.org --user nix-ssh --jobs 4 --systems x86_64-linux
muros builder hostkey remote   # candidate only; verify independently
muros builder add remote --address builder.example.org --systems x86_64-linux --host-key 'ssh-ed25519 VERIFIED_KEY' --enabled
muros builder list
muros builder check remote
muros builder probe remote --system x86_64-linux
muros builder capabilities remote
muros system set aarch64-linux remote
muros system list
muros builder remove remote
muros builder policy remote --trusted --label kvm --slots 2
muros exec test                 # run a job of this checkout locally
muros repo run team/project --input seconds=60
printf %s "$KEY" | muros secret set DEPLOY_KEY --repo team/project --ref main
murosadm -f /etc/murosd.toml check-builders
```

Configuration defaults to `$XDG_CONFIG_HOME/muros/config.toml`, or
`~/.config/muros/config.toml`. `--config`/`MUROS_CONFIG` selects another file;
`--server NAME` overrides the default server for one command. Credential updates
are atomic and mode 0600. Login without a token permits public reads only.

Commands print JSON; show/watch include both the run and its jobs, including
cache status, timestamps, errors and publication details. Watch prints changed
snapshots until a terminal status. Exit codes are **0** for success, **1** for a
failed run, builder check or execution probe, **3** for a cancelled run, **2** for
usage/configuration/HTTP/protocol errors, and **130** for an interrupted client.
Ctrl-C stops watching without cancelling the remote run. Use `run cancel` for
that. Logs are raw bytes, not JSON; a completed log command does not indicate
whether the build succeeded.

Follow mode reads retained history and subsequent SSE updates without a total
request timeout. Untruncated reset snapshots are deduplicated by byte position.
An interrupted connection, retention gap during resynchronization or missing
completion event returns an error rather than silently claiming a complete log;
rerun `muros log JOB_ID` to retrieve available stored output.

Checkout inference reads Git's `origin` and matches its host, path and nonstandard
port to exactly one registered repository, accepting ordinary HTTPS and SSH
spellings. Missing, ambiguous or unregistered origins require an explicit
`owner/name` or `--all`. `builder add` replaces the full builder definition and
system assignments; it remains disabled unless `--enabled` is supplied with a
verified key. `check-builders` checks every registered builder using a temporary
credential copy without rewriting the daemon's machines file or runtime key.

## Build retention

Administrators can use **Build now** on an enabled repository to fetch and build
its current default-branch head immediately, or its latest eligible release in
tag-only mode. An active run is reused; a completed same-event run is restarted.
This does not disable normal polling or bypass
successful Nix caches. The API is `POST /api/v1/repos/{owner}/{name}/trigger`.

Open a repository's **Rules** page for branch/tag include and exclude patterns,
changed-file filters, manual-build permission, flake selection and cache/pinning.
These settings require no repository file. A `.muros.lua` takes precedence when
present. For example, a release-only repository can use:

```lua
muros.trigger = { mode = "tag", branches = { "main" }, tags = { "v*" } }
muros.cache = { pin = true, pin_name = "{name}-{system}" }
muros.recipe { name = "release" }
```

Tag builds use the tagged commit after it is reachable from an allowed branch;
an ordinary untagged push does not build in tag-only mode. See
[repository rules](book/src/recipes.md#repository-trigger-rules) for precedence,
bootstrap behavior, path comparisons and manual overrides.

Muros roots the latest successful outputs for each repository attribute. Failed
builds leave those roots unchanged. Restart recovery removes abandoned generations
and temporary roots; deleting a repository removes its latest-good roots and
cancels its active builds.

Matching repository/tree/attribute/system/derivation results can be reused across
branches, including recognized builder failures. Timeouts, transport/resource
failures and unknown errors are not reused. Reused failures retain the original error and a
copy of the bounded log, with `reused_from` provenance in the job API; they perform
no build or publication. Manual run/job restart bypasses failure reuse, including
after a daemon restart. Already available outputs still take precedence and are
never rebuilt.

## Publishing

Set `publish.attic-endpoint` and `publish.attic-token-file` to enable uploads.
Large uploads require `publish.direct-endpoint`. Pins use the independent
`publish.pin-endpoint` (or the attic endpoint) and `publish.pin-token-file`.
Repository cache rules and pin selection come from the evaluated commit.
Rules are applied in Lua array order. Consumers should configure both attic and
the upstream substituter: attic intentionally holds only the non-upstream paths.
The pin service accepts paths stored in attic, so use `cache.no_pin` for
upstream-only attributes. Muros does not upload upstream closures just to satisfy
a pin request.

Successful builds stay pending while publishing retries with bounded backoff.
The queue retains immutable outputs and GC roots across daemon restarts; pending
publishing does not occupy a remote build slot. Job API responses include the
publication phase, attempts and last error. Cancelling a run cancels pending
publication; it cannot undo uploads or pins already accepted by the remote service.
Already queued publication survives repository deletion with its own output roots.
Cancel the run before deleting the repository if that work should stop too.

`build.post-build` contains administrator-supplied argv arrays, executed after
publishing. Commands receive `CI_ATTR`, `CI_SYSTEM`, `CI_OUT`, `CI_OUTPUTS` (a JSON
output-name map), `CI_PROJECT`, `CI_OWNER`, `CI_REPO_URL`, `CI_BRANCH`,
`CI_DEFAULT_BRANCH`, `CI_REVISION`, `CI_DRV_PATH`, `CI_RUN_ID`, `CI_JOB_ID`,
`CI_PUBLICATION_ID` and `CI_POST_BUILD_INDEX`. They run in the daemon state
directory with its environment, a one-hour deadline and bounded captured output.
Completed commands are checkpointed. A crash can repeat the current command;
use the publication ID plus command index as an idempotency key. Command output
is not exposed in public queue errors.

Tests cover the durable queue and real atticd with the deployment pin handler,
HTTP faults, signed consumer restoration, and a 96 MB direct upload. Upstream
filtering uses a deterministic local binary-cache mirror, not the live service.

## Web interface

Open the daemon's public URL for repositories and their latest runs. Repository
pages list runs; run pages show jobs, cache state, durations, publication errors
and failure-reuse provenance. Build and evaluation logs stream over SSE, with a
stored-log link when JavaScript is unavailable. Live text is bounded to about
two million characters; the stored log follows the configured server retention cap.

Anonymous and non-admin visitors are read-only. Signed-in administrators can
add, enable, disable and remove repositories; cancel or restart runs and jobs;
manage builders and system assignments; check connectivity; and fetch candidate
host keys. A fetched key is never trusted automatically: verify it independently
before saving it. Settings provides scoped token creation and revocation. Token
values are shown only on creation; only metadata is stored. Daemon configuration
remains in TOML, not editable through the browser.

Forms work without JavaScript and require a browser session, CSRF token and
same-origin submission. Bearer credentials remain for API clients, not forms.
The layout follows the pinned cache UI's tinted surfaces and typography with a
fixed accent, system light/dark preference, and a Muros wall mark.

`nix develop -c oslo make test-ui` runs real Chromium workflows on a disposable
SQLite fixture and writes desktop/narrow captures to `target/ui-captures/`.
`nix develop -c oslo make test-ui-postgres` repeats HTTP and browser checks on a
disposable PostgreSQL cluster. These fixtures exercise trusted-proxy identities;
`make test-oidc` separately tests sign-in through a real Kanidm instance.

## Built-in OIDC authentication

Use `[auth.oidc]` to sign in directly through Kanidm or another OpenID Connect
provider, without an authentication proxy:

```toml
[auth.oidc]
issuer = "https://id.example.org/oauth2/openid/muros"
client-id = "muros"
client-secret-file = "/run/credentials/murosd.service/oidc-secret"
admin-claim = "build_role"
admin-value = "admin"
```

Register the exact `${api-endpoint}auth/callback` URI with the provider. Existing
oauth2-proxy clients registered for `/oauth2/callback` need a separate registration
or an explicitly coordinated callback change. Keep the issuer exactly as the
provider publishes it, including any trailing slash. Both the public endpoint
and provider endpoints require HTTPS, except for loopback development addresses.

HTTPS clients trust bundled public roots and administrator-installed native roots.
For a private CA, install its certificate in the service's system trust store or
set `SSL_CERT_FILE` to a readable PEM bundle in the daemon's environment. On
NixOS, use `security.pki.certificateFiles` or
`systemd.services.murosd.environment.SSL_CERT_FILE`. Certificate and hostname
verification remain enabled; there is no insecure OIDC mode.

`/auth/login` starts authorization-code sign-in with S256 PKCE and the `openid`
and `profile` scopes. Provider discovery selects Basic or POST client-secret
authentication. Signature, issuer, audience, authorized party, nonce and token
times are checked before accepting claims. Only an exact configured admin value
in a string or string-array claim grants write access; other users are read-only.

Login state is browser-bound, single-use and expires after ten minutes. Sessions
survive daemon restarts and expire at the earlier of twelve hours or ID-token
expiry. Provider role changes take effect on the next sign-in or session expiry;
changing issuer, client ID or local claim policy invalidates existing sessions.
Access, refresh and ID tokens are not stored. Browser writes use the same cookie,
CSRF token and origin checks as proxy authentication below.

`POST /auth/logout` with a valid form `csrf` field ends the Muros session. It does
not log the user out of other applications or end the provider's session.

Protocol tests use an HTTP provider fixture with real ES256 signatures, PKCE
validation, key rotation and negative cases. `nix develop -c oslo make test-oidc`
uses real Kanidm 1.9.2, PostgreSQL, Nginx and Chromium in a disposable NixOS VM.
It tests private-CA TLS without certificate bypasses, S256 sign-in, admin and
reader permissions, denied access, callback replay, session recovery after
SIGKILL, rotation, role changes on reauthentication and local logout. Screenshots
and `acceptance.json` are saved under `kanidm-captures/` in the Nix test output.
The fixture uses synthetic credentials and does not modify a live identity server.

## Proxy authentication

Configure `[auth.proxy]` instead of `[auth.oidc]` when using an authentication
proxy. The public `api-endpoint` must use HTTPS; HTTP is allowed only on loopback.

```toml
[auth.proxy]
header = "X-Forwarded-Preferred-Username"
groups-header = "X-Forwarded-Groups"
trusted-proxies = ["127.0.0.1", "::1"]
admin-group = "admin"
```

Trust only the direct reverse proxy's IP addresses. It must remove incoming
identity/group headers and set them from its authenticated session. Muros ignores
forwarded address headers when deciding trust. Groups are comma-separated; only
an exact `admin-group` match permits writes. Anonymous and other users remain
read-only. Current proxy headers are checked on every request: a Muros cookie
alone never authenticates a proxy user.

`GET /auth/me` returns the current identity and bootstraps a 12-hour browser
session with a CSRF token. Browser API mutations require that cookie,
`X-CSRF-Token`, and the configured public Origin (or a same-origin Referer).
Bearer-token clients do not need cookies or CSRF headers. An invalid bearer
credential is rejected without falling back to proxy authentication.

`GET /auth/login` uses the default oauth2-proxy `/oauth2/start` endpoint, or
rotates an already authenticated user's Muros session. `POST /auth/logout`
accepts a form `csrf` field, revokes the local session and redirects to
`/oauth2/sign_out`. Mount these proxy endpoints on the same public origin.
This clears the proxy session, not the identity provider's session; provider
sign-out must be configured separately ([oauth2-proxy endpoints](https://oauth2-proxy.github.io/oauth2-proxy/features/endpoints/)).

Successful sign-in redirects to the repository page at `/`.

## Integrations, forges and badges

Muros has no Gitea or GitHub code. Integrations use three generic pieces:
`POST /api/v1/repos/{owner}/{name}/triggers` hints that a ref moved (Muros
verifies it against the repository itself), `GET /api/v1/feed` reports run and
job lifecycle events, and `step.emit` lets a job ask the integration to act.
`murosadm integration add NAME --repos 'team/*'` issues a scoped token. See
[Integrations](book/src/integrations.md).

`muros-forge`, shipped in the same package and as `services.muros-forge`, is
the reference integration: signed Gitea/GitHub push webhooks become triggers,
the feed becomes an aggregate `muros` commit status plus `muros/JOB` per CI
job, and `release` emits create releases with the job's artifacts. See
[Forges](book/src/forges.md). Polling needs no integration at all.

`GET /badge/{owner}/{name}.svg` returns the latest default-branch build state;
`?branch=release%2Fstable` selects another branch. The SVG uses fixed labels,
has no executable content and is served without caching.

`nix develop -c oslo make test-forge` runs muros-forge against an in-process
murosd and a fake forge; `test-forge-vm` uses a real Gitea, a remote worker and
PostgreSQL; `test-forge-browser` renders badge states in Chromium.

## Migration and documentation

`murosadm import-state STATE_DIR --dry-run` validates the deployment wrapper's
`repos.json` and `builders.json` without opening a database. Apply with
`murosadm -f ADMIN_CONFIG import-state STATE_DIR` against a stopped, backed-up
target. Registrations and assignments import transactionally; equal data is
unchanged and conflicts roll back the import. Repositories are staged disabled,
unpinned builders stay disabled, and credentials/history are not migrated.

Read the [migration guide](book/src/migration.md) before activation. The
[book](book/src/index.md) includes a remote-build tutorial, administration,
authentication, publication, forges and CLI/configuration reference. Build it
with `nix develop -c oslo make docs` or `nix build .#book`.

## Self-hosted CI

The root `.muros.lua` registers a `build` recipe selecting `artifacts.x86_64-linux`:
one native package containing `muros`, `murosd` and `murosadm`, and `fmt`,
`clippy` and `test` jobs in the `.#ci` shell with a cargo cache. Pushes to `main`
and `develop` run them. A `v*` tag also builds the static packages for
`x86_64-linux` and `aarch64-linux`, runs `tests/check-static.sh` and
`tests/smoke.sh` on a worker of each system, and has a `release` job emit a
release with `muros-linux-amd64` and `muros-linux-arm64` artifacts, which
[`muros-forge`](book/src/forges.md) attaches to the forge release. Publication
uses the server's default cache (`packages` unless configured).

`oslo make test-nix` runs the separate `ci.x86_64-linux` crane tests, Clippy and
formatting checks. `oslo make test-selfhost` installs
`integration-tests/selfhost.muros.lua` only at the root of its disposable Git
fixture, with the unmodified repository under `source/`. That
recipe runs the same three checks through a disposable Muros server and SSH
builder after removing the check outputs, then verifies publication to the
fixture's `muros-ci` cache in a real atticd. `oslo make test-selfhost-jobs` runs
them as CI jobs instead, in the `.#ci` shell on a job worker, with cargo offline
against the vendored crates of `cargoVendor.x86_64-linux`.
Registering this repository on a persistent CI service is a separate operator action.

## Lua recipes

Repository-root `.muros.lua` files use upstream [Luna](https://github.com/onix-os/luna)
to select named Nix recipes with ordinary Lua conditions and reusable modules.

```lua
local muros = require("muros")
if muros.files.exists("Cargo.toml") then
    muros.recipe { name = "rust", attribute = "checks" }
end
```

Lua selects work; Nix still defines and builds derivations. Scripts run in an
isolated, resource-bounded worker with repository-only file helpers. Ordinary
root `flake.nix` repositories automatically discover `packages` and `checks`
without configuration. Explicit `attribute` settings keep their existing selection.
Optional `.muros.lua` overrides inference for subfolders, targets, conditions and
cache settings. Invalid Lua fails rather than falling back; a repository with
neither file fails clearly. TOML and alternate Lua filenames are not supported.
`murosadm check-recipes PATH` prints the
resolved plan without opening a server database or starting builds.
See [Lua recipes](book/src/recipes.md) for context, modules and limits.
`muros run manifests RUN_ID` shows append-only evaluation snapshots: selected
jobs, derivation aliases, named outputs, input-lock fingerprints, declared builder
candidates and blocking reasons. See [job discovery](book/src/discovery.md).

## Name

**Muros** is an Albanian verb meaning to wall in or wall up—to enclose or close
something with masonry. Figuratively, it can mean to fix something firmly in
memory or preserve it unchanged. The project name draws on that sense of building
something solid and keeping it. See the [Albanian dictionary entry](https://fjale.al/muros).
