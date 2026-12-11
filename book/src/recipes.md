# Lua recipes

Cast embeds [Luna](https://github.com/onix-os/luna), pinned to an upstream Git
revision. Lua selects named recipes; Nix still defines and builds derivations.
Server settings, authentication and credentials remain administrator-controlled.

## Configuration files

Cast reads the checked-out commit. If the root has a regular `flake.nix`, it
automatically discovers `packages` and `checks` with the server's default cache and no pins. No
configuration file is needed for an ordinary root flake.

An optional root `.cast.lua` overrides that inference for subfolders, different
attributes, conditions or cache settings. It works without a root `flake.nix`.
Malformed or symlinked Lua files fail the run rather than falling back. If neither
file exists, the run fails with a diagnostic; nested flakes need a Lua override.
TOML and alternate Lua filenames are not configuration inputs. Modules live under
`.cast/lua/`.

A present Lua configuration starts with **no recipes**. If all conditions are false,
the run succeeds without jobs and records that explicit empty plan in its log and
manifest. An evaluated selection that unexpectedly contains no derivations fails.
Register at least one recipe to build something.
The configuration file assigns settings and registers recipes; it returns nothing.

```lua
local cast = require("cast")

cast.branches = { "release/*" }
cast.cache = { default = "packages" }

if cast.files.exists("Cargo.toml") then
    cast.recipe { name = "rust", attribute = "checks" }
end

if cast.context.is_default_branch then
    cast.recipe { name = "packages", attribute = "packages" }
end
```

## Settings and recipes

Repository settings are `flake_dir`, `attribute`, `discovery`, `lock_file`, `branches`,
`trigger` and `cache`, as described in [repository configuration](configuration.md#repository-configuration).
Nested data stays in tables. Unknown settings are errors. The reserved API members
`recipe`, `files` and `context` cannot be replaced. Ordinary setting assignments
and recipe declarations validate immediately, with source/line diagnostics.

`cast.recipe { name = "...", ... }` registers a named recipe. It inherits the
final repository settings and may override `desc`, `flake_dir`, `attribute`, `discovery`, `lock_file`
and `cache`. Cache overrides merge their named fields with repository defaults.
`branches` is repository-wide, not a per-recipe option.

With no `attribute`, a recipe discovers both standard roots. For example,
`cast.recipe { name = "build" }` discovers `packages` and `checks`.
`discovery = { "hydraJobs", "nixosConfigurations" }` selects those recognized
roots instead. An explicit `attribute` takes precedence and keeps its old,
relative job names. See [job discovery](discovery.md) for all supported roots.

Names contain ASCII letters, digits, dots, underscores or hyphens, are at most
64 bytes, and cannot be `.` or `..`. At most 128 recipes are allowed. Registering
the same name again replaces its declaration without changing its position.
Different recipes may select the same Nix attribute without colliding: job names
are `recipe::attribute`. The job API also supplies `recipe` and `source_attr`.

Lua cache rules are **ordered arrays**, not unordered maps:

```lua
local cast = require("cast")

cast.cache = {
    default = "packages",
    pin = true,
    pin_name = "{recipe}-{name}-{system}",
    no_pin = { "*-temporary" },
    rules = {
        { "kernel-*", "kernels" },
        { "*", "packages" },
    },
}
cast.recipe { name = "release", attribute = "packages" }
```

The first matching rule wins. Patterns match the original Nix attribute's final
component. Pin templates additionally support `{recipe}`; include it when two
recipes would otherwise publish the same pin. Pins remain default-branch-only.

## Files and run context

All paths are relative to the repository root, not `flake_dir`.

| Helper | Result |
|---|---|
| `cast.files.exists(path)` | Whether a regular file or directory exists |
| `cast.files.is_file(path)` | Whether a regular file exists |
| `cast.files.is_dir(path)` | Whether a directory exists |
| `cast.files.read(path)` | UTF-8 contents, at most 1 MiB per read |
| `cast.files.glob(pattern)` | Sorted matching regular-file paths |
| `cast.files.changed(pattern)` | Whether any changed path matches |
| `cast.files.hash(pattern, ...)` | SHA-256 hex digest of the matching files, stable across machines |

Globs use `/` as a literal directory separator; `**` traverses directories.
Absolute paths, `..`, `.git`, special files and symlinks are not readable.
Globs omit symlinks and special files. Reads are capped at 8 MiB total, file
operations at 10,000, and each glob at 20,000 visited entries and 64 directory
levels. Missing reads are errors. `exists`, `is_file` and `is_dir` return false for missing
paths, symlinks, special files and paths below a file.

`cast.context` is read-only and contains `branch`, `commit`, `default_branch`,
`event`, `tag`, `schedule`, `inputs`, `change` (see [changes](integrations.md#changes-and-trust)),
`is_default_branch`, `changed_files` and `changed_complete`. Changed paths are compared against the
commit's **first parent**, including deleted files and both sides of renames.
A root commit lists every tracked file. This is not a comparison against the last
successful CI run, and it is the same for every event, including Build now. Git
fetches include the immediate parents for this purpose. Trigger path filters
(`paths`, `paths_ignore`) use a different range: every commit since the last
head cast observed on that branch, so a multi-commit push is judged as a whole.
A branch seen for the first time is compared against its head's first parent.

Changed-file lists stop at 20,000 paths or 512 KiB of names. A list cut short
sets `cast.context.changed_complete` to false, makes `cast.files.changed`
return true for every pattern, and counts as matching for trigger path filters,
so an oversized change builds rather than being skipped. The repository's rule
decision notes when that happened.

```lua
local cast = require("cast")

if cast.files.changed("src/**") or cast.files.changed("Cargo.lock") then
    cast.recipe { name = "changed-rust", attribute = "checks" }
end
```

## Reusable modules

`require("cast")` returns the same API table as the `cast` global.
`require("team.rust")` loads `.cast/lua/team/rust.lua`, or
`.cast/lua/team/rust/init.lua` when the first path is absent. Modules execute once
per evaluation and may return helpers. Cyclic imports fail. Modules cannot be
loaded from the host, downloaded at runtime or supplied as Lua bytecode.

Recipes can be registered by the module itself or by functions it returns.
Commit the module alongside the configuration so both are pinned to the run.

## Jobs

A job runs a shell script on a worker, inside an environment Nix provides:

```lua
local cast = require("cast")
cast.defaults = { timeout = "30m" }
cast.job { name = "test", shell = ".#ci", run = "cargo test --locked" }
cast.job { name = "lint", packages = { "shellcheck" }, run = "shellcheck scripts/*.sh" }
```

- `name` identifies the job; registering the same name again replaces it.
- `desc` is an optional human-readable description shown by `cast exec --list`.
- `inputs = { "Cargo.toml", "Cargo.lock", "src/**" }` lists workspace globs that
  narrow the content-addressed Action Cache key for remote `cast exec --remote`
  runs. When omitted, `cacheable` defaults to `false`; when set (and `network = false`,
  no `secrets`), `cacheable` defaults to `true`.
- `cacheable = false` explicitly opts a job out of the remote Action Cache.
  Jobs that declare `secrets` are never action-cached.
- `run` is a bash script that runs in the repository checkout with
  `set -euo pipefail`. A non-zero exit fails the job.
- `shell = ".#name"` uses `devShells.<system>.<name>` of the repository flake.
- `packages` lists nixpkgs attribute names (`"python3Packages.pytest"`) or
  flake references (`"github:owner/tool#cli"`), locked once per run. Names come
  from the flake's `nixpkgs` input, or from `build.default-nixpkgs` when the
  repository has no flake or no such input. A repository without a flake can
  still run `packages` jobs.
- Every job gets the base set: bash, coreutils, findutils, grep, sed, tar,
  gzip, git and curl, from the same nixpkgs as `packages`. `shell` and
  `packages` add to it, and their tools come first on `PATH`.
- `system` (default: the server's) and `timeout` (`"90s"`, `"30m"`, `"2h"`;
  default one hour, at most 24 hours).
- `cast.defaults` is a table every job inherits field by field. A job that
  sets `packages` drops an inherited `shell`, and one that sets `shell` drops
  inherited `packages`.
- `needs = { "build", "static" }` names jobs or recipes that must finish first.
  A recipe has finished when all its derivations have; it succeeded when they
  all built or were cached.
- `when = "success"` (the default) runs the job only if everything it needs
  succeeded, and otherwise skips it with `skipped: needs X failed`, which fails
  the run. `"failure"` runs only if something it needs failed, for
  notifications, and ends `unneeded` otherwise. `"always"` runs either way,
  for cleanup. An `unneeded` job never fails a run.
- `optional = true` lets the job, and its environment, fail without failing the
  run.
- `artifacts = { "dist/**", "report.xml" }` lists bash glob patterns, relative to
  the checkout. After a successful run the matching files are stored on the
  server as an artifact named after the job. A Lua job can add more artifacts
  with [`step.artifact`](#run-functions). Each artifact is a tar archive,
  listed by `GET /api/v1/jobs/{id}/artifacts` and `cast artifact list JOB_ID`,
  downloaded from `GET /api/v1/jobs/{id}/artifacts/NAME`, `cast artifact get`
  or the run page. Jobs that `need` this job find its files unpacked under
  `.cast/needs/JOB/`, and a named artifact under `.cast/needs/JOB/NAME/`.
  Sizes are capped by [`[artifacts]`](administration.md#retention), and
  artifacts are deleted after `retention.artifact-age` (default 30 days).
  Files that only run on a host with Nix are [marked](#portable-artifacts).
- `secrets = { "DEPLOY_KEY" }` names secrets the job may read. Lua only ever
  sees the names. A granted secret is exported as an environment variable and
  written to `$CAST_SECRETS/NAME` (mode 0600). A job with secrets runs only on
  a trusted worker. It fails before starting if a secret is missing, or if its
  ref patterns don't match the run's branch or tag. Values are replaced by `***`
  in the job log, including their base64 and URL-encoded forms. That is defence
  in depth, not a guarantee.

- `labels = { "arm-board" }` runs the job only on workers whose policy has all
  these labels (`cast builder policy NAME --label arm-board`).
- `features = { "kvm" }` or `{ "userns" }` relaxes the job sandbox, which
  otherwise blocks new namespaces and devices: `kvm` opens
  `/dev/kvm`, `userns` asks for unprivileged user namespaces. A feature counts
  as a label too, and the worker must also allow it with
  `services.cast-worker.jobs.features`.
- `network = false` gives the job no network at all.
- `resources = { memory = "4G", cpus = 2 }` sets the job's memory limit
  (at most the worker's `jobs.memoryMax`) and a CPU quota.
- `concurrency = "deploy-prod"` runs at most one job of that group per
  repository at a time; the others wait in the queue.
- `cancel = false` lets a started job finish when a newer push supersedes its
  run, for jobs with effects such as deployments. An explicit cancel still
  stops it. If the server stops or crashes while such a job runs, it ends `interrupted`
  instead of being run again, and its run stays pending until someone checks
  the effects and restarts the job with "Restart job" on the run page or
  `cast job restart JOB_ID`. Other jobs interrupted by a stop are simply
  queued again.
- `cache = { key = "cargo-" .. cast.files.hash("Cargo.lock"), paths = { "target", "~/.cargo/registry" } }`
  keeps directories between runs on the same worker. Paths are relative to the
  checkout, or to the job's home with `~/`. Before the job, the cache with that
  key is restored from this ref's caches, or else from the default branch's.
  After a successful job it is saved to this ref's caches only, so a branch can
  never change what the default branch reads. Untrusted changes read but never
  write. Each ref keeps its 8 newest keys of at most 8 GiB. Workers delete
  caches unused for `jobs.cacheAge` (default 14 days) and the least recently
  used beyond `jobs.cacheSize` (default 50G); see [workers](workers.md). A cache
  deleted while a job restores it is skipped, not fatal.
  `cast.files.hash(pattern, ...)` gives a digest of the matching files for
  such keys.

The environment is built like any recipe and is never published; it appears in
the run as `@env::NAME`, and the job as `@job::NAME`. The job then runs on an
enrolled worker with `services.cast-worker.jobs.enable` (see
[worker enrollment](workers.md)), as a fresh systemd `DynamicUser` with a
private `/tmp`, a read-only system, network access and the worker's memory and
task limits. The workspace and the user disappear when the job ends. The job's
output streams to its log like a build log. If the worker fails rather than the
job (copying the environment, the SSH session or the connection), the job runs
once more, preferring another worker. A job's own failure never retries.

### Portable artifacts

A program built with Nix loads its interpreter and libraries from
`/nix/store`, so it fails with "No such file or directory" on a host without
those paths. Cast stores artifacts unchanged but checks each one: an ELF file
whose interpreter, `RUNPATH`, `RPATH` or `NEEDED` libraries point into
`/nix/store`, or a script whose `#!` line does, is marked `nix-linked`. The
job log prints a warning, the run page marks the artifact, and the artifact
listing and `emit` events name up to 100 such files. The mark never blocks an
upload, and [cast-forge](forges.md#releases) refuses to attach such artifacts
to a release unless the emit asks for it.

| The artifact is for | Build it as |
|---|---|
| any Linux | a static recipe (`pkgs.pkgsStatic`, musl); the job tars `step.inputs.RECIPE.out` |
| hosts with Nix | a recipe published to a cache; no file artifact needed |
| containers | a `dockerTools` recipe; the image carries its whole closure |
| a distro package or a dynamic binary | an explicit step: `patchelf --set-interpreter` and `--remove-rpath`, `nix bundle`, or a build inside a distro VM image |

### Run functions

`run` may also be a Lua function. It runs on the worker, inside the same
sandbox, with a `step` table. `cast.files` reads the commit as it was checked
out, even after a command has changed the files that commands run in:

```lua
local cast = require("cast")
cast.job { name = "test", shell = ".#ci", run = "cargo test --locked" }
cast.job {
    name = "release",
    needs = { "test" },
    shell = ".#ci",
    secrets = { "SIGNING_KEY" },
    run = function(step)
        step.group("build", function()
            step.sh("cargo build --release --locked")
        end)
        local version = step.capture("cargo pkgid | cut -d# -f2")
        step.set("version", version)
        step.artifact("dist", { "target/release/app" })
        step.emit("release", { tag = cast.context.tag, version = version })
    end,
}
```

| `step.` | Meaning |
|---|---|
| `sh(script, opts)` | Runs bash in the job environment with `set -euo pipefail`. A non-zero exit raises; with `opts.check = false` it returns `{ code = n }` instead. `opts.cwd` is relative to the checkout and `opts.env` adds variables. |
| `run(argv, opts)` | The same, without a shell: `step.run({ "cargo", "test" })`. |
| `capture(script, opts)` | Like `sh`, returning stdout with surrounding whitespace removed, at most 1 MiB. |
| `group(name, fn)` | Marks a section of the log, with its duration. The web log shows it as a section that folds once it ends and stays open if it failed. Names are 1 to 256 characters on one line. |
| `env` | A table of variables applied to every later command. |
| `context` | A read-only copy of `cast.context`. |
| `workspace` | The checkout's path. |
| `needs.NAME` | `{ status, outputs, artifacts }` for each entry in `needs`. `artifacts` is the directory where the job's artifacts were unpacked, if it has any. |
| `inputs.RECIPE` | Output paths of a needed recipe, such as `step.inputs.static.out`, copied to the worker. A recipe with several derivations maps each attribute to its outputs. |
| `set(key, value)` | Stores a string output, at most 64 KiB in all, that dependents read through `step.needs.NAME.outputs`. |
| `artifact(name, patterns)` | Stores the matching files as artifact `name`, which dependents find under `.cast/needs/JOB/NAME/`. It is uploaded even if the job fails afterwards, so `when = "failure"` and `"always"` jobs can read it; declared `artifacts` are collected only from a job that succeeds. A job has at most 32 named artifacts. The job's own name is reserved for its declared `artifacts` when it has any; otherwise `step.artifact` may use it, and dependents find it under `.cast/needs/JOB/`. |
| `secret(name)`, `secret_file(name)` | A granted secret's value, or the path of its 0600 file. |
| `emit(event, data)` | Publishes a message to the [event feed](reference.md#event-feed) when the job succeeds. `event` matches `[a-z0-9.-]{1,64}`, `data` is a table of at most 64 KiB, and a job may emit 100 messages. Data containing a granted secret's value is rejected. |

A raise anywhere fails the job, and the error carries the `.cast.lua` line.
Lua running in the job can start commands only through `step`. The worker
evaluates `.cast.lua` again with the run's recorded context and checks that it
registers the same job as the plan did. A difference fails the job with
"configuration is not deterministic".

### Running a job locally

```sh
cast exec test
cast exec release --event tag --tag v1.2.0 --secret SIGNING_KEY=@key.txt
cast exec lint --only --input level=strict
```

`cast exec JOB` runs a job of the current checkout the way a worker would. It
needs no server:

1. it evaluates `.cast.lua` in the same isolated Lua worker cast uses, with
   the local context: current branch and commit,
   `--event` (default `push`), `--tag` and `--input`;
2. builds the job environments with local Nix;
3. builds needed recipes with `nix build`; one without an `attribute` builds
   every derivation of this system under its discovery roots, keyed by
   attribute path in `step.inputs`;
4. runs needed jobs first, unless `--only` is given (then their results count
   as successful), passing their artifacts
   and outputs on;
5. runs each job with `cast-step` in a bubblewrap sandbox, as the current user,
   seeing `/nix`, `/etc`, `/bin` and `/usr` read-only like a worker's job unit.
   `--no-sandbox` runs it, and the Lua evaluation, directly.

The checkout includes uncommitted and untracked files that git doesn't
ignore. `--secret NAME=VALUE` or `NAME=@FILE` supplies a secret. `step.emit`
messages are printed instead of being published. If the job has artifacts,
they are saved to `.cast-exec/JOB/NAME.tar`, with a warning for
[nix-linked](#portable-artifacts) files.

## Schedules and inputs

```lua
local cast = require("cast")

cast.schedule { name = "nightly", cron = "17 3 * * *" }
cast.input { name = "seconds", default = "600", description = "fuzzing time" }

if cast.context.event == "schedule" then
    cast.job { name = "fuzz", packages = { "cargo" },
        run = "cargo fuzz run parser -- -max_total_time=" .. cast.context.inputs.seconds }
else
    cast.recipe { name = "build" }
end
```

`cron` takes five fields (minute, hour, day of month, month, day of week), in
UTC. Each field can be `*`, a value, a range `a-b`, a list `a,b`, or a step
`*/n`. As in cron, a day-of-month and a day-of-week restriction match when
either one does. A due schedule starts one run of the default branch head, with
`cast.context.event` set to `schedule` and `cast.context.schedule` set to its
name. Schedules come from the repository's last resolved rules. A new schedule
starts counting when the server first sees it, and missed minutes collapse into
the latest one, so downtime never causes a burst of runs.

`cast.input` declares a value a manual run can give.
`cast repo run team/project --input seconds=60`, the "Run with inputs" form on
the repository page (or
`POST /api/v1/repos/{owner}/{name}/dispatch` with `{"inputs":{...}}`) starts a
run of the default branch. Undeclared names are rejected, an input without a
default must be given, and values are capped at 4 KiB. Every run sees all
declared inputs in `cast.context.inputs`, with defaults filled in. Each
distinct set of values is a separate run. Up to 32 schedules and 32 inputs may
be declared.

## Execution, errors and restarts

The worker exposes selected base, string, table, math and UTF-8 functions. It
does not expose `io`, `os`, `debug`, `package`, filesystem loaders, dynamic `load`,
bytecode dumps, randomness, coroutines or garbage-collector controls. `print`
produces bounded evaluation-log diagnostics, not a separate shell command.

Workers run in mandatory user/PID/network namespaces with a read-only checkout,
no Nix daemon socket and a cleared environment. Only the executable, Nix store,
request file, devices and private temporary filesystem are mounted. Process
limits bound address space, CPU, descriptors and output; the VM additionally
enforces a total fuel budget and checks memory between execution slices.

The administrator's `[lua]` settings are `fuel` (default 5,000,000), `memory-bytes`
(64 MiB) and `timeout-ms` (5,000). Scripts cannot increase these limits. VM memory
checks are not exact allocation quotas; OS limits contain overshoot. Configuration
errors and resource failures fail the run before build scheduling. Cancellation
and server shutdown terminate the worker process group.

Resolved settings and recipes are persisted in the run. Restarts replay that
plan and re-evaluate its Nix derivations at the same commit; they do not rerun Lua
against changed server context. A per-job restart evaluates its owning recipe and
replaces only the selected job. New commits produce new configuration evaluations.

## Repository trigger rules

Use **Repository → Rules** for projects without a configuration file, or assign
the same settings in `.cast.lua`. The file on the **registered default branch**
controls scheduling and overrides UI defaults; invalid Lua fails closed rather
than falling back to UI settings, and queues no build. When the policy cannot be
loaded for an infrastructure reason, such as a Lua worker timeout, polling keeps
the last good rules and retries the load on the next poll. The selected build
commit supplies its own recipes. UI defaults apply to that build only when it
has no `.cast.lua`.

```lua
cast.trigger = {
    mode = "tag",
    branches = { "main" },
    branches_ignore = {},
    tags = { "v*" },
    tags_ignore = { "*-rc*" },
    paths = {},
    paths_ignore = { "docs/**", "*.md" },
    manual = true,
}
cast.cache = { pin = true, pin_name = "{name}-{system}" }
cast.recipe { name = "release" }
```

The modes are `push`, `tag`, `push_or_tag` and `manual` (no automatic builds).
Empty `branches` means the registered default branch. With nonempty branches,
only those patterns match; exclusions win. Tag mode requires a nonempty `tags`
list. Fields are glob arrays, not regular expressions. File globs use `/` as a
separator: `src/**` includes descendants. An eligible changed file must match
an include (if provided) and not match an exclude. A docs-only change can therefore
be skipped even if other ignored paths also changed. Deleted paths are included.

Both lightweight and annotated tags are supported. A tag can be created before
its commit is merged; it becomes eligible once that commit is reachable from an
allowed branch, including through a merge commit. Cast builds the tagged commit,
not the later merge commit. On first enabling a tag policy, only the newest
eligible tag per branch is scheduled, ordered by commit time and tag name for
ties. Older eligible tags form the baseline. Changing the mode or the tag
patterns starts a new baseline the same way; other rule edits, such as branch or
path filters, keep it. Saving repository settings keeps the observed branch
heads, so the next push comparison is not the whole tree. Subsequent matching tags and moved
tags are handled once per branch/name/commit. Tags still outside the branch wait
for a later merge. Push and tag events for the same commit have separate history;
new pushes do not cancel tag builds.

Push path filters compare against the previous observed head, covering multiple
commits between polls. Tag filters compare against the previous processed release.
The first comparison on a branch uses its head's first parent, and only a root commit
lists all tracked files. A skipped change advances that
comparison baseline. Git references and policy decisions survive daemon restarts.

`Build now` bypasses path filters, but respects branch selection, tag-only mode
and `manual = false`. It targets the registered default branch; tag-only mode
selects its newest eligible tag and refuses an untagged branch. It refreshes Lua
and UI fallback settings, retries failures and reuses successful Nix outputs.
Ordinary **Restart** still replays its persisted recipe plan.

The Rules form also exposes `flake_dir`, `attribute`, `lock_file`, cache routing,
pin enable/name and excluded outputs. It can select a nested flake without adding
a file. Pinning remains opt-in and only promotes builds on the registered default
branch; `{name}-{system}` keeps architecture-specific outputs separate. UI changes
do not rewrite repository files or silently override a checked-in configuration.

Lua is evaluated in the existing isolated worker both for policy discovery and
for building. `cast.context.event` is `policy`, `push`, `tag`, `manual` or `check`;
`cast.context.tag` is the selected tag or nil. Recipe conditions should allow
policy inspection when referring to event-specific context. No registered recipes
still means no jobs; a rules-only file should register the default recipe as in
the examples above. File/UI errors and the last scheduling decision are visible
on the Rules page. Limits are 64 patterns per field, 64 matching branches, 2048
matching tags, and 64 newly queued runs per scan.

### Local configuration check

```sh
cast admin check-recipes ./repository --branch main --default-branch main
```

This reads the current checkout's files and Git HEAD, uses the same isolated Lua
worker as the daemon, and prints the resolved plan and diagnostics as JSON. It
does not read server configuration, open a database, run Nix evaluation or build
anything, unless `--repo OWNER/NAME` is given: then it opens the server's
database and also exits with status 2 when the plan would publish to a cache
that repository's allowlist forbids. A run reports the same in its evaluation
log and in its manifest's `disallowed_caches`. A script error exits with status
2. Local uncommitted file edits are
visible to this command; changed-file context still compares committed HEAD to
its parent. The daemon always uses its exact-commit checkout.

Use `oslo make test-lua`, `oslo make test-lua-worker` and `oslo make test-lua-vm`
from the Nix dev shell for the engine, actual isolated worker/CLI and remote-build
acceptance. The worker suite explicitly exercises namespace isolation, allocation
failure, output limits, cancellation and descendant cleanup.
