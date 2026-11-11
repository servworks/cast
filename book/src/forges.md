# Forges

Polling is always available. Webhooks add a signed change source; commit statuses
report an aggregate run result. Neither requires the other.

Register with `muros repo add URL --forge github` or `--forge gitea`, then configure
an instance matching the actual remote. Local owner/name aliases are allowed.

With the instance credentials, repository registration and push hook configured,
commit a root [`.muros.lua`](recipes.md) to select Nix recipes. Muros runs the
recipes and reports an aggregate commit status with a link to its run page.
This is an external CI integration, not a Gitea Actions runner: Gitea does not
read the Lua file, and logs remain in Muros rather than the Actions tab. No
Actions YAML is needed for this integration. Pull-request events, tags, generic
command jobs and repository-defined deployment workflows are not supported.

```toml
[forges.github]
kind = "github"
origin = "https://github.com/"
api-endpoint = "https://api.github.com/"
webhook-secret-file = "/run/credentials/murosd.service/github-hook"
token-file = "/run/credentials/murosd.service/github-token"
status-context = "muros"

[forges.gitea]
kind = "gitea"
origin = "https://git.example.org/"
api-endpoint = "https://git.example.org/api/v1/"
webhook-secret-file = "/run/credentials/murosd.service/gitea-hook"
token-file = "/run/credentials/murosd.service/gitea-token"
status-context = "muros"
```

Use absolute runtime credential paths outside `/nix/store`. Values must be at
least 16 bytes; files are limited to 4096 bytes with trailing CR/LF removed.
Status tokens must be printable ASCII without spaces. Each attempt rereads its
file; systemd credential-source changes still need a service restart.

## Push delivery

Configure JSON push hooks at the public `/api/v1/hooks/github` or
`/api/v1/hooks/gitea`. Any authentication proxy must pass those paths through.
Muros verifies HMAC-SHA256 on raw bytes before decoding JSON, using each forge's
header conventions. Use a different random secret for each configured instance.

Only a unique enabled registration is eligible. Payload URLs do not select
credentials, clone sources or API endpoints. Tags/deletions are ignored. Default
branches and repository branch globs are accepted. The worker reads the actual
registered remote's current head; polling and webhook observations serialize
per repository. Polling covers missed or obsolete deliveries.

HTTP 202 follows durable admission, not completion. Authenticated duplicate
deliveries do not duplicate runs. Reusing a retained delivery ID with a different
body is rejected. Pending work survives restart; fetch errors retry with backoff.
Limits: 1 MiB/body, ten seconds/body read, eight receivers, 10,000 pending
deliveries and 100,000 retained receipts. Completed receipt digests expire seven
days after receipt; pending work is not discarded. Capacity exhaustion is 429.

## Status delivery

Omit `token-file` for hook-only use; omit `webhook-secret-file` for statuses with
polling. Only one status-enabled instance may match a source. Use a GitHub token
with Commit statuses write permission, or a Gitea repository-write token.

Queued/evaluating/building phases share `pending`; success reports `success`;
failure and cancellation report `failure`, with different descriptions. Fast
runs may supersede pending before it is transmitted. Reports link to run pages.
These are aggregate commit statuses, not per-attribute checks or Check Runs.

Lifecycle mutations and desired reports commit in one transaction. One outbox
row per configured source/commit/context belongs to the most recently enqueued
or manually restarted run. Older completion cannot reclaim ownership. Generation
checks prevent stale acknowledgements/retry errors from changing newer local
state. Startup preserves ownership and backfills absent reports.

The single dispatcher uses only the configured endpoint, verified TLS and no
redirects. Credential reads have a five-second timeout; requests have a
twenty-second timeout and successful bodies a 64 KiB cap. Errors omit remote
bodies and tokens. Retry-After and exhausted GitHub rate limits impose durable
provider-wide cooldowns, capped at one day.

Delivery is at least once. Lost acknowledgements may duplicate external statuses;
an old timed-out request accepted late by the forge cannot be fenced by local
generations. Disabling polling does not suppress existing reports. Deleting a
repository discards its status queue: cancel and wait for acknowledgement first
if a terminal report must reach the forge.

Run pages and `GET /api/v1/runs/{id}/forge-status` distinguish build result from
delivery state. An empty list can mean unconfigured reporting or another run
owns that commit/context. Changing endpoint/context/source invalidates old work.

## Badges

`GET /badge/{owner}/{name}.svg` shows the latest default-branch state.
`?branch=release%2Fstable` selects another branch. Use local registration names.
Labels are fixed, the SVG contains no executable content, and caching is disabled.
Disabled repositories and branches with no runs have explicit states.

