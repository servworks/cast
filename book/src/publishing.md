# Publishing and retention

Set `publish.attic-endpoint` and `publish.attic-token-file` to enable uploads.
Large NAR uploads use `publish.direct-endpoint` to bypass restrictive proxies.
Tokens must authorize the intended caches. Pins use a separate runtime token
and the deployment's companion pin service, not an upstream atticd feature.

```toml
[publish]
attic-endpoint = "https://cache.example.org/"
direct-endpoint = "https://cache-direct.example.org/"
pin-endpoint = "https://cache.example.org/"
attic-token-file = "/run/credentials/murosd.service/attic-token"
pin-token-file = "/run/credentials/murosd.service/pin-token"
upstream = "https://cache.nixos.org"
default-cache = "packages"
```

Repository overrides come from the evaluated commit's optional root `.muros.lua`.
It is bounded and cannot be a symlink. Without it, a root `flake.nix` builds
`packages` and `checks`, uses the server's default cache and does not pin outputs.
See [configuration](configuration.md) for an override example.
Cache rules and pin exclusions match the final attribute name; rules preserve
array order and stop at the first match. Default-branch outputs alone are eligible
for pins. Pin names and exclusions are selected from the repository config.

Muros streams closure metadata/NARs and uploads only what the upstream cache
lacks. Consumers need both attic and the upstream substituter. Upstream-only
outputs cannot be pinned by a pin service that requires attic-local paths;
exclude them with `cache.no_pin`, rather than uploading the upstream closure
solely to satisfy a pin request.

## Durable publication

Jobs remain building until required publication and post-build work finishes,
but do not occupy remote-build capacity while waiting. The queue stores immutable
named outputs and independent GC roots, attempts, backoff and sanitized errors.
Restart resumes pending work. Job API responses expose the publication state.

Transient failures (connection errors, timeouts, 5xx, 408 and 429 responses,
uncertain upstream answers, and a post-build command that exits non-zero) retry
with backoff up to `publish.max-attempts` (default 10, about 1.8 hours), so a
post-build command can wait for an outside condition by failing until it
holds. Permanent failures stop at once: other 4xx responses, a NAR over 95 MB
without `publish.direct-endpoint`, an output set without a primary `out`, a
missing token, and an invalid cache or pin name. Either way the publication becomes
`failed`, the job fails with `publication failed: …`, its roots are released and
the run finishes; the previous pin stays. An administrator can retry a failed
publication with **Retry publication** on the run page or
`POST /api/v1/publications/{id}/retry`, which resumes post-build commands from
their checkpoint.

Up to `publish.concurrency` publications (default 4) run at once. Two
publications for the same job, or for the same pin name, never run together.

## Repository isolation

A pin belongs to the first repository that publishes it. A publication from any
other repository fails permanently with `pin NAME is owned by OWNER/REPO`, so
one repository's `.muros.lua` or admin cannot repoint another's deployment pin.
Ownership is seeded from existing pins at startup. Global administrators manage
it with `murosadm pin list`, `murosadm pin release NAME` and
`murosadm pin transfer NAME OWNER/REPO`, or through `GET /api/v1/pins`,
`DELETE /api/v1/pins/{key}` and `POST /api/v1/pins/{key}/transfer`.

A repository may publish to any cache the server token can write until a
global administrator restricts it with `muros repo caches OWNER/NAME CACHE…` or
`PUT /api/v1/repos/{owner}/{name}/caches`. Once a list exists, evaluation logs
warn about configured caches outside it, and publishing to one fails
permanently. `GET` on the same path reports the list and whether it is set.

Cancelling stops pending work but cannot undo an accepted upload or pin. Deleting
a repository alone does not discard already queued publication: its own output
roots remain until completion/cancellation. Cancel first when deleting should
also stop publication.

Local generation checks suppress older publication before a pin request. The
existing unversioned remote pin API cannot fence a request it accepts late after
a timeout; strict remote ordering requires server-side generation enforcement.
Do not treat local queue generations as external exactly-once delivery.

## Post-build commands

`build.post-build` is a list of administrator-controlled argv arrays, not shell
strings. Commands run after publishing in the daemon state directory, with the
daemon environment, bounded captured output and a one-hour deadline.

Environment includes `CI_ATTR`, `CI_SYSTEM`, `CI_OUT`, `CI_OUTPUTS` (JSON named
outputs), `CI_PROJECT`, `CI_OWNER`, `CI_REPO_URL`, `CI_BRANCH`, `CI_DEFAULT_BRANCH`,
`CI_REVISION`, `CI_DRV_PATH`, `CI_RUN_ID`, `CI_JOB_ID`, `CI_PUBLICATION_ID` and
`CI_POST_BUILD_INDEX`. Completed commands are checkpointed. A crash may repeat
the current command; use publication ID plus index as an idempotency key.
Command output is not copied into public queue errors.

## Latest-good roots and reuse

The latest successful output set for each repository attribute is rooted.
Failure does not replace those roots. Named outputs are retained together;
startup cleans abandoned generations. Deleting a repository removes these
latest-good roots, separately from independent publication roots.

Matching repository/tree/attribute/system/derivation results can be reused
across branches. Only recognized builder failures are reusable; timeouts,
transport/resource failures and unknown errors are tried again. Failed reuse retains its bounded log and source provenance
and performs no build/publication. Manual restart bypasses failed reuse.
Outputs already available locally or in a cache still take precedence.

