# Luna integration

## Objective and boundary

Fully integrate the owner's upstream Luna library for repository recipes and
conditions based on repository files and run context. Lua chooses recipes; Nix
continues to evaluate derivations and perform reproducible builds. Existing
This plan records the original implementation. The current contract automatically
builds root `flake.nix` checks, with optional `.muros.lua` overrides. No alternate
Lua or repository TOML is read; server TOML remains supported. Historical filename
fallback acceptance below is superseded. Live deployment
is deferred; acceptance uses disposable infrastructure.

Use `https://github.com/onix-os/luna`, pinned to upstream main commit
`8b370fc7975cc9a3fbf18c07d9250d63aa2bbca6`. No local path dependency or changes
to the separate Luna checkout. Upstream differs from the local native-JIT
branch and must be inspected and tested independently.

## Contract

1. Configuration precedence is `.muros.lua`, `muros.lua`, followed by the
   existing TOML precedence. An invalid higher-priority file is fatal, never
   silently ignored. Configuration is read from the exact checked-out commit.
2. Settings are assigned on `muros`; named Nix recipes are registered with
   `muros.recipe { name = ..., attribute = ... }`. Ordinary Lua conditionals,
   loops and functions work. The configuration chunk returns nothing.
   Registrations are keyed by name, with deterministic replacement/order.
   Lua configurations start with zero recipes: all conditions false means no
   jobs, not an accidental fallback build. TOML retains its implicit recipe.
3. Recipes inherit repository defaults and can override flake directory,
   attribute, lock file and publishing configuration. Ordered cache rules retain
   their precedence. Unknown settings, invalid paths and malformed recipes fail
   with source/line diagnostics rather than silently changing behavior.
4. `muros.files` provides bounded repository-only existence/type checks, reads
   and deterministic globs. `muros.context` exposes explicit branch, commit and
   default-branch information. Changed-file conditions use the commit's first
   parent (all files for a root commit), not mutable state from another run.
   Absolute paths, traversal, Git internals, special files and symlink escapes
   are denied. Deleted paths remain available to changed-file matching.
5. `require("muros")` returns the same API table. Reusable source modules are
   loaded only from the checked-out repository's `.muros/lua/` directory, cached
   per evaluation, with bounded input and cycle detection. No system Lua search
   path, C loader, shell commands, network or secret access.
6. Lua executes in a dedicated worker process with mandatory namespaces,
   read-only repository access, no network or daemon socket, cleared environment,
   an API allowlist, total fuel, wall-clock, memory and output limits. VM fuel
   and slice-granular memory alone are not OS isolation. Cancellation and daemon
   shutdown kill/reap the worker. Errors and diagnostics reach the evaluation log.
7. Persist the fully resolved recipe plan with each run. Multiple recipes produce
   distinct, stable job identities while preserving original Nix attributes in
   metadata. Restarts, per-job retry, failure reuse, roots, publishing, CLI and UI
   must retain the correct recipe association. No script can override server
   authorization, credentials, resource ceilings or arbitrary post-build commands.
8. Provide an offline administrative recipe-check command using the same loader,
   worker and validation as the daemon, without opening a server database.
9. Document the real API, precedence, limits, security and migration. Include
   executable examples and use Lua for this repository's self-hosted CI once
   equivalent behavior has been proved. Keep README's Name section last.

## Acceptance checklist

- [x] Upstream Git dependency pinned in Cargo.lock; clean Nix builds vendor it.
- [x] Typed resolved plans, inheritance, ordered publication rules and snapshots.
- [x] Lua recipes, all-false conditions, files, context and reusable source modules.
- [x] Adversarial validation: source/module errors, cycles, invalid output,
      filesystem escape, unavailable host capabilities, CPU/memory/output limits.
- [x] Worker isolation, bounded diagnostics, cancellation and process cleanup.
- [x] Multiple real recipes evaluate/build remotely; identities and logs visible
      through actual CLI/API/UI; unchanged TOML behavior still passes.
- [x] Changed-file selection, failure/retry, per-job restart, recovery, cache hits,
      roots and publication retain correct resolved recipe behavior.
- [x] Offline recipe-check command and documented examples exercised.
- [x] Full native Rust gates, clean Nix CI/docs, affected integration VMs.
- [x] Actual Lua-configured disposable self-hosted CI and both final static
      architectures verified, with ARM emulation explicitly identified.

