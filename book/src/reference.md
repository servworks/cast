# Reference

## CLI

`muros --help` and subcommand `--help` describe current arguments. Configuration
defaults to `$XDG_CONFIG_HOME/muros/config.toml`, falling back to
`~/.config/muros/config.toml`. Use `--config`/`MUROS_CONFIG` to select another file
or `--server NAME` to override the default server. Credential writes are atomic
and mode 0600. Login without a token permits anonymous reads.

```text
muros login NAME URL [TOKEN|-] [--insecure-http]   # no token: MUROS_TOKEN, else a hidden prompt
muros use NAME
muros health
muros repo add URL [--owner OWNER] [--name NAME] [--branch main]
  [--interval 60s] [--credentials-ref NAME]
muros repo list|enable OWNER/NAME|disable OWNER/NAME|remove OWNER/NAME
muros repo run OWNER/NAME [--input NAME=VALUE]...
muros repo caches OWNER/NAME [CACHE...]
muros exec JOB [--event push|tag|manual|schedule] [--tag TAG]
  [--input NAME=VALUE]... [--secret NAME=VALUE|NAME=@FILE]... [--only] [--no-sandbox]
muros secret set NAME [--repo OWNER/NAME] [--ref PATTERN]...   (value on stdin)
muros secret list|rm NAME [--repo OWNER/NAME]
muros builder policy NAME [--trusted] [--label LABEL]... [--slots N]
muros builder probe-jobs NAME
muros run list [OWNER/NAME] [--branch BRANCH] [--all]
muros run show|watch|restart|cancel RUN_ID
muros run manifests RUN_ID
muros artifact list JOB_ID
muros artifact get JOB_ID NAME [--output FILE]
muros job restart JOB_ID
muros job attempts JOB_ID
muros job observations ATTEMPT_ID [--after SEQUENCE] [--limit 1000]
muros log JOB_ID [--follow]
muros log RUN_ID --eval [--follow]
muros builder list|check NAME|hostkey NAME|remove NAME
muros builder inspect NAME
muros builder capabilities NAME
muros builder probe NAME --system SYSTEM [--emulated-on NATIVE_SYSTEM] [--no-wait]
muros builder cancel-probe NAME --system SYSTEM
muros builder add NAME --address HOST[:PORT] [--user nix-ssh] [--jobs 4]
  [--speed 1] [--systems SYSTEM,...] [--features FEATURE,...]
  [--host-key 'ALGORITHM BASE64'] [--enabled]
muros system list
muros system set SYSTEM BUILDER
murosadm -f CONFIG make-token --sub SUBJECT [--validity 1y] [--name NAME]
  [--read PATTERN] [--control PATTERN] [--admin PATTERN]
murosadm -f CONFIG integration add NAME --repos PATTERN... [--scope trigger,feed,register]
murosadm -f CONFIG secret set NAME [--repo OWNER/NAME] [--ref PATTERN]... < VALUE
murosadm -f CONFIG secret list [--repo OWNER/NAME]
murosadm -f CONFIG secret rm NAME [--repo OWNER/NAME]
murosadm -f CONFIG gc [--dry-run]
murosadm -f CONFIG db migrate
murosadm -f CONFIG check-builders
murosadm -f CONFIG check-recipes [WORKTREE] [--branch B] [--default-branch B] [--repo OWNER/NAME]
murosadm -f CONFIG import-state STATE_DIR [--dry-run]
```

These are compact synopsis alternatives, not literal pipe-separated commands.
`repo add` currently expects an absolute URL; use `ssh://` for new CLI
registrations. Imports retain legacy SCP-style URLs. Inside a checkout, `run
list` without a repository matches `origin` to exactly one registered source.
Outside a checkout it lists recent runs. Use `--all` to ignore the checkout.

Commands print JSON; show/watch include run and job state. Watch prints changed
snapshots until terminal. `--interval` accepts 100ms through 60s (default 1s).
Ctrl-C stops the client, not the remote run. Use `run cancel` to cancel work.

