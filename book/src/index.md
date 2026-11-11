# Muros

Muros evaluates Nix flakes, schedules builds on remote SSH builders, and publishes
outputs to attic. The coordinator never builds derivations locally.

The three programs are:

| Program | Purpose |
| --- | --- |
| `murosd` | HTTP API, web interface, polling, evaluation, scheduling and publishing |
| `muros` | User CLI for repositories, builds, logs and builders |
| `murosadm` | Local administration, token issuance, database migrations and imports |

The daemon is monolithic. SQLite is the default; PostgreSQL uses the same schema.
Anonymous reads are public, including build logs and sanitized delivery errors.
Use a private network or an authentication gateway if those reads must be private.

Start with the [remote-build tutorial](tutorial.md). Existing installations
should read [migration](migration.md) before changing their running service.

## Scope

The implementation includes polling, signed GitHub/Gitea pushes, exact-commit
evaluation, resource limits, remote builds, failure reuse, durable publication,
web/CLI controls, OIDC/proxy sign-in and aggregate commit statuses. It does not
implement GitHub Check Runs, effects or a distributed multi-daemon scheduler.

The repository's `PLAN.md` remains the full specification. `IMPLEMENTATION.md`
records exact acceptance evidence and unfinished work. Passing local tests does
not establish live deployment cutover, current static
artifacts on both architectures.