## Progress

- Inspected upstream main independently in `/tmp/muros-luna-upstream.O0qbzX`.
  It has no native-JIT feature and is not the local branch previously reviewed.
- Confirmed the existing pipeline is single-attribute and snapshots TOML-derived
  settings; multiple named recipes require pipeline and publication integration,
  not just adding a Lua parser.
- Engram tools are unavailable. Repository handoffs record decisions and user
  constraints; no persistent memory-folder edits are authorized.
- Implemented the engine, descriptor-relative no-symlink file helpers, source-only
  module loader, typed snapshots and upstream dependency. Eight focused engine
  tests pass. The worker uses mandatory bubblewrap isolation and OS resource
  limits; its actual native worker/CLI suite passes all four tests.
- Integrated multiple recipe evaluation, independent evaluator root directories,
  namespaced jobs, original-attribute metadata, per-recipe cache selection and
  persisted-plan replay for full/per-job restarts. Existing TOML retains its
  implicit unnamed recipe. Git fetches now include immediate parents, with a
  test covering added and deleted paths after a shallow checkout.
- Native verification `/tmp/muros-luna-verify-02.log` passes 134 tests, seven
  explicit opt-in skips (three browser, four worker), fmt/check/Clippy/rustdoc.
  `/tmp/muros-luna-worker-02.log` explicitly runs all four worker tests: pass.
  Documentation builds: 14 pages, 403 local links/assets.
- Lua VM attempt 01 reached two successful remote jobs but failed a fixture
  assertion that treated the API's completed-output list as a map. The fixture
  was corrected without changing production output behavior.
- `/tmp/muros-luna-vm-02.log` exits zero, `MUROS_LUA_RECIPES_OK`, 23.08 seconds:
  two actual SSH recipes with colliding source attributes, CLI/UI identity,
  selected-job restart, changed-file conditions, empty plan, script/fuel errors,
  subsequent successful run and retained state after daemon restart.
- `.muros.lua` now declares the real self-host CI recipe; a documentation test
  proves its resolved Nix target/cache equal the legacy `.muros.toml` values.
  The actual Lua-configured self-hosted build remains an outstanding gate.
- Clean Nix CI attempt 01 exposed a source-filter omission: the new executable
  documentation test includes README.md, which crane's Cargo-source filter did
  not retain. The filter now includes that exact file, alongside Lua sources.
  Keep the documentation assertion; do not skip it to make the build pass.

## Final acceptance audit

### Contract-by-contract evidence

| Contract | Current implementation and acceptance evidence |
|---|---|
| 1. Precedence and pinned checkout | `recipes::source_name`, `git::checkout`, core precedence tests, and Lua VM 04's deliberately invalid lower-priority TOML. |
| 2. Registration and empty plans | Core keyed-order/inheritance tests, native executable documentation, and Lua VM 04's all-false run. |
| 3. Overrides and strict validation | Typed snapshots/cache-rule tests, immediate native API validation/source-line tests, and real per-recipe Attic/pin assertions in VM 04. |
| 4. Files and changed-file context | Descriptor-relative no-follow opens and bounded glob/read implementation; escape/size tests; Git root/deletion/depth-two tests; real changed-file VM selections. |
| 5. Reusable source modules | Core cached/cyclic/binary/module-source tests, real VM helper, and isolated static x86 module smoke. |
| 6. Worker containment and lifecycle | Seven explicitly enabled worker tests, including host network/file/write denial, allocation failure/recovery, diagnostics limits and actual descendant reaping; mandatory nested-container Lua passed. |
| 7. Persistence and downstream behavior | Lua VM 04 verifies stable names, original attrs, CLI/UI output, separate real caches/pins, changed-context plan replay, cache hits, failed-result reuse and selected retry; pipeline/golden/reuse/publish-queue/publish/retry regressions passed. |
| 8. Offline checking | Actual worker CLI test uses a nonexistent server config; native documentation fixtures and static x86 smoke use the same production entrypoint. |
| 9. Documentation and self-host use | Executable examples, equivalent `.muros.lua` versus TOML settings, clean Nix mdBook (14 pages/403 links), README Name last. Actual selfhost retry 02 passed: three Lua-selected CI jobs built over SSH and their complete closures published to Attic. |

