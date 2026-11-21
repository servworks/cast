# Job discovery and manifests

New repository defaults discover `packages` and `checks` from the exact queued
Git revision. A missing root is empty, not an error. If both roots have no
derivations, evaluation fails rather than reporting a successful build.

Existing saved `attribute` selections are explicit: `attribute = "checks"`
continues to select only checks with the same relative attribute names. To use
automatic discovery in repository settings, omit `attribute` or set it to `null`.
`.muros.lua` still takes precedence over server/UI repository settings. A Lua file
starts with no recipes; register a recipe to opt into discovery there.

```lua
local muros = require("muros")
muros.discovery = { "packages", "checks", "hydraJobs" }
muros.recipe { name = "build" }
```

`discovery` is a nonempty list of distinct recognized roots:

| Root | Selected derivations |
|---|---|
| `packages` | Package outputs for each declared system |
| `checks` | Check outputs for each declared system |
| `hydraJobs` | Derivations in the explicit job hierarchy |
| `nixosConfigurations` | Each configuration's `config.system.build.toplevel` |
| `darwinConfigurations` | Each configuration's `system` derivation |
| `formatter` | Formatter packages, without running them |
| `devShells` | Development-shell derivations, without launching shells |

`apps`, arbitrary namespaces and flake inputs are not recursively scanned.
Custom namespaces require an explicit `attribute`. Discovery never activates a
configuration or launches an application. Administrator-configured post-build
hooks retain their existing behavior.

Automatic job names include the root, for example
`build::packages.aarch64-linux.example`. Explicit selectors preserve their
existing names. Every named output of a selected derivation is requested.
Aliases retain separate statuses, roots and publication identities; completed
derivations are reused within a run. Deterministic build failures can be reused
across aliases, but infrastructure/publication failures are not build-failure
reuse candidates. Manual failure-reuse bypass still applies.

The execution system comes from the derivation, not its flake attribute path.
A cross-compiled ARM artifact with an x86_64 build system requires an x86_64
worker, not an emulated ARM worker. Required system features constrain selection.
Unsupported jobs fail explicitly instead of being omitted.

On x86_64, `oslo make test-worker-policy` cross-assembles and links an actual
AArch64 ELF on the native SSH worker, checks its header and original derivation
identity, and verifies the Nix-reported execution endpoint. ARM execution is not
enabled for that test; cross-compilation does not require an emulated ARM worker.

## Evaluation history

```sh
muros run manifests RUN_ID
```

`GET /api/v1/runs/RUN_ID/manifests` returns evaluation snapshots, newest first.
Each record has its own ID, creation time and versioned content. Records are
append-only, including re-evaluations of restarted jobs; deleting a run deletes
its records. Existing runs are not retroactively assigned invented manifests.

Version 1 records the source revision, resolved repository configuration,
selection roots, unselected recognized roots, source lock-file SHA-256 digests,
attributes, derivations, output names, execution requirements, cache observations,
alias identities and execution-verified builder candidates with blocking reasons.
Required feature labels remain operator declarations. Lock
contents are not exposed: digests identify committed input locks without leaking
credential-bearing URLs. Missing locks are recorded as null. When the repository
commits no lock, or its lock misses inputs, muros locks those inputs to the newest
revision their `flake.nix` URL names while planning the run, without writing to
the repository. That lock is stored with the run, so every evaluation of the run
and every restart use the same revisions, and the manifest records only its
`generated_lock_sha256`. A new run locks again. Candidates and cache states are
planning observations, not proof of execution on a particular machine. Worker
readiness comes from [explicit probes](workers.md); actual job endpoint provenance
is separate from candidate selection.

Each job entry records an `error_sha256` digest instead of the raw evaluator
output. A manifest is capped at 32 MiB: past that, `jobs` stops and
`jobs_truncated` is true, while `job_count` still gives the full count. An
evaluation producing more than `eval.max-jobs` jobs (default 20 000, counting
each CI job and its environment as two) fails, an
evaluator line may not exceed 4 MiB, and each stored evaluation error is cut to
16 KiB.

An explicit Lua no-recipe result has `empty_reason`; other empty selections fail.
Evaluation errors may leave a partial manifest. Failures before configuration or
input-lock validation completes have an evaluation log but no manifest.

## Controller execution policy

Evaluation explicitly disables import-from-derivation and inherited remote
builders. A flake requiring IFD fails with a diagnostic rather than building
while it is evaluated. This is an intentional restriction, not a silent fallback.

Realization uses the registered SSH machine list, `max-jobs = 0`, an unavailable
controller execution platform and no extra local platforms. Regression fixtures
exercise both ordinary and `preferLocalBuild` dependencies. Nix's built-in
fetching/substitution and the controller's evaluation remain local; the policy
is about executing package build commands, not prohibiting store operations.
These options are not an isolation boundary against a trusted Nix administrator.

`oslo make test-discovery` runs real, input-free Nix evaluations and negative
controller-execution fixtures. `oslo make test-builders` exercises pinned SSH,
remote realization and the unavailable-builder path in disposable VMs.
