# Integrations

Muros knows nothing about Gitea, GitHub or pull requests. An integration is a
separate program that holds a scoped token and translates between a forge, or
any other service, and three generic pieces:

- **triggers** tell Muros that a ref may have moved;
- **the event feed** reports what Muros did;
- **`step.emit`** lets a job ask the integration to act, for example to publish
  a release.

[`muros-forge`](forges.md) is the reference integration for Gitea and GitHub.
A service of your own can replace it or grow out of it.

## Tokens

```sh
murosadm integration add my-service --repos 'team/*' 'tools/cli' --scope trigger,feed
```

This prints a bearer token for the subject `integration:my-service`, valid for
one year (`--validity`). `feed` grants read access to the named repositories.
`trigger` allows sending triggers only; it cannot cancel, restart or dispatch
runs. `register` lets the integration add repositories whose `OWNER/NAME`
matches a pattern through `POST /api/v1/repos`, without server credentials
(`credentials_ref` needs a server administrator). The token is listed and
revoked like any other token.

## Triggers

```text
POST /api/v1/repos/{owner}/{name}/triggers
{ "kind": "push", "ref": "refs/heads/main", "commit": "<sha>" }
{ "kind": "tag",  "ref": "refs/tags/v1.2.0", "commit": "<sha>" }
```

A trigger is only a hint. Muros queues it (HTTP 202) and then reads the
repository's own remote. If `ref` doesn't point at `commit` there, the trigger
is ignored. Otherwise the repository is polled at once, with its usual rules.
A forged trigger can at most make Muros look at a commit that is really in the
repository.

- Refs the repository doesn't build (not the default branch, a branch pattern
  or a tag) answer `{"ignored": true}`.
- The same trigger from the same integration answers `{"duplicate": true}`
  while an earlier copy is still waiting to be handled. Once that copy has been
  handled, a repeat is queued again, so a commit pushed back to a ref is checked
  once more.
- Admission shares the webhook bounds: at most 64 bodies are read at once,
  each within 3 seconds and 64 KiB, then eight requests are handled at a time,
  with 10,000 pending triggers and 100,000 retained receipts. Beyond that the
  answer is 429.
- Polling keeps working without any integration. A trigger only makes a build
  start sooner.

## Changes and trust

A change is a proposed commit, such as a pull request:

```text
POST /api/v1/repos/{owner}/{name}/triggers
{ "kind": "change", "ref": "refs/pull/7/head", "commit": "<sha>",
  "change": { "id": "7", "base_ref": "refs/heads/main",
              "head_ref": "refs/heads/feature", "meta": { "title": "…" } } }
{ "kind": "change.closed", "change": { "id": "7" } }
```

Muros reads `ref` from the repository itself and answers `{"run_id", "action"}`
with `queued` or `existing`. If the ref no longer points at `commit`, the answer
is 202 with `ignored`. `change.closed` cancels the change's active runs.

Muros decides trust itself, and an integration can't raise it:

- **Trusted:** the commit is the head of a branch of the repository or the
  commit a tag points to, which only someone with push access can arrange. The
  run is named after that branch (preferring `head_ref`) or tag, so secret ref
  patterns match it.
- **Untrusted:** anything else, such as a pull request from a fork. The plan
  comes from the base branch's `.muros.lua` and Lua modules, evaluated against
  the change's files, and Lua `run` functions use the same base configuration
  on the worker. Untrusted runs get no secrets, publish nothing, and run CI jobs
  only on workers not marked trusted.

`muros.context.change` is `{ id, base_ref, head_ref, trusted, meta }` for change
runs, and every feed event carries `trusted` and, for changes, `change`. `meta`
holds at most 16 short strings, passed through for Lua and integrations.

## Feed

`GET /api/v1/feed?after=CURSOR&wait=30s` returns events after a cursor. See the
[event feed reference](reference.md#event-feed) for the event kinds and fields.
An integration stores the returned `cursor` after it has handled the events,
and deduplicates by `seq`, because delivery is at least once.

## Emits

A job calls `step.emit("release", { tag = "v1.2.0" })`. When the job succeeds,
the message appears in the feed as an `emit` event with the job's name. The
integration decides what `release` means and does it with its own credentials.
The event lists the job's artifacts in `artifacts`; download one with
`GET /api/v1/jobs/{job_id}/artifacts/{name}`.
