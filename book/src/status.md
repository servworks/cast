# Project status

Muros evaluates Nix flakes and `.muros.lua` recipes, builds them on enrolled
Nix workers over SSH, runs CI jobs on those workers, publishes results to attic
with deployment pins, and serves a web UI, an HTTP API and a CLI. Forges are
reached only through the generic integration API, with `muros-forge` as the
reference integration for Gitea and GitHub.

Implemented and covered by unit, integration and NixOS VM tests:

- polling, generic triggers, and branch, tag and path trigger rules;
- sandboxed evaluation with memory limits and frozen, snapshot-tested schemas;
- remote builds with bounded logs, cancellation, failure reuse, and restart
  recovery that requeues interrupted work;
- durable publication with terminal failures, retries, concurrency, and pins
  and caches isolated per repository;
- retention of old runs, orphaned logs and old feed events;
- OIDC and trusted-proxy sign-in, scoped tokens and integration tokens;
- CI jobs (`muros.job`) in Nix-built environments, run as throwaway
  `DynamicUser` units: shell scripts or Lua `run` functions with the `step`
  API, `needs` between jobs and recipes, `when`, `optional`, artifacts,
  outputs, encrypted secrets for trusted workers, and `step.emit`;
- schedules (`muros.schedule`), manual inputs (`muros.input`) and dispatch;
- the event feed and `muros-forge`: webhooks to triggers, the feed to
  aggregate and per-job commit statuses, and release emits;
- change runs (pull requests) with trust decided by Muros from the ref, base
  branch configuration for untrusted changes, and pull request triggers and
  comments in `muros-forge`.

`muros exec` runs a job locally with the same runtime.

Job caches follow the poisoning rule: a ref writes only its own caches.

Concurrency groups, `cancel = false` and the `interrupted` state are implemented.

Worker labels, sandbox features, `network = false` and per-job resources are
implemented.

Passing local tests does not establish a live deployment. Verify a real
deployment with an actual build before relying on it.
