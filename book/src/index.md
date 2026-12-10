# Cast

Cast evaluates Nix flakes, schedules builds on remote SSH builders, and publishes
outputs to bank. The coordinator never builds derivations locally.

The three commands are:

| Command | Purpose |
| --- | --- |
| `cast serve` | HTTP API, web interface, polling, evaluation, scheduling and publishing |
| `cast` | User CLI for repositories, builds, logs and builders |
| `cast admin` | Local administration, token issuance, database migrations and imports |

The daemon is monolithic. SQLite is the default; PostgreSQL uses the same schema.
Anonymous reads are public, including build logs and sanitized delivery errors.
Use a private network or an authentication gateway if those reads must be private.

Start with the [remote-build tutorial](tutorial.md). Existing installations
should read [migration](migration.md) before changing their running service.

## Scope

The implementation includes polling, generic triggers, exact-commit
evaluation, resource limits, remote builds, failure reuse, durable publication,
web/CLI controls, OIDC/proxy sign-in, CI jobs and an event feed for integrations
such as `cast-forge`. It does not
implement GitHub Check Runs, effects or a distributed multi-daemon scheduler.

The [status page](status.md) lists what is implemented and what is not yet.
Passing local tests does not establish live deployment cutover or current static
artifacts on both architectures.