Final release acceptance passed for both x86_64 and AArch64. ARM compilation and
execution used binfmt emulation, not native ARM hardware. The final current-source
Nix CI invocation passed after successful selfhosting. Both release make recipes
were rerun against the current tree and reused the same accepted store outputs,
then passed static ELF, isolated Lua/module and HTTP/import checks again.

The worker audit now passes nine core and seven explicitly enabled worker tests.
Source/line locations are attached to native API errors; settings and recipe
declarations validate at registration, and reserved API replacement is rejected.
Real sandbox probes deny host files, checkout writes and host loopback connections.
Cancellation and timeout tests track only their own descendants and require every
tracked PID to disappear, including reaping. A native 1 GiB allocation aborts only
the OS-limited worker; a subsequent worker successfully evaluates a recipe.

Expanded Lua VM attempt 04 passed (`MUROS_LUA_RECIPES_OK`, 89.37 seconds):
two actual Attic caches and deployment pins, resolved-plan replay after changing
the repository's default branch, selected/full restart, cache hits, failed build,
same-tree failure reuse, explicit retry and unchanged sibling identity. Attempt
03 correctly declined failure reuse for a changed tree; the fixture was corrected
to use an empty commit, without relaxing the production reuse contract.

Final x86_64 static binaries passed ELF/sparse-environment checks, actual isolated
Lua modules/conditions, and HTTP/import smoke. Output:
`/nix/store/la9wl9zxs0w4l85rj3p4qxlas91m2gr7-muros-static-x86_64-unknown-linux-musl-0.1.0`.
The AArch64 package is
`/nix/store/5plqmh6d20424cm9vx55mag6mkjsf063-muros-static-aarch64-unknown-linux-musl-0.1.0`.
Final current-source Nix CI, Lua-configured selfhosting and nested-container gates
also passed. No acceptance gate remains pending.

Clean Nix retry 02 passed, but selfhost attempt 01 exposed evaluation-time network
fetching by Crane's default Git vendoring. The exact upstream Git source now has
a fixed output hash in crane.nix; selfhost retry 02 passed. This remains an
upstream dependency, not a local path override. The expanded Lua VM adds real
Attic/pin routing, replay under changed default-branch context, failure reuse and
selected-job retry. Nested-container regression now also exercises a Lua run.

The integration contract and all acceptance gates are satisfied. Logs for the
last current-tree release checks are `/tmp/muros-luna-verify-static-final.log` and
`/tmp/muros-luna-verify-static-aarch64-final.log`, each with exit 0. The source and
lockfile still pin upstream Luna; no local path override is used. No live
deployment or workspace commits have been performed.

## Canonical configuration filename follow-up (2026-11-09)

Historical checkpoint: this filename decision is superseded by the return to
`.muros.lua` below. The following test evidence describes the earlier snapshot.

The repository entrypoint is now `.build.lua`, ahead of the legacy Lua and TOML
filenames. Registration syntax, source modules and persisted plans are unchanged.
Native verification, all seven actual worker tests and rendered documentation
passed. The real Gitea VM passed using `.build.lua`, an intentionally invalid
lower-priority Lua file, remote Nix builds and commit-status delivery with Actions
disabled. Its log is `/tmp/muros-build-lua-forge-vm.log` (exit 0).

The static release paths documented above predate this filename change and were
not rebuilt. The broader CI/CD job/step API, PR/tag events, generic command jobs
and deployment policies remain proposals, not implemented capabilities.

## Canonical filename restored to `.muros.lua` (2026-11-09)

The user chose `.muros.lua` for the current Nix-specific configuration. It is
again the first supported filename, followed by `muros.lua` and the legacy TOML
names. `.build.lua` is no longer accepted by the loader; it remains only a
tentative future filename in the deferred CICD.md proposal.

The root selfhost configuration, documentation, executable examples and all
affected fixture paths now use `.muros.lua`. Native verification passed 136 tests
with ten explicit skips; the seven actual worker tests were separately enabled
and passed. Documentation passed with 14 pages and 405 local links/assets.
Logs are `/tmp/muros-canonical-name-{verify,test-lua-worker,docs}.log`, all exit 0.
Static packages and integration VMs were not rebuilt/rerun for this adjustment.