| Exit | Meaning |
| --- | --- |
| 0 | Successful command or successful watched run |
| 1 | Failed watched run, builder check, inspection or execution probe |
| 2 | Usage, configuration, HTTP or protocol failure |
| 3 | Cancelled watched run |
| 130 | Interrupted client |

Logs are raw bytes. Follow mode combines retained history and SSE, deduplicating
untruncated reset snapshots by byte position. A retention gap, dropped stream or
missing completion event fails instead of claiming a complete log. Read the
stored log again to retrieve what remains. Log-command success is not build success.

## HTTP

The API is rooted at `/api/v1`. Run/job history is public; worker capability
evidence requires administrator identity. Writes require appropriate bearer or
browser identity. Browser writes additionally require CSRF/origin
checks. `allowed-hosts` is checked on requests, including health probes.

| Resource | Operations |
| --- | --- |
| `/health`, `/api/v1/health` | GET database health/version |
| `/repos` | GET registrations, POST add |
| `/repos/{owner}/{name}` | GET, PATCH settings, DELETE |
| `/repos/{owner}/{name}/runs` | GET recent runs, optional branch query |
| `/repos/{owner}/{name}/settings` | GET effective/UI configuration; PUT validated UI defaults (admin) |
| `/repos/{owner}/{name}/trigger` | POST build the default-branch head or eligible tag |
| `/runs` | GET up to 100 recent runs, optional branch query |
| `/runs/{id}`, `/runs/{id}/jobs` | GET run and job metadata |
| `/runs/{id}/manifests` | GET immutable evaluation snapshots |
| `/jobs/{id}/attempts` | GET execution-attempt history |
| `/attempts/{id}/observations` | GET observations, optional `after` sequence and `limit` (1–1000) |
| `/runs/{id}/restart`, `/runs/{id}/cancel` | POST controls |
| `/jobs/{id}/restart` | POST single-attribute restart |
| `/publications/{id}/retry` | POST requeue a failed publication |
| `/jobs/{id}/log`, `/runs/{id}/log` | GET raw build/evaluation logs, streamed frame by frame |
| `/jobs/{id}/log/stream`, `/runs/{id}/log/stream` | GET SSE build/evaluation logs |
| `/jobs/{id}/artifacts` | GET a CI job's artifacts: `name`, `size`, `files` and `nix_linked` paths |
| `/jobs/{id}/artifacts/{name}` | GET one artifact as a tar archive |
| `/repos/{owner}/{name}/dispatch` | POST start a default-branch run with `muros.input` values (control) |
| `/repos/{owner}/{name}/triggers` | POST a push or tag hint from an [integration](integrations.md) (control) |
| `/repos/{owner}/{name}/caches` | GET, PUT the caches a repository may publish to (default: `publish.default-cache`); DELETE resets to the default (admin) |
| `/pins`, `/pins/{key}`, `/pins/{key}/transfer` | GET pin owners, DELETE, POST transfer (admin) |
| `/secrets`, `/secrets/{name}` | GET names, PUT `{value, refs}`, DELETE server-wide secrets (admin) |
| `/repos/{owner}/{name}/secrets`, `.../secrets/{name}` | The same for one repository (repository admin) |
| `/feed` | GET events after a cursor; see [the event feed](#event-feed) |
| `/builders` | GET, POST create/replace |
| `/builders/{name}` | DELETE |
| `/builders/{name}/policy` | GET `{trusted, labels, slots, job_probe}`, PUT `{trusted, labels, slots}`; only trusted workers receive secrets (admin) |
| `/builders/{name}/job-probe` | POST run the job probe now and return its result (admin) |
| `/builders/{name}/check`, `/builders/{name}/hostkey` | POST check/candidate |
| `/builders/{name}/inspect` | POST read-only worker profile and host resource inspection (admin) |
| `/builders/{name}/capabilities` | GET declared/verified capabilities (admin) |
| `/builders/{name}/probe` | POST queue explicit execution probe (admin) |
| `/builders/{name}/probe/{system}/cancel` | POST cancel the system's pending/running probe (admin) |
| `/systems`, `/systems/{system}` | GET list, PUT assignment |

With `ui.public-infrastructure = false`, anonymous requests to `/builders` and
`/repos` (API and pages) omit builder addresses, SSH users, host keys and check
errors, and repository `added_by` and `credentials_ref`. Signed-in users still
see them. The default, `true`, keeps today's public view.

Log reads, raw and SSE together, are limited to `api.max-log-streams` at once
(default 32) and return 429 beyond that. Signed-in administrators fall back to a
separate pool of `api.admin-log-streams` (default 4), so they are never locked out.
`Build now` on enabled repository cards/pages invokes the trigger endpoint.
It resolves the configured remote, not a caller-supplied URL or revision. New
events are queued immediately; an active run is reused. If that event already
finished, it restarts the existing run, retaining its build number, with the same
job replacement behavior as Restart. Manual triggers retry cached failures but
still reuse successful Nix outputs. Disabled repositories must be enabled first.
The endpoint requires repository control permission; browser requests also need
the existing session, CSRF and origin checks.
In tag-only mode it selects the newest matching tag on the registered branch,
not an untagged HEAD. Manual requests bypass changed-path filters, but respect
branch/tag selection and `trigger.manual`. Build now refreshes the recipe plan;
ordinary Restart retains its existing persisted-plan behavior. A run's `trigger`
metadata identifies its tag, manual origin and policy source commit.

The web interface exposes stored/live log links and individual-job restart forms.
Repository URL passwords are rejected; credentials are runtime references.
HTTP errors include 401 for missing/invalid identity, 403 for insufficient
permission/invalid CSRF, 404 for absent resources, 409 for conflicts, and 429 for
hook capacity. Do not interpret HTTP health as a successful remote build.


## Event feed

`GET /api/v1/feed?after=CURSOR&limit=N&wait=30s` returns events in order:

```json
{ "events": [ { "seq": 42, "kind": "emit", "repo": "team/project", "run": "…",
                "ref": "main", "commit": "…", "created_at": 1794844800000,
                "job": "release", "event": "release", "data": { "tag": "v1" } } ],
  "cursor": 42 }
```

- A signed-in identity is required, and each caller only sees events of the
  repositories its token can read.
- Pass the returned `cursor` as `after` next time. Delivery is at least once:
  store the cursor after handling events and deduplicate by `seq`.
- `wait` (at most 60s) holds the request until an event arrives. `limit` is
  1 to 1000 and defaults to 500.
- Events are kept for `retention.feed-age` (default 14 days). A cursor older
  than that gets `410 Gone` with the newest `cursor` in the body: resynchronise
  from `/api/v1/runs`, then continue from that cursor.
- Every event carries `repo`, `run`, `ref`, `commit`, `trusted` and `url`, the
  page of its run or job, plus `change` for change runs. The kinds are:

  | Kind | When | Extra fields |
  |---|---|---|
  | `run.created` | a run is queued, or requeued by a restart | `status` |
  | `run.planned` | evaluation finished and building starts | `recipes`, `jobs` (`name`, `needs`, `when`, `optional`) |
  | `job.started` | a CI job was handed to a worker, or a recipe's first build started | `job`, `type`, `job_id` (jobs), `worker` |
  | `job.finished` | a CI job ended, or all builds of a recipe did | `job`, `type`, `job_id` (jobs), `status`, `result`, `error`, `builds` (recipes) |
  | `run.finished` | the run ended | `status` (`succeeded`, `failed`, `cancelled`), `error` |
  | `emit` | a job that called `step.emit` succeeded | `job`, `job_id`, `event`, `data`, `artifacts` |

- `type` is `job` for a CI job and `recipe` for a recipe, whose events sum up
  its builds. `result` is `success`, `failure`, `cancelled`, `skipped` (the
  reason is in `error`) or `interrupted`; `status` is the stored state, such as
  `succeeded`, `unneeded` or `cached`. A cancelled or superseded run announces
  each job and recipe it stopped, CI jobs as `cancelled`.
- `emit` events come from [`step.emit`](recipes.md#run-functions). Muros
  doesn't interpret them; an integration acts on the kinds it knows.
  `artifacts` lists the job's stored artifacts (`name`, `size`, `files`,
  `nix_linked`, and `url`, which downloads it with a token that can read the
  repository).
