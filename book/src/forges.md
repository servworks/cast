# Forges

Muros itself knows nothing about Gitea or GitHub. `muros-forge` is a separate
program, shipped in the same package, that connects them through the generic
[integration API](integrations.md):

- it receives signed push and pull request webhooks and turns them into
  [triggers](integrations.md#triggers);
- it follows the [event feed](reference.md#event-feed) and writes commit
  statuses: an aggregate `muros` status per run and `muros/JOB` per CI job;
- it acts on `release` [emits](integrations.md#emits): it creates a release
  and can attach the job's artifacts to it.

Polling keeps working without it. Your own service can replace it, using the
same API.

## Setup

Issue an integration token for the repositories it serves:

```sh
murosadm integration add forge --repos 'team/*' --scope trigger,feed
```

Then configure and start it:

```toml
listen = "127.0.0.1:8091"
murosd = "http://127.0.0.1:8090/"
public-url = "https://ci.example.org/"
token-file = "/run/credentials/muros-forge.service/integration"
state-directory = "/var/lib/muros-forge"

[forges.gitea]
kind = "gitea"
origin = "https://git.example.org/"
api-endpoint = "https://git.example.org/api/v1/"
webhook-secret-file = "/run/credentials/muros-forge.service/gitea-hook"
token-file = "/run/credentials/muros-forge.service/gitea-token"
status-context = "muros"
job-statuses = true

[forges.github]
kind = "github"
origin = "https://github.com/"
api-endpoint = "https://api.github.com/"
webhook-secret-file = "/run/credentials/muros-forge.service/github-hook"
token-file = "/run/credentials/muros-forge.service/github-token"
```

On NixOS:

```nix
services.muros-forge = {
  enable = true;
  credentials = {
    integration = "/run/keys/muros-integration";
    gitea-hook = "/run/keys/gitea-hook";
    gitea-token = "/run/keys/gitea-token";
  };
  settings = { /* the TOML above */ };
};
```

- `murosd` is where muros-forge reaches the API; `public-url` (default:
  `murosd`) is the base of the links in commit statuses.
- `state-directory` keeps the feed cursor and which run owns each commit's
  status, so a restart resumes where it stopped. If the cursor has expired, it
  posts the aggregate status of each commit's newest run, then follows the feed
  from its newest event. It also remembers the forge instances it has served:
  an instance added to the configuration first gets the aggregate status of
  each commit's newest run, once.
- Credentials are runtime files outside `/nix/store`, 16 to 4096 bytes, with
  trailing CR/LF removed. They are reread on every use.
- A Muros repository belongs to a forge instance when its registered URL is
  under that instance's `origin`; murosd itself does not know which forge
  hosts a repository.

## Push webhooks

Point JSON push webhooks at `/hooks/gitea` or `/hooks/github` on muros-forge's
`listen` address, through your reverse proxy. Use a different random secret for
each instance. HMAC-SHA256 is checked on the raw body before it is parsed.

The payload never selects a URL to fetch or credentials to use. The repository
named in the payload must map to exactly one Muros registration under the
instance's origin. Branch pushes become `push` triggers and tag pushes `tag`
triggers; deletions and other events are ignored. Muros then checks the ref
against the repository itself, so a forged or stale delivery can't start a build
of anything that isn't really there.

Limits: 1 MiB per body read within three seconds, 64 bodies in flight and eight
deliveries processed at a time; beyond that the answer is 429. Murosd's own
trigger admission bounds still apply.

## Pull requests

Enable pull request events on the same webhook. `opened`, `reopened` and
`synchronize` (Gitea: `synchronized`) become `change` triggers for
`refs/pull/N/head`, with the title and URL as metadata; `closed` becomes
`change.closed`. A pull request from the same repository names its head
branch, but Muros still checks the branch itself and decides
[trust](integrations.md#changes-and-trust). Other actions are ignored.

A job in a pull request run can call
`step.emit("comment", { body = "..." })`; muros-forge posts it as a comment on
the pull request when the job succeeds.

## Commit statuses

| Feed event | Status |
|---|---|
| `run.created` | `muros` pending, "Build is queued" |
| `run.planned` | `muros` pending, "Build is running"; each CI job and recipe `muros/NAME` pending, "Waiting" |
| `job.started` | `muros/NAME` pending, "Running on WORKER" |
| `job.finished` | `muros/NAME` success (succeeded, cached or not needed), failure, or error when cancelled, skipped or interrupted |
| `run.finished` | `muros` success, or failure ("Build failed" or "Build cancelled") |

Set `job-statuses = false` to report only the aggregate status. Use a GitHub
token with commit status write permission (plus contents write for releases),
or a Gitea repository-write token.

The newest run created for a commit owns its statuses; events from an older
run of the same commit are ignored. Deliveries are sequential and at least
once. Server errors, 429 and rate-limit headers (`Retry-After`,
`x-ratelimit-reset`) are retried with backoff of up to ten minutes for as long
as it takes, so an outage delays statuses but never drops the final one. A
rate-limit pause is kept in `state-directory`, so a restart keeps waiting. Other
4xx answers are logged and skipped. Requests never follow redirects, and
errors never include response bodies or tokens.

## Releases

A job that calls

```lua
step.emit("release", { tag = "v1.2.0", body = "notes", artifacts = true })
```

and succeeds makes muros-forge create release `v1.2.0` at the run's commit.
`name`, `draft` and `prerelease` are optional. With `artifacts = true`, each of
the job's artifacts is attached as `NAME.tar`; `artifacts = { "dist" }` attaches
only the listed ones, and an unknown name prevents the release. An artifact
with [nix-linked](recipes.md#portable-artifacts) files also prevents it, unless
the emit sets `nix_linked = true`. Emits from untrusted runs are refused, and
other emit kinds are ignored.

## Badges

Badges belong to Muros, not to an integration:
`GET /badge/{owner}/{name}.svg` shows the latest default-branch state, and
`?branch=release%2Fstable` selects another branch. Labels are fixed, the SVG
contains no executable content, and caching is disabled.
