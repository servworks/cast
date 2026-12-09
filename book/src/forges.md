# Forges

Cast itself knows nothing about Gitea or GitHub. `cast-forge` is a separate
program, shipped in the same package, that connects them through the generic
[integration API](integrations.md):

- it receives signed push and pull request webhooks and turns them into
  [triggers](integrations.md#triggers);
- it follows the [event feed](reference.md#event-feed) and writes commit
  statuses: an aggregate `cast` status per run and `cast/JOB` per CI job;
- it acts on `release` [emits](integrations.md#emits): it creates a release
  and can attach the job's artifacts to it.

Polling keeps working without it. Your own service can replace it, using the
same API.

## Setup

Issue an integration token for the repositories it serves:

```sh
castadm integration add forge --repos 'team/*' --scope trigger,feed
```

Then configure and start it:

```toml
listen = "127.0.0.1:8091"
castd = "http://127.0.0.1:8090/"
public-url = "https://ci.example.org/"
token-file = "/run/credentials/cast-forge.service/integration"
state-directory = "/var/lib/cast-forge"

[forges.gitea]
kind = "gitea"
origin = "https://git.example.org/"
api-endpoint = "https://git.example.org/api/v1/"
webhook-secret-file = "/run/credentials/cast-forge.service/gitea-hook"
token-file = "/run/credentials/cast-forge.service/gitea-token"
status-context = "cast"
job-statuses = true

[forges.github]
kind = "github"
origin = "https://github.com/"
api-endpoint = "https://api.github.com/"
webhook-secret-file = "/run/credentials/cast-forge.service/github-hook"
token-file = "/run/credentials/cast-forge.service/github-token"
```

On NixOS:

```nix
services.cast-forge = {
  enable = true;
  credentials = {
    integration = "/run/keys/cast-integration";
    gitea-hook = "/run/keys/gitea-hook";
    gitea-token = "/run/keys/gitea-token";
  };
  settings = { /* the TOML above */ };
};
```

- `castd` is where cast-forge reaches the API; `public-url` (default:
  `castd`) is the base of the links in commit statuses.
- `state-directory` keeps the feed cursor and which run owns each commit's
  status, so a restart resumes where it stopped. If the cursor has expired, it
  posts the aggregate status of each commit's newest run, then follows the feed
  from its newest event. It also remembers the forge instances it has served:
  an instance added to the configuration first gets the aggregate status of
  each commit's newest run, once.
- Credentials are runtime files outside `/nix/store`, 16 to 4096 bytes, with
  trailing CR/LF removed. They are reread on every use.
- A Cast repository belongs to a forge instance when its registered URL is
  under that instance's `origin`; castd itself does not know which forge
  hosts a repository.

## Push webhooks

Point JSON push webhooks at `/hooks/gitea` or `/hooks/github` on cast-forge's
`listen` address, through your reverse proxy. Use a different random secret for
each instance. HMAC-SHA256 is checked on the raw body before it is parsed.

The payload never selects a URL to fetch or credentials to use. The repository
named in the payload must map to exactly one Cast registration under the
instance's origin. Branch pushes become `push` triggers and tag pushes `tag`
triggers; deletions and other events are ignored. Cast then checks the ref
against the repository itself, so a forged or stale delivery can't start a build
of anything that isn't really there.

Limits: 1 MiB per body read within three seconds, 64 bodies in flight and eight
deliveries processed at a time; beyond that the answer is 429. Castd's own
trigger admission bounds still apply.

## Pull requests

Enable pull request events on the same webhook. `opened`, `reopened` and
`synchronize` (Gitea: `synchronized`) become `change` triggers for
`refs/pull/N/head`, with the title and URL as metadata; `closed` becomes
`change.closed`. A pull request from the same repository names its head
branch, but Cast still checks the branch itself and decides
[trust](integrations.md#changes-and-trust). Other actions are ignored.

A job in a pull request run can call
`step.emit("comment", { body = "..." })`; cast-forge posts it as a comment on
the pull request when the job succeeds.

## Commit statuses

| Feed event | Status |
|---|---|
| `run.created` | `cast` pending, "Build is queued" |
| `run.planned` | `cast` pending, "Build is running"; each CI job and recipe `cast/NAME` pending, "Waiting" |
| `job.started` | `cast/NAME` pending, "Running on WORKER" |
| `job.finished` | `cast/NAME` success (succeeded, cached or not needed), failure, or error when cancelled, skipped or interrupted |
| `run.finished` | `cast` success, or failure ("Build failed" or "Build cancelled") |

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

and succeeds makes cast-forge create release `v1.2.0` at the run's commit.
`name`, `draft` and `prerelease` are optional. With `artifacts = true`, each of
the job's artifacts is attached as `NAME.tar`; `artifacts = { "dist" }` attaches
only the listed ones, and an unknown name prevents the release. An artifact
with [nix-linked](recipes.md#portable-artifacts) files also prevents it, unless
the emit sets `nix_linked = true`. Emits from untrusted runs are refused, and
other emit kinds are ignored.

## Badges

Badges belong to Cast, not to an integration:
`GET /badge/{owner}/{name}.svg` shows the latest default-branch state, and
`?branch=release%2Fstable` selects another branch. Labels are fixed, the SVG
contains no executable content, and caching is disabled.
