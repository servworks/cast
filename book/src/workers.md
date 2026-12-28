# Worker enrollment and execution evidence

Workers serve Nix's daemon protocol over SSH. They do not run a Cast agent.
Register only machines the operator has authorized to execute builds. Scanning a
host key or checking store connectivity does not authorize or verify execution.

## Fixed SSH session policy

The `cast-worker-session` package is an SSH forced-command entrypoint, not a
background service. It permits the ordinary Nix daemon protocol, a profile query
and a one-core probe session. It rejects arbitrary commands and starts the
standard Nix stdio daemon with explicit local-only execution settings before
connecting to the worker's existing Nix daemon. Global worker builders and core
settings are not rewritten. Compiler cores are hints, not CPU quotas.

On NixOS, explicitly import `nixosModules.worker` and review:

```nix
services.cast-worker = {
  enable = true;
  acknowledgeTrustedAccess = true;
  authorizedKeys = [ "ssh-ed25519 CONTROLLER_PUBLIC_KEY" ];
  cores = 2;
  maxJobs = 2;
  # emulatedSystems = [ "aarch64-linux" ];
};
```

`jobs.enable = true` also lets the worker run [Lua jobs](recipes.md#jobs). The
session then accepts one more operation, which starts a transient
`cast-job-*.service` through `systemd-run`. A polkit rule allows the worker
account to start only units with that prefix. The unit runs the `cast-step`
store path the server copied, as a `DynamicUser` with `PrivateTmp`,
`ProtectSystem=strict`, `ProtectHome`, `NoNewPrivileges`, `PrivateDevices` and
`jobs.memoryMax` (default `8G`) and `jobs.tasksMax` (default 4096). The SSH
account itself still never runs repository code. Without `jobs.enable` the
operation is refused, and the worker only builds. A job may ask for less memory
or for CPUs (`resources`), up to `jobs.cpusMax` (default 256), and a timeout up
to `jobs.timeoutMax` seconds (default 86400). The worker's v3 session profile
reports these ceilings and its `jobs.features`, so the server sends a job only
to workers whose ceilings fit it and says which ceiling refused it otherwise.

Before a worker gets its first job, the server probes it: it starts a job unit
that only reports the UID it runs as, its `cast-step` version and the native
system it runs on, and the worker is used for jobs only if
that UID is a `DynamicUser`, the version is the server's and the system is the
worker's own. A failed probe is retried after ten minutes.
`cast builder probe-jobs NAME` probes at once, and
`GET /api/v1/builders/{name}/policy` shows the result. A worker runs as many
jobs at once as its Nix `jobs` count, or `cast builder policy NAME --slots N`.
Jobs wait while every suitable worker is busy, and queued jobs of different runs
take turns. A job whose worker failed it for an infrastructure reason, such as
a dropped SSH session, runs once more, on another worker when one fits.

Jobs also respect the worker's policy: `--trusted` workers receive secrets and
never run untrusted changes, `--label` values must cover a job's `labels` and
`features`, and `jobs.features` lists the sandbox relaxations (`kvm`, `userns`)
the operator allows. Every ten minutes the worker deletes [job
caches](recipes.md#jobs) unused for `jobs.cacheAge` (default `14d`), then the
least recently used ones until all fit in `jobs.cacheSize` (default `50G`).
`cast builder inspect NAME` shows the result of the last pass under `caches`:
its size, entries, limits and what it evicted. A job runs only on a worker
whose native system is the job's `system`, even if the worker can also build
that system under emulation; emulated job systems are not supported.

The server runs its own `cast-step` on workers of its own system. Workers of
another system need a `cast-step` built from the same cast for that system,
such as the static package:

```nix
services.cast.stepPackages.aarch64-linux = cast.packages.aarch64-linux.cast-static;
```

This sets `jobs.cast-step.aarch64-linux` in the server's TOML. The job probe
checks that the worker's `cast-step` has the server's version and runs as the
worker's native system.

Activation is a separate administrator operation. The dedicated account defaults
to `cast-worker`; register that username in Cast. No emulator is installed by
default. The explicit emulation option affects the host kernel's binfmt setup.
Other distributions can use the preparation package below. An unrestricted
`nix-daemon --stdio` SSH account alone does not satisfy this execution policy.

## Ordinary Linux preparation

`cast-worker-setup` prepares an existing multi-user Nix installation on systemd
Linux. It requires an active `nix-daemon.service`, a regular root-owned
`/etc/nix/nix.conf`, and the distribution's OpenSSH server and account tools.
It does not install Nix, replace the OS, support single-user Nix, or configure
macOS. Use the NixOS module instead when the host is NixOS.

The package creates a dedicated `cast-worker` account and a separate standard
OpenSSH listener. There is no resident Cast worker agent. Select an IPv4 address
already assigned to the worker and an unused port between 1024 and 65535; wildcard
listening is refused. The administrator's SSH configuration remains unchanged.

Run these commands on the explicitly selected worker, substituting its address:

```sh
nix build .#cast-worker-setup
setup="$(readlink -f result)/bin/cast-worker-setup"
# Nix derivation builds only:
sudo "$setup" plan controller.pub 10.0.0.12 2222 > worker-plan.json
# Or enable CI jobs and remote `cast exec` (requires systemd-run and polkit rules.d):
sudo "$setup" plan --jobs controller.pub 10.0.0.12 2222 > worker-plan.json
cat worker-plan.json
sudo "$setup" apply worker-plan.json \
  --acknowledge-root-equivalent-nix-access --restart-nix-daemon
sudo "$setup" status
```

Passing `--jobs` to `plan` enables the `cast-worker-v3` job runner on non-NixOS systemd Linux hosts: `apply` installs `/etc/polkit-1/rules.d/50-cast-worker.rules` (allowing `cast-worker` to start only `cast-job-*` `DynamicUser` units), creates `/var/cache/private/cast`, and enables the `cast-worker-caches.timer` eviction unit. All of these files are bound into the plan hash and cleanly removed by `rollback`.

Review the plan before applying it. It binds the machine ID, original Nix config
hash, controller public key, session package/profile, listener address and generated
configuration. Apply refuses a stale or modified plan. It grants **root-equivalent
Nix trust** to the dedicated account and restarts the existing Nix daemon, which
may interrupt unrelated Nix work. Use an isolated builder VM if that trust or
interruption is inappropriate. Merely building the package changes no services.

Apply retains the package with a GC root, generates a private SSH host key outside
the Nix store, and prints the public key and fingerprint. Verify these through your
trusted administrative channel before registering `ADDRESS:PORT` with Cast.
No firewall rule, global builder/core setting, QEMU registration or application
activation is changed. Networking/firewall access is a separate operator action.
Registration, probing and enabling still follow the steps below.

Defaults are one compiler-core hint and one per-session Nix job. A deployment flake
can build `cast.lib.mkWorkerSetup { inherit pkgs; cores = 4; maxJobs = 2; }` for a
reviewed alternative. These settings are in the immutable session profile; they
are not a host-wide CPU quota or a total across every SSH connection.

Rollback uses the exact package recorded in the plan:

```sh
sudo "$setup" rollback \
  --acknowledge-root-equivalent-nix-access --restart-nix-daemon
```

It stops worker SSH sessions, restores the saved Nix configuration, restarts Nix,
and removes only the managed listener, dedicated account and package GC root.
The audit backup remains under `/var/lib/cast-worker.rolled-back-*`; store paths
are not garbage-collected. Changed managed files, ownership/permissions, account
records or Nix configuration cause refusal rather than overwriting operator work.
An interrupted setup preserves its journal and backups for inspection and rollback;
ambiguous partial account/file creation can require manual reconciliation.

The repository's `oslo make test-worker-portable` fixture exercises a pinned Debian
13 KVM guest with upstream multi-user Nix. It downloads the checksum-pinned image
and installer, and uses only private loopback-forwarded guest SSH ports. Test
availability is not a claim of acceptance on all systemd distributions or versions.

## Register, probe, enable

Configure `build.ssh-key-file` and `build.probe-expression` on the coordinator.
The NixOS service module supplies the pinned `cast-probe` expression package.
Other installations must supply the same expression explicitly; an arbitrary
user-provided expression is not an equivalent execution test. Builds reach
workers through the coordinator's nix-daemon, so on a coordinator outside NixOS
set `NIX_SSHOPTS` (batch mode, strict host keys, only the given identity) on the
nix-daemon service rather than on cast; the NixOS module does this for you.

```sh
cast builder add remote --address builder.example.org \
  --user cast-worker --systems x86_64-linux --host-key 'ssh-ed25519 VERIFIED_KEY'
cast builder check remote
cast builder inspect remote
cast builder probe remote --system x86_64-linux
cast builder capabilities remote
cast builder add remote --address builder.example.org --jobs 4 \
  --user cast-worker --systems x86_64-linux --host-key 'ssh-ed25519 VERIFIED_KEY' --enabled
```

`add` replaces the entire definition, including system assignments. Preserve all
desired features, systems and capacity when editing. A disabled builder can be
probed before enabling scheduling. A successful probe does not enable a builder
or assign additional systems. A builder registered for a system that already has
one joins the end of its [builder list](#builder-order-and-fallbacks).

An enabled registration without a current successful probe is excluded from the
generated machines file and scheduler. This also applies to imported or upgraded
registrations: they require explicit probes, not an automatic trust migration.
Substitution/reuse can still succeed without a worker when no execution is needed.

## Builder order and fallbacks

Each system has an ordered list of builders: a first choice, then fallbacks.

```sh
cast builder system set x86_64-linux benq tron
cast builder system set x86_64-linux benq tron lama --overflow lama
cast builder system rm x86_64-linux tron
cast builder system ls
```

`set` replaces the whole list. Work goes to the first builder that is enabled, not
draining, verified for the system, has the required features and passed its latest
health check. A builder whose profile check fails at dispatch is skipped for that
attempt, and a retry after an infrastructure error prefers a different builder.
When every builder failed its health check, they are still tried in order.

A plain fallback is not used while a builder before it is only busy: the work
waits. An `--overflow` fallback also takes work while the builders before it are
full. For builds, full means as many running jobs as the builder's `--jobs`; for
CI jobs, as many as its `--slots`. A CI job also skips workers whose trust,
labels or ceilings do not fit it.

Every builder in the list needs its own successful probe. The build log names the
fallback when one is used. Removing a builder moves the next one up.

## What the evidence proves

`cast builder inspect NAME` reads the pinned worker's profile and host inventory
without building, probing, enabling or changing anything on that worker. It uses
the administrator-only `POST /api/v1/builders/NAME/inspect` endpoint. Inspection
does not create or refresh a capability proof. Older worker packages that lack
the inspection command return an explicit unavailable result; their existing
build policy is not silently changed. The CLI exits 1 for unavailable inspection.

The result separates configured session `cores`/`max_jobs` from observed kernel
OS/machine, total/available processor counts, memory total/available bytes and
Nix-store filesystem total/available bytes. `reported_system` maps recognized
kernel platform names; unknown names return null. It is not hardware attestation,
and a package's target platform is not the same thing as the reported kernel.
Memory fields are null where `/proc/meminfo` does not expose those measurements.

Resource values are a **host-visible snapshot, not a build allocation**. Processor
availability is what the inspection process observes, while memory and disk values
may be host-wide and do not measure all cgroup limits, quotas or reserved capacity.
They change with other work and do not authorize Cast to consume those resources.
No automatic resource tuning or scheduling admission is based on this snapshot.

The server first checks the pinned worker session's profile and protocol trust.
It instantiates a pinned, target-platform Bash derivation with a fresh nonce,
without IFD or local builds. It transfers the derivation closure over pinned
`ssh-ng` and realizes it through the fixed one-core probe session with recursive builders
disabled, then reads and validates the nonce-bearing output. The unique probe
itself cannot be substituted. Its dependencies may use the worker's configured
substituters or need to be built; the default total timeout is five minutes.
The daemon must report the explicitly provisioned build account as trusted before
any probe build. Nix trusted-user access is effectively root-equivalent; do not
grant it implicitly on a personal computer. Use a dedicated builder VM when that
trust is inappropriate.

The record includes the target system, generation, request/verification times,
derivation/output paths, selected endpoint and execution report. Proofs are bound
to the builder's identity, SSH host key, assigned target system and declared
features. Changing identity or features makes the old proof ineligible. Changing
only coordinator job capacity does not require repeating the platform execution
test. The recorded worker profile identifies its session package, policy and
resource settings; its package system is not independent hardware attestation.

This is an execution test, not hardware attestation. Native platform and mode are
operator declarations, explicitly labeled as such. Required features such as
`kvm` remain declarations; running Bash does not prove virtualization support.
`verified_at` records when the test passed, not continuous health or a guarantee
that the next build will succeed. Re-probe after changing the worker environment.

## Optional emulated systems

### Portable Linux preparation

On a supported systemd Linux worker already prepared by `cast-worker-setup`,
the separate `cast-worker-emulation` package provides opt-in preparation.
Native setup does not depend on or install this package. On NixOS use the module's
`emulatedSystems` option instead.

```sh
nix build .#cast-worker-emulation
emulation="$(readlink -f result)/bin/cast-worker-emulation"
sudo "$emulation" plan aarch64-linux > emulation-plan.json
cat emulation-plan.json
sudo "$emulation" apply emulation-plan.json \
  --acknowledge-host-wide-emulation --restart-nix-daemon
sudo "$emulation" status
```

This is **host-wide kernel preparation**, not a per-repository flake effect.
It requires the distribution's standard `proc-sys-fs-binfmt_misc.mount` unit.
The plan binds the machine, native worker installation, Nix configuration,
existing binfmt configuration/registrations, selected platforms and static QEMU
interpreter hashes. Apply refuses a changed plan or environment. Native systems,
overlapping selected formats and conflicting existing registrations are refused;
unrecognized or extension-based registrations are treated conservatively as
conflicts. Resolve conflicts yourself rather than removing other tools' handlers.

The package pins static QEMU interpreters with `PF` registrations: `P` preserves
the original argument zero and `F` keeps the interpreter available in build
namespaces. A dedicated boot unit adds only Cast-owned handlers after the
distribution's binfmt service. It never resets the shared registry or restarts
`systemd-binfmt`. The package receives a GC root, and a managed additive Nix
include enables the selected execution platforms without replacing existing ones.
The current worker SSH listener is stopped/restored if active, and the existing
Nix daemon is restarted; this may interrupt unrelated Nix work.

Installation is not verification or enrollment. `status` reports
`execution_verified: false`. Explicitly register and probe each additional
platform as described below before dispatch can use it. Static QEMU does not
guarantee that every workload or guest architecture works or performs well.

Rollback with the exact installed package, before rolling back native setup:

```sh
sudo "$emulation" rollback \
  --acknowledge-host-wide-emulation --restart-nix-daemon
```

Rollback refuses changed owned files or kernel handlers, restores the exact
previous Nix configuration and removes only the emulation unit, owned handlers,
configuration and GC root. Unrelated binfmt registrations and administrator SSH
remain untouched. Shared binfmt mounts/kernel modules are left available; audit
backups remain in `/var/lib/cast-worker-emulation.rolled-back-*`. Interrupted
setup retains its journal for inspection and rollback, not broad cleanup.
After correcting a service failure, retry rollback with the same package; its
journal retains pending listener restoration and already-removed owned files.
Native worker status validates this owned configuration layer, while native
rollback refuses until the emulation layer is removed.

`oslo make test-worker-portable-emulation` extends the Debian fixture with actual
ARM probes/builds, argument-zero preservation, conflict/drift refusal, reboot and
rollback, including interrupted apply and rollback retry. It is not acceptance
evidence for every distribution or architecture.

### Register and probe

Provision and review emulation on the chosen Linux worker first. Merely naming
an architecture does not install QEMU or alter kernel registration. Register the
additional system, retaining existing assignments, then explicitly test it:

```sh
cast builder probe remote --system aarch64-linux --emulated-on x86_64-linux
```

This executes target Bash in the worker's Nix environment. It is not a universal
QEMU performance certification, a cross-compilation recipe, or permission to
activate an operating-system configuration. Native and emulated modes must not
be used interchangeably to describe how a worker was prepared.

## Queue, cancellation and recovery

Probes are durable, serialized and limited to 64 pending requests. The CLI waits
for the result by default; `--no-wait` returns the queued generation immediately.
Interrupting the waiting CLI does not cancel durable work. Use:

```sh
cast builder cancel-probe remote --system x86_64-linux
```

A new probe withdraws the old capability until the new generation succeeds.
Failed/cancelled probes never enable scheduling. Identity changes cancel an
in-flight probe; queued requests survive a server restart, while an interrupted
running probe is recorded as failed. Deleting a builder deletes its capabilities.
Scheduling eligibility changes apply to new dispatch; they are not an immediate
revocation mechanism for already-running Nix builds.

## Profile-bound dispatch

The coordinator checks the selected worker profile before each execution attempt.
A changed profile invalidates previous capabilities and requires explicit probes;
it never silently enrolls the replacement. Protocol v2 uses the expected profile
hash in every build and probe SSH command, including dependency-worker sessions.
The worker rejects a different hash before opening its Nix connection. This closes
the gap between checking a profile and using it. Old protocol/probe records are
not migrated into verified capabilities.

Each attempt takes its own immutable machines-file snapshot. New attempts,
including the single permitted infrastructure retry, refresh eligibility. Changes
to registration do not rewrite a running attempt's snapshot or terminate work
already accepted by Nix. A transport failure may retry once; profile drift,
authentication failure and build timeouts do not gain an automatic retry.

## Per-attempt execution observations

```sh
cast job attempts JOB_ID
cast job observations ATTEMPT_ID --limit 1000
cast job observations ATTEMPT_ID --after LAST_SEQUENCE --limit 1000
```

Attempt history includes the log generation, preparation/running/terminal state,
verified candidate snapshot and whether the observation stream completed. The
selected candidate is scheduling intent, not proof of execution. Manual job
restart retains earlier attempts; deleting the job deletes its attempt history.
Server restart marks unfinished attempts interrupted and preserves partial evidence.

The coordinator reads Nix's separate `json-log-path` stream, leaving raw build logs
unchanged. Its private Unix socket accepts only the spawned Nix process. A dispatch
event identifies a reported endpoint but does not prove code ran there. An execution
event is attributed only when exactly one active dispatch names that derivation.
Unattributed or out-of-snapshot build activity is recorded and fails the attempt.
This is Nix-reported execution evidence, not cryptographic hardware attestation.
Cache-only attempts need no execution event; they are not labeled worker builds.

A successful attempt requires complete structured-stream collection. Records retain
at most 64 KiB each and 100,000 build activities per attempt; raw message/result
payloads are discarded by the metadata parser, not interpreted as build events.
The existing raw-log cap is independent. Endpoint metadata strips passwords, query
parameters and fragments. The existing public job-read policy applies to this API;
the snapshot does not include SSH private keys or host-key material.

Read endpoints are `GET jobs/{id}/attempts` and
`GET attempts/{id}/observations?after=0&limit=1000` under `/api/v1`.
Observation pages are ordered by sequence and return `next_after` for pagination.
The controller needs Nix with `json-log-path` support; missing or incomplete
structured logging cannot produce a successful observed attempt.

The administrator-only API exposes `GET builders/{name}/capabilities`,
`POST builders/{name}/probe` and `POST builders/{name}/probe/{system}/cancel`
under `/api/v1`. Probe requests contain `system`, `native_system` and `mode`
(`native` or `emulated`). The existing UI is unchanged.
