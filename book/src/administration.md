# Administration

## Service and database

Use `services.cast.settings` for TOML values and `services.cast.credentials`
for runtime `LoadCredential` sources. `database.createLocally = true` provisions
a local PostgreSQL database and owner named `cast`, authenticated over its Unix
socket. Otherwise the module uses SQLite under the state directory, in WAL mode
with one writing connection and four read-only ones for pages and listings, so
heavy browsing does not hold up the scheduler.

The service runs as `cast`, with a private runtime directory, restricted writes,
private temporary files, no capabilities and delegated memory control. It needs
Nix, Git, bubblewrap, `nix-eval-jobs` and OpenSSH. Static executables do not bundle
those external programs or a Nix daemon.

The state directory holds the database when using SQLite, worktrees, framed logs
and generated machines data. Persistent Nix roots live at `build.gc-roots`.
Do not delete either directory while builds or publication are active.

Startup applies pending schema migrations transactionally, reconciles builders,
recovers interrupted work and resumes durable queues. You can migrate separately:

```sh
cast admin -f /secure/admin.toml db migrate
```

Back up the database, state and configuration before upgrading. Use SQLite's
backup facility or stop the daemon before copying its database and journal/WAL
files; use a consistent PostgreSQL dump/snapshot for that backend. Preserve
referenced Nix outputs/roots as well as database metadata. Restoring only rows
does not restore missing store paths. Downgrades are not an operator-supported
automatic migration path.

## Builders and credentials

`cast builder check NAME` checks one builder; `cast admin check-builders` checks
all registered builders and returns nonzero when any check fails. Admin checks
use a temporary credential copy and do not rewrite the daemon's machines file.
Host-key candidates are never saved automatically. Verify replacements separately.

Enabled builders need a valid pinned key and a current successful
[execution probe](workers.md). Connectivity checks do not create that evidence.
Each system has an ordered list of
[builders and fallbacks](workers.md#builder-order-and-fallbacks); the global cap
and each builder's job capacity both apply.
The scheduler reconciles database state into the machines file before launching
new work. The NixOS module forces `max-jobs = 0` and `builders-use-substitutes`.

Configuration stores credential references, not token values. Systemd snapshots
`LoadCredential` sources at service start, so restart the service after rotating
those source files. Repository `credentials_ref` identifies a credential in the
service's `CREDENTIALS_DIRECTORY` containing one `Authorization: ...` header.
Do not embed passwords in Git URLs. SSH Git fetches require independently
provisioned SSH authentication and known-hosts configuration; the builder key
is not automatically a repository-fetch key.

## Controls and recovery

- Disabling a repository stops new polling/hook work, not an existing run.
- Cancelling terminates build subprocess groups and pending publication, but
  cannot undo external uploads, pins or statuses already accepted.
- A full run restart re-evaluates the immutable commit. A job restart replaces
  only that attribute and preserves its siblings. Active runs reject restart.
- Lua runs retain their resolved recipe plan across restarts; Nix derivations
  are re-evaluated, but Lua decisions are not recomputed against changed context.
- Manual restarts bypass failed-result reuse. Already available outputs still
  take precedence and are not rebuilt.
- Deleting a repository cancels builds and removes latest-good roots and forge
  status work. Already queued publication has independent roots and survives
  deletion. Cancel first if that publication should stop.
- Forge status delivery is a separate state from the build result. Wait for its
  acknowledgement before deleting a repository if the forge must see cancellation.

Builds have overall and silence deadlines. Evaluation timeout and OOM become
failures. A server stop or crash does not: evaluations it interrupts return to
the queue and are evaluated again, and builds it interrupts record an
`interrupted` attempt and are queued again, so a deploy leaves runs pending
rather than red. A job interrupted three times fails instead of looping.
`build.shutdown-grace` (default `0s`) lets running builds finish before a stop
kills them. The NixOS module sets the unit's `TimeoutStopSec` to the grace plus 30
seconds; elsewhere keep the grace below it. Eligible transport failures receive one build retry;
ordinary failed derivations do not. A cached output that cannot be downloaded
gets one more attempt that tries the cache again and otherwise builds it on a
worker. Publication and forge delivery retry from
their durable queues independently.

## Job secrets

On NixOS set `services.cast.secretsKeyFile` to a runtime file holding 32
random bytes as hex or base64; the module passes it to cast as the systemd
credential `secrets-key` and points `secrets.key-file` at it. Elsewhere set
`secrets.key-file` to such a file yourself. Secrets are
encrypted with ChaCha20-Poly1305, bound to their name and scope, and never
returned by the API.

```sh
printf %s "$TOKEN" | cast secret set DEPLOY_KEY --repo team/project --ref main --ref 'v*'
cast secret list --repo team/project
cast builder policy builder-1 --trusted --label kvm
```

A secret is global or belongs to one repository, and a repository secret
shadows a global one with the same name. `--ref` patterns name the branches and
tags that may use it (a tag build matches its tag, not the branch it is on);
with none, nothing may. Only workers marked `--trusted`
receive secrets. Administrators can also set and delete global secrets on the
Settings page and repository secrets on a repository's Rules page, or on the
server with `cast admin secret set|list|rm`, which reads the value from standard
input.

A repository publishes only to the server's `publish.default-cache` until a
server administrator lists the binary caches it may use, on its Rules page,
with `cast repo caches`, or with `PUT /api/v1/repos/{owner}/{name}/caches`;
`DELETE` on the same path returns it to the default cache.

## Retention

An hourly pass deletes history so the database and `state/logs` stay bounded.
`[retention]` controls it:

- `run-age` (default `90d`): finished runs older than this are deleted with
  their jobs, attempts, observations, manifests and finished publications.
  `0s` disables run deletion.
- `runs-per-repo` (default 50): the newest runs of each repository are kept
  whatever their age.
- The newest run of each branch, active runs and runs whose outputs back
  current latest-good roots are never deleted.
- `orphans` (default `true`): logs that no run, job, attempt or reused failure
  refers to are deleted, including the old logs left behind by a restart.
  A log is only removed once it is sealed, so live logs are safe.
- `feed-age` (default `14d`): [event feed](reference.md#event-feed) entries
  older than this are deleted, except the newest one, so cursors keep working.
- `artifact-age` (default `30d`): the artifacts of CI jobs in runs that
  finished longer ago are deleted, even when the run itself is kept. Job
  outputs stay. `0s` keeps artifacts as long as their run.

`[artifacts]` bounds what jobs store: `max-size` (default `2GiB`) per artifact
and `max-run-size` (default `10GiB`) for all artifacts of one run. A job that
exceeds either fails.

`cast admin gc --dry-run` prints what a pass would delete; `cast admin gc` runs one.

## Diagnostics

Inspect `journalctl -u cast`, `/health`, the run/job API and web log pages.
`/health` checks database reachability, not remote-builder or cache readiness.
Use builder checks and an actual test build for those. Build/evaluation logs
are public; repositories must not print secrets into them.

