# Muros CI/CD

**Status: deferred proposal.** Recorded for a future discussion, not an active
implementation plan or a commitment to support the example API below. Current
work remains focused on Muros's existing Nix build and publication flow.

## Current foundation

- A root `flake.nix` automatically builds `checks` without configuration. Optional
  root `.muros.lua`, evaluated by pinned upstream Luna, overrides defaults for
  special layouts and settings. TOML and alternate Lua filenames are unsupported.
- Settings are assigned and named Nix recipes are registered with
  `muros.recipe { ... }`. Lua conditions and repository-local modules select work;
  Nix still evaluates and builds existing flake targets.
- Muros provides scheduling, remote Nix builds, logs, cancellation, retries,
  persisted plans, output retention, Attic publication, authentication and a UI.
- Signed Gitea and GitHub branch-push webhooks and aggregate commit statuses
  already exist. Statuses link to Muros's run pages. The webhook worker observes
  the registered remote's current branch head; it is not an every-event workflow
  engine. Pull-request events and tags are not currently supported.
- A disposable real Gitea test has passed with Lua-selected recipes, remote Nix builds
  and status delivery while Gitea Actions was disabled. Detailed evidence and
  verification boundaries are recorded in [IMPLEMENTATION.md](IMPLEMENTATION.md).

## Intended experience

The `.build.lua` name below is a tentative future idea only, not a filename
supported by current Muros. Current Nix configurations use `.muros.lua`; a future
workflow filename remains a separate decision if this proposal is resumed.

```text
Push or another supported event in Gitea
  -> Gitea notifies Muros
  -> Muros resolves the revision and reads its root .build.lua
  -> Muros runs the selected jobs and publishes their outputs
  -> Gitea displays the result with a link to Muros
```

After operator setup of the connection, repository registration, webhook and
credentials, `.build.lua` would be the only Muros-specific repository config.
Existing project files still apply: Nix jobs need their flake definitions, Rust
projects need Cargo manifests, and so on. Adding the Lua file alone does not
configure or authorize a connection to a forge.

## Gitea integration boundary

The proposed direction is an **external CI/CD service integrated with Gitea**,
not a replacement implementation of Gitea Actions. Gitea sends events; Muros
interprets Lua, executes work and reports statuses. No Actions YAML is needed
for that external integration, and detailed logs remain in Muros.

[Gitea Actions](https://docs.gitea.com/usage/actions/quickstart/) uses YAML
workflows and does not automatically discover `.build.lua`. Showing Muros jobs
inside the native Actions UI would require a separate integration decision.
It is not implied by support for webhooks or commit statuses. Gitea also supports
[required status checks](https://docs.gitea.com/usage/access-control/protected-branches/)
for merge policies; the correct PR revision and reporting context would need
explicit treatment when PR workflows are added.

## Possible workflow additions

These are future capabilities, not features enabled by the filename change:

| Area | Possible scope |
| --- | --- |
| Triggers | Pushes, pull requests, tags and manual runs; explicit event/ref context and revision selection. |
| Jobs and steps | Named jobs, sequential steps, dependencies, parallel execution, conditions and matrices. |
| Execution | Existing Nix builds alongside isolated command jobs invoking Cargo, Make, CMake or other project tools. |
| Artifacts | Declared outputs, transfer between jobs, downloads, retention and release publication. |
| Results | Aggregate and possibly per-job statuses, with consistent cancellation, failure and skipped-job semantics. |
| Deployment | Protected environments, approvals, scoped credentials and safe retry/recovery behavior. |

Muros would coordinate existing build tools rather than replace their compiler
rules, package resolution or fine-grained incremental build engines.

## Illustrative future Lua API

**Not implemented.** `job`, `steps`, `needs`, `run` and `nix` below illustrate the
idea only; names and semantics must be agreed before implementation. This is not
a valid configuration for the current release. Runner and toolchain selection
are deliberately unresolved in this sketch.

```lua
local ci = require("muros")

ci.job {
    name = "test",
    steps = {
        { run = { "cargo", "test", "--locked" } },
    },
}

ci.job {
    name = "package",
    needs = { "test" },
    steps = {
        { nix = "packages.x86_64-linux.default" },
    },
}
```

The configuration should continue to assign settings, register descriptions and
return nothing. Lua computes the plan; the host validates and executes it.
The existing `muros.recipe` Nix API must retain its current behavior.

## Boundaries to preserve

- **Configuration is not execution.** The isolated Lua evaluator must not gain
  shell, network or secret access just because jobs can request commands.
- **Build isolation is separate.** Generic workers need isolated workspaces,
  resource limits, controlled environments, toolchains and network policies.
- **Repository code cannot grant itself privileges.** Server-side policy must
  control secret access and deployment authorization. Forked PRs must not receive
  trusted credentials or gain them by changing their Lua configuration.
- **Plans and artifacts must survive lifecycle events.** Preserve immutable
  resolved plans, cancellation, retry, crash recovery and publication identity;
  define how dependency outputs and side-effecting deployments behave on retry.
- **Caches require a correctness contract.** Changed-file conditions select work;
  they are not sufficient cache keys. Uncontrolled command jobs should not claim
  reusable results. Toolchains, inputs, environment and dependency outputs matter.
- **Keep Nix's existing guarantees.** Generic artifacts must not be disguised as
  Nix store paths or weaken current roots, Attic publication and failure reuse.

## Questions for a future discussion

1. Is external CI with status links sufficient, or is native Actions UI integration
   a requirement?
2. Which job model and execution environment should the first non-Nix backend use?
3. How should PR head versus merge revisions, fork trust and secrets be handled?
4. Should statuses be aggregate, per-job, or both? How should skipped work interact
   with required checks?
5. Which artifact and deployment capabilities are actually needed first?

If resumed, settle these contracts before adding a generic runner. Start with
Nix plus one isolated command backend rather than promising universal Actions
compatibility or building a new package manager. Until then, this document does
not expand the active scope or authorize implementation or deployment.
