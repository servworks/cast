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
one year (`--validity`). `feed` grants read access to the named repositories;
`trigger` grants control, which also allows restarting and cancelling runs.
The token is listed and revoked like any other token.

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
- The same trigger from the same integration is deduplicated and answers
  `{"duplicate": true}`.
- Admission shares the webhook bounds: eight requests at a time, 10,000
  pending triggers and 100,000 retained receipts. Beyond that the answer is 429.
- Polling keeps working without any integration. A trigger only makes a build
  start sooner.

## Feed

`GET /api/v1/feed?after=CURSOR&wait=30s` returns events after a cursor. See the
[event feed reference](reference.md#event-feed) for the event kinds and fields.
An integration stores the returned `cursor` after it has handled the events,
and deduplicates by `seq`, because delivery is at least once.

## Emits

A job calls `step.emit("release", { tag = "v1.2.0" })`. When the job succeeds,
the message appears in the feed as an `emit` event with the job's name. The
integration decides what `release` means and does it with its own credentials.
Artifacts named in the data can be downloaded with
`GET /api/v1/jobs/{job_id}/artifact`.
