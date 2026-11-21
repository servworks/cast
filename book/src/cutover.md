# Moving from Gitea Actions

Muros replaces an Actions runner with Nix-built job environments, a Lua plan
and a generic integration API. A repository moves over in five steps.

1. **Enable jobs on a worker.** Set `services.muros-worker.jobs.enable` (see
   [worker enrollment](workers.md)). Mark workers that may receive secrets
   with `muros builder policy NAME --trusted`.
2. **Describe the CI shell.** Add a `devShells.<system>.ci` to the flake with
   the tools the workflows installed with `setup-*` actions, or list
   `packages` per job.
3. **Translate the workflows** into `.muros.lua`, using the table and the
   example below, and try each job with [`muros exec`](recipes.md#running-a-job-locally).
4. **Connect the forge.** Run [`muros-forge`](forges.md) with an integration
   token so pushes and pull requests start runs and statuses appear on
   commits. Point the repository's webhook at it.
5. **Turn Actions off.** In Gitea, open the repository's settings and disable
   *Actions* under *Units*, or set `has_actions = false` with
   `PATCH /api/v1/repos/{owner}/{repo}`. Delete `.gitea/workflows/` once
   Muros has run the same checks.

## Concepts

| Gitea Actions | Muros |
|---|---|
| `on: push` with `branches` | default branch, `muros.branches` or `muros.trigger` |
| `on: push` with `tags` | `muros.trigger = { mode = "tag", tags = { "v*" } }`; `muros.context.tag` |
| `on: pull_request` | pull request webhooks through `muros-forge`; [trust](integrations.md#changes-and-trust) is decided by Muros |
| `on: schedule` | `muros.schedule { name, cron }` |
| `workflow_dispatch` inputs | `muros.input { name, default }` and `muros repo run` |
| `runs-on` | `labels = { ... }` and `system` |
| `steps: - run:` | `run = "..."`, or `step.sh(...)` in a run function |
| `uses: actions/setup-*` | `shell = ".#ci"` or `packages = { ... }` |
| `needs:` | `needs = { ... }`, which can also name recipes |
| `if: failure()`, `if: always()` | `when = "failure"`, `when = "always"` |
| `continue-on-error: true` | `optional = true` |
| `actions/cache` | `cache = { key, paths }` |
| `actions/upload-artifact` | `artifacts = { ... }` or `step.artifact(name, paths)` |
| `secrets.NAME` | `secrets = { "NAME" }`, granted per ref pattern |
| `concurrency:` | `concurrency = "group"` |
| deployment jobs | `cancel = false`, secrets limited to `main` or `v*` |
| release actions | `step.emit("release", { tag = ..., artifacts = true })` |

## A worked example

Four workflows (tests, a tagged release, nightly fuzzing and a book
deployment) become one `.muros.lua`:

```lua
local muros = require("muros")
local ctx = muros.context

muros.defaults = { shell = ".#ci" }
muros.cache = { default = "packages", pin = true, pin_name = "{name}-{system}" }

-- tests.yml
local checks = {
    fmt = "cargo fmt --check",
    clippy = "cargo clippy --all-targets -- -D warnings",
    test = "cargo test --locked",
}
for name, command in pairs(checks) do
    muros.job {
        name = name,
        cache = { key = "cargo-" .. string.sub(muros.files.hash("Cargo.lock"), 1, 16), paths = { "target" } },
        run = command,
    }
end

-- nix-cache.yml and release.yml: pure builds, published, then attached to a release
if ctx.event == "tag" and ctx.tag:match("^v") then
    for _, system in ipairs({ "x86_64-linux", "aarch64-linux" }) do
        muros.recipe { name = "static-" .. system, attribute = "packages." .. system .. ".app-static" }
    end
    muros.job {
        name = "release",
        needs = { "static-x86_64-linux", "static-aarch64-linux" },
        cancel = false,
        artifacts = { "app-*.tar.gz" },
        run = function(step)
            for _, system in ipairs({ "x86_64-linux", "aarch64-linux" }) do
                local output = step.inputs["static-" .. system].out
                step.sh("tar -C " .. output .. "/bin -czf app-" .. system .. ".tar.gz app")
            end
            step.emit("release", { tag = ctx.tag, artifacts = true })
        end,
    }
end

-- fuzz.yml
muros.schedule { name = "nightly", cron = "17 3 * * *" }
muros.input { name = "seconds", default = "600" }
if ctx.event == "schedule" or ctx.event == "manual" then
    for _, target in ipairs({ "fuzz_parse", "fuzz_lexer" }) do
        muros.job {
            name = target,
            optional = true,
            timeout = "45m",
            run = "cargo fuzz run " .. target .. " -- -max_total_time=" .. ctx.inputs.seconds,
        }
    end
end

-- book.yml
if ctx.is_default_branch then
    muros.job {
        name = "book",
        secrets = { "PAGES_SSH_KEY" },
        concurrency = "pages",
        cancel = false,
        run = function(step)
            step.sh("mdbook build book")
            step.sh("rsync -a --delete -e 'ssh -i " .. step.secret_file("PAGES_SSH_KEY") .. "' book/book/ pages@web:/srv/app/")
        end,
    }
end
```

Store the deployment key once, limited to the default branch:

```sh
muros secret set PAGES_SSH_KEY --repo team/app --ref main < pages_key
```

Runs, logs and artifacts appear in the Muros web interface. Commit statuses
`muros` and `muros/JOB` appear on the forge through `muros-forge`, and the
release appears on the tag with both archives attached.

## This repository

Muros moved its own CI this way, and its `.github/workflows` are gone.

- **Checks.** `tests.yml` ran on every push and pull request. `.muros.lua` now
  runs `fmt`, `clippy` and `test` in `.#ci`; the PostgreSQL, browser and
  bubblewrap suites as jobs in `.#default` with the `userns` feature; and each
  NixOS VM test as a `vm-*` recipe. Those need a worker with
  `services.muros-worker.jobs.features = [ "userns" ]` and the `userns` label
  (`muros builder policy NAME --label userns`), and a builder registered
  with `--features kvm,nixos-test,big-parallel`.
- **Release.** `release.yml` built the static binaries on a GitHub release.
  On `v*` tags, `.muros.lua` builds static recipes for `x86_64-linux` and
  `aarch64-linux`, runs a `verify-*` job on a worker of each system with
  `tests/check-static.sh` and `tests/smoke.sh` in the small `.#release` shell,
  and has a `release` job emit a release with the `muros-linux-amd64` and
  `muros-linux-arm64` artifacts for `muros-forge` to attach. The `verify-*`
  jobs run bubblewrap, so they need the `userns` feature and label on both
  workers; the aarch64
  one also needs `services.murosd.stepPackages.aarch64-linux`.
  `oslo make test-release` runs this block in a VM test with an x86 worker and
  an emulated aarch64 one; the host needs aarch64 emulation or an aarch64
  builder.
