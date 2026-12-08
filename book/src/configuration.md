# Server configuration

`murosd -f PATH` reads strict TOML; unknown fields are errors. Defaults are defined
in `src/server/config.rs`. The template below contains deployment-oriented
examples, not a ready-to-run configuration: replace hosts, select authentication,
and provision runtime secrets before enabling those integrations.

```toml
{{#include ../../src/server/config-template.toml}}
```

`api-endpoint` is the externally visible origin used for sessions, token
issuer/audience, callbacks and run links. `allowed-hosts` lists permitted incoming
Host values without ports. Configure both correctly behind a reverse proxy.

`eval.max-memory-size` is MiB per evaluator worker; `eval.memory-limit` is the
total evaluation cgroup limit in bytes. The sandbox requires delegated cgroup
memory control and bubblewrap support. `build.max-concurrent` caps in-flight
top-level jobs, not every dependency process. `build.timeout` and `max-silent-time` bound
each build; `log-cap` bounds retained log data. `cancel-running` supersedes older
branch runs when newer commits are enqueued.

## Resource controls

These controls have different scopes; none is a shorthand for all the others:

| Control | Scope |
|---|---|
| `eval.workers` | `nix-eval-jobs` worker count within one evaluation; Muros currently serializes evaluation runs. |
| `eval.max-memory-size` | Evaluator worker memory threshold in MiB; not a host-wide limit. |
| `eval.memory-limit` | Hard evaluation cgroup memory limit in bytes, requiring delegated memory control. |
| `build.max-concurrent` | Active top-level jobs across repositories in one coordinator; aliases of an active derivation do not consume duplicate execution. |
| Builder `jobs` / CLI `--jobs` | Nix remote-build hook slots for that machines-file endpoint. |
| Worker `maxJobs` | Nix execution concurrency inside each fixed SSH session, including dependencies realized there. |
| Worker `cores` | `NIX_BUILD_CORES` hint per build; build scripts can ignore it. |
| Probe session | Fixed one-job, one-core policy, independent of ordinary build-session settings. |

Nix's remote hook coordinates slots using locks in its local `current-load`
directory, keyed by store URI. These are not a global limit across independent
coordinators, endpoint aliases or a changed profile URI. Existing attempts keep
their old snapshot; reducing capacity does not terminate them. See the pinned
[Nix remote-hook implementation](https://raw.githubusercontent.com/NixOS/nix/2.31.4/src/nix/build-remote/build-remote.cc).

Worker settings belong to the reviewed immutable session package, not repository
Lua or the UI's coordinator capacity. Changing them changes the profile and
requires fresh execution probes. [Nix's SSH store does not forward ordinary
client settings](https://raw.githubusercontent.com/NixOS/nix/2.31.4/src/libstore/ssh-store.cc),
so Muros sets the policy in the worker entrypoint before it connects to Nix.

Muros does not enforce a worker-wide CPU, RAM or disk budget. Use an explicitly
provisioned, resource-bounded builder VM when aggregate isolation is required.
Limiting the SSH listener alone does not constrain builds spawned by an existing
system Nix daemon. Neither worker setup nor enrollment silently changes host-wide
quotas. Plan for simultaneous sessions, probes and unrelated Nix users separately;
do not multiply `jobs` by `cores` and treat that as an enforced CPU reservation.

`eval.procfs = "private"` creates a proc filesystem for the evaluator's own PID
namespace. It is the default and never falls back automatically. Some nested
containers forbid that mount. An administrator may explicitly select
`eval.procfs = "parent-read-only"` to bind the container's existing proc filesystem
read-only while retaining mandatory user/PID namespaces and cgroup limits.
This exposes public process metadata from the parent container; do not use it
where other processes put secrets in command-line arguments. Protected process
memory, environment, file descriptors and root paths remain subject to kernel
user-namespace/ptrace checks. Keep credentials in protected runtime files.
`test-container` checks actual daemon-secret, environment and memory access
denials, a real remote build and restart under deployment-style isolation.
This explicit mode is not a private process view or live-deployment acceptance.

The NixOS module provides service hardening, required programs, runtime/state
directories and a managed remote-only Nix configuration. Non-NixOS installations
must arrange those facilities themselves; starting the executable alone is not
equivalent to the tested module.

The unit caps itself with `services.murosd.memoryMax` (default `16G`, which must
exceed `eval.memory-limit`), optional `memoryHigh` and `tasksMax` (default
8192). `eval.concurrency` (default 1) evaluates that many runs at once, at most
one per repository, and each evaluation gets its own `eval.memory-limit` cgroup,
so `memoryMax` must exceed `eval.concurrency × eval.memory-limit` plus the
daemon's own use. It also sets `ProtectKernelModules`, `ProtectClock`,
`LockPersonality`, `RestrictRealtime`, `RestrictSUIDSGID`,
`SystemCallArchitectures=native`, `RestrictAddressFamilies` and a
`SystemCallFilter` of `@system-service` and `@mount` plus `unshare`, `setns` and
`sethostname`, which the bwrap sandbox needs; other calls fail with `EPERM`. It does not set
`ProtectKernelTunables`, `ProtectKernelLogs` or `ProtectHostname`: each
overmounts part of `/proc`, and Linux then refuses ("mount too revealing") the
fresh procfs that the bwrap evaluation sandbox mounts. Nor does it set `ProtectControlGroups`, which conflicts with
`Delegate=memory`, or `RestrictNamespaces`, since bwrap needs user namespaces.

`murosd` is a Nix trusted user because it passes a per-build `--builders` file
to the daemon, which Nix only accepts from trusted users. Running evaluation as
a separate unprivileged user is possible future work. Controllers outside NixOS
must set `NIX_SSHOPTS` on the nix-daemon service, not on murosd, because builds
reach workers through the daemon.

## Repository configuration

A root `flake.nix` automatically selects `packages` and `checks`; no repository configuration is
required. Optional root [`.muros.lua` recipes](recipes.md) override this for
subfolders, named Nix job sets, cache settings and file-based conditions. Neither
file is an error. TOML and alternate Lua filenames are not read.
The server's `[lua]` section controls their instruction, memory and time limits.

Example `.muros.lua` at the flake commit:

```lua
local muros = require("muros")
muros.branches = { "release/*" }
muros.cache = {
    default = "packages",
    pin = true,
    pin_name = "{name}",
    no_pin = { "upstream" },
    rules = { { "development", "development" } },
}
muros.recipe { name = "checks", attribute = "checks" }
```

Without `muros.trigger`, the default branch is always eligible and
`muros.branches` patterns select additional heads. With `muros.trigger`, only
`trigger.branches` decides which heads are eligible, the default branch
included, and setting `muros.branches` as well is an error. Cache rules and `no_pin` match the final attribute name, not its full
`checks.<system>.name` path. Rules use the first matching entry in array order;
`pin_name` expands `{name}` and `{system}`. No repository setting can install server
credentials or reach a forge API. Post-build commands are
administrator settings, not untrusted repository scripts selected by Muros.

