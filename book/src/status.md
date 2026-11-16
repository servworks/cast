# Project status

Muros evaluates Nix flakes and `.muros.lua` recipes, builds them on enrolled
Nix workers over SSH, publishes results to attic with deployment pins, reports
commit statuses to Gitea and GitHub, and serves a web UI, an HTTP API and a CLI.

Implemented and covered by unit, integration and NixOS VM tests:

- polling and signed webhooks, branch, tag and path trigger rules;
- sandboxed evaluation with memory limits and frozen, snapshot-tested schemas;
- remote builds with bounded logs, cancellation, failure reuse, and restart
  recovery that requeues interrupted work;
- durable publication with terminal failures, retries, concurrency, and pins
  and caches isolated per repository;
- retention of old runs and orphaned logs;
- OIDC and trusted-proxy sign-in, scoped tokens and forge commit statuses.

Not implemented yet: general CI jobs that run commands on workers, secrets,
artifacts and pull-request events. Their design is tracked outside this
repository and is not part of the current release.

Passing local tests does not establish a live deployment. Verify a real
deployment with an actual build before relying on it.
