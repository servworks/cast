# Importing state

`murosadm import-state` imports the deployment wrapper's `repos.json` and
`builders.json`, not the previous service's build database. The format is grounded in
the pinned [deployment wrapper](https://github.com/bresilla/nixos/blob/53a704a75e49e4b17eb5c3c8419609872f31da59/shared/services/server/ci/ui.py).
It does not migrate build history, logs, tokens, private keys, sessions, caches,
forge registrations or NixOS configuration.

## Prepare a snapshot

Coordinate a consistent export of `/var/lib/ci-builders/`. Both JSON files are
required even when empty. Stop editing the source while copying them, then run
the importer on the copy. The command never modifies source files and does not
contact repositories or builders.

If `builders.json` does not exist, the old UI may be using its NixOS `CI_SEED`
fallback. Export that configuration explicitly into the same schema; absence
is an error, not an empty builder list. The importer does not query the live
container or environment to guess missing state.

`repos.json`:

```json
{
  "team/project": {
    "name": "team/project",
    "url": "https://git.example.org/team/project.git",
    "default_branch": "main",
    "poll_interval": 60
  }
}
```

`builders.json` (replace the placeholder with an independently verified key):

```json
{
  "machines": {
    "remote": {
      "address": "builder.example.org",
      "user": "nix-ssh",
      "jobs": 4,
      "speed": 1,
      "features": "big-parallel,kvm",
      "hostKey": "ssh-ed25519 VERIFIED_BASE64_KEY",
      "enabled": true
    }
  },
  "systems": {
    "x86_64-linux": "remote",
    "aarch64-linux": ""
  }
}
```

The repository key must equal `name` and contain exactly owner/name. Poll
intervals are integer seconds. Supported remotes are HTTP(S), SSH and Git network
URLs, including the wrapper's `user@host:path` spelling. SCP-style remotes are
preserved exactly rather than rewritten to absolute SSH paths. URL passwords,
queries/fragments and local-file/command transports are rejected.

Builder features are a comma-separated string (`""` or `"-"` means none).
Missing `enabled` defaults to true as in the old wrapper. A missing/empty host
key disables that builder with a warning; an invalid nonempty key is an error.
No key is fetched or trusted implicitly. Empty system assignments mean nobody;
other assignments must name a builder in the same snapshot.

## Preview and apply

```sh
murosadm import-state /secure/ci-snapshot --dry-run
murosadm -f /secure/admin.toml import-state /secure/ci-snapshot
```

Dry run only validates and prints the normalized source and warnings. It does
not read server configuration, connect/migrate a database, inspect target
conflicts or create state directories. It is not a conflict-free apply guarantee.

Apply against a backed-up target while its daemon is stopped. The admin config
must point to the intended database; use the target service user for PostgreSQL
peer authentication. Apply may create/migrate the database before the import
transaction. All imported registrations/assignments commit together. A conflict
or failed insertion rolls back those data changes, not earlier schema migrations.

Equal existing data is unchanged. Different URL, branch, interval, forge,
credentials, builder definition or assignment is a conflict; nothing is silently
overwritten. Unrelated target data is retained. Empty source assignments never
remove target assignments: an existing assignment there is a conflict. A rerun
does not reset a repository's operational enabled flag. JSON output reports
inserted/unchanged counts and warnings; errors exit 2 with no success report.

Inputs must be regular non-symlink files, at most 8 MiB each. Duplicate map keys,
unknown fields, missing required fields and invalid references are rejected.
Limits are 10,000 repositories, 1,000 builders and 10,000 system entries.

## Review before activation

Imported repositories are **disabled** and `plain` forge registrations. The old
JSON omits runtime repository enable/disable state, so enabling everything would
be an unsafe guess. Configure fetch credentials and forge bindings separately.
Provision the builder private key; restart/start `murosd` to regenerate its
machines file. The importer does not write daemon runtime files or start jobs.

Check the UI/API and builder connectivity, then enable selected repositories:

```sh
muros builder list
muros builder check remote
muros builder probe remote --system x86_64-linux
muros repo list
muros repo enable team/project
```

Do not point Muros and the old service at the same production publication target
during comparison. Use a separate port and test cache, compare actual runs, and
retain rollback state. Changing Caddy, stopping the previous service and removing deployment
patches require explicit operator coordination. An import test is not evidence
that the live cutover or golden cached/built/published parity has passed.

