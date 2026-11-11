# First remote build

Use a disposable NixOS machine for this tutorial. The module sets the machine's
Nix daemon to `max-jobs = 0` and manages its builders file; do not enable it on a
workstation that must continue building locally.

An ordinary root `flake.nix` discovers `packages` and `checks`; no recipe file is
needed. To customize the build, optionally commit a root `.muros.lua`:

```lua
local muros = require("muros")
muros.recipe { name = "checks", attribute = "checks" }
```

Use `muros.flake_dir = "packages"` for a subflake, or select another attribute in
the recipe. Server configuration below remains administrator-controlled TOML.

## 1. Configure the coordinator

Add this repository as a pinned flake input named `muros`, then import its module:

```nix
{ inputs, ... }: {
  imports = [ inputs.muros.nixosModules.murosd ];
  services.murosd = {
    enable = true;
    credentials = {
      token-secret = "/var/lib/muros-secrets/token-secret";
      builder-key = "/var/lib/muros-secrets/builder-key";
    };
    settings = {
      listen = "127.0.0.1:8090";
      api-endpoint = "http://localhost:8090/";
      allowed-hosts = [ "localhost" "127.0.0.1" ];
      token.hs256-secret-file = "/run/credentials/murosd.service/token-secret";
      build.ssh-key-file = "/run/credentials/murosd.service/builder-key";
    };
  };
}
```

Provision a random token-signing secret of at least 32 bytes and the SSH private
key as restricted runtime files **before** starting the service. Do not use Nix
path literals or `builtins.readFile` for secrets: those copy values into the store.
The remote machine must authorize the key for an SSH user that can access its
Nix store. Restrict that account and use the `ssh-ng` store protocol.

Activate the configuration through your normal NixOS deployment process, then:

```sh
systemctl status murosd
curl --fail http://localhost:8090/health
```

## 2. Issue an administrator token

`murosadm` needs the **same database, issuer/public endpoint and signing secret**
as the daemon. The NixOS module passes a generated config to the service; it does
not install `/etc/murosd.toml`. Create a restricted administrative config with
those matching settings. A service `LoadCredential` path exists only while that
service runs and may not be readable from an ordinary shell. Give the admin tool
a separately authorized runtime reference to the same key, not a different key.

```sh
murosadm -f /secure/admin.toml make-token --sub operator --admin '*/*'
muros login local http://localhost:8090 TOKEN_FROM_PREVIOUS_COMMAND
muros health
```

Run the admin command as the database owner when using PostgreSQL peer auth.
Tokens are signed **and** registered in the database; using a different database
will produce a token the daemon rejects. Treat the printed token as a secret and
avoid retaining it in shell history. Login without a token supports public reads.

## 3. Register a pinned remote builder

Read the server's SSH host key through a trusted channel. The CLI can retrieve
a candidate, but fetching alone is not verification:

```sh
muros builder add remote --address builder.example.org --systems x86_64-linux
muros builder hostkey remote
muros builder add remote --address builder.example.org --jobs 4 \
  --systems x86_64-linux --host-key 'ssh-ed25519 VERIFIED_KEY' --enabled
muros builder check remote
muros builder probe remote --system x86_64-linux
```

`builder add` replaces the complete definition and system assignments. Include
all desired systems, features and capacity when editing an existing builder.
No builder is enabled by default. Only enabled, execution-verified systems enter
the pinned machines file. The daemon generates that file
and copies its SSH credential to a private runtime file used by the Nix daemon.

## 4. Add a flake

Commit a `flake.nix` with `checks.<system>` derivations and any required lock file
to a repository the coordinator can fetch:

```sh
muros repo add https://git.example.org/team/project.git --branch main --interval 60s
muros run list team/project
muros run show RUN_ID
muros run watch RUN_ID
muros log JOB_ID --follow
```

Polling starts after a randomized initial spread. Each run checks out its exact
commit, evaluates in bubblewrap with cgroup memory limits, and sends non-cached
jobs only to configured remote builders. Missing system assignments fail jobs;
they never enable local fallback. A failed evaluation is permanent for that run
until an explicit restart.

Open `http://localhost:8090/` to inspect the same state. Browser administration
requires [OIDC or a trusted proxy](authentication.md); a CLI token is not a browser
login. Add [publishing](publishing.md) only after the first remote build succeeds.

