local make = oslo.make

local function script(path, ...)
  local shell = assert(os.getenv("MUROS_TEST_SHELL"), "enter the Nix dev shell before running integration recipes")
  assert(oslo.run { shell, path, ... }.ok,
    "script failed: " .. path)
end

make.recipe { name = "build", desc = "build all three programs",
  run = function() sh.cargo("build", "--workspace", "--all-targets") end }
make.alias("b", "build")

make.recipe { name = "run", desc = "start murosd with server.toml (copy server.example.toml first)",
  run = function()
    assert(oslo.run { "test", "-f", "server.toml" }.ok,
      "server.toml is missing; copy server.example.toml to server.toml and adjust it")
    sh.cargo("run", "--bin", "murosd", "--", "-f", "server.toml")
  end }
make.alias("r", "run")

make.recipe { name = "test", desc = "test every workspace target",
  run = function() sh.cargo("test", "--workspace", "--all-targets", "--all-features") end }
make.alias("t", "test")

make.recipe { name = "test-discovery", desc = "real flake root selection, aliases, named outputs and IFD rejection",
  run = function() sh.cargo("test", "--locked", "-p", "muros", "--test", "discovery", "--", "--include-ignored", "--nocapture") end }

make.recipe { name = "test-rules", desc = "repository branch, tag, path and API policy tests",
  run = function() sh.cargo("test", "--locked", "-p", "muros-server", "--test", "rules", "--test", "api", "--", "--nocapture") end }

make.recipe { name = "test-workers", desc = "explicit worker enrollment, proof readiness, cancellation and restart",
  run = function() sh.cargo("test", "--locked", "-p", "muros-server", "--test", "workers", "--", "--nocapture") end }

make.recipe { name = "test-lua", desc = "upstream Luna recipes, file conditions, snapshots and hostile inputs",
  run = function() sh.cargo("test", "--locked", "-p", "muros", "recipes", "--", "--nocapture") end }

make.recipe { name = "test-artifacts", desc = "production artifact selection and isolated self-host source identity",
  run = function() script("tests/repository-artifacts.sh") end }

make.recipe { name = "test-lua-worker", desc = "actual isolated Luna worker, offline CLI and process limits",
  run = function() sh.cargo("test", "--locked", "-p", "muros-server", "--test", "recipes", "--", "--include-ignored", "--nocapture") end }

make.recipe { name = "test-hive-sudo", desc = "temporary sudoers validation, private bind mount, revoke and failure cleanup",
  run = function() script("tests/hive-temporary-sudo.sh") end }

make.recipe { name = "test-hive-ui", desc = "read-only browser checks against the live Hive deployment",
  run = function()
    assert(oslo.run { assert(os.getenv("MUROS_TEST_NODE")), "tests/hive-browser.cjs" }.ok)
  end }

make.recipe { name = "test-hive-parity", desc = "original Hive pages, pixel comparisons, real Muros controls and CSRF",
  run = function() sh.cargo("test", "--locked", "-p", "muros-server", "--test", "ui", "hive_parity", "--", "--ignored", "--nocapture") end }

make.recipe { name = "test-hive-live-parity", desc = "compare active Hive HTML with the original read-only renderer",
  run = function()
    assert(oslo.run { assert(os.getenv("MUROS_TEST_NODE")), "tests/hive-live-parity.cjs" }.ok)
  end }

make.recipe { name = "test-cli", desc = "CLI parsing, raw log streams, exit codes and executable API workflows",
  run = function() sh.cargo("test", "--locked", "-p", "muros-client", "--all-targets", "--", "--nocapture") end }

make.recipe { name = "test-exec", desc = "muros exec: sandboxed Lua, discovered recipes, needed jobs and printed emits",
  run = function() sh.cargo("test", "--locked", "-p", "muros-client", "--test", "exec", "--", "--ignored", "--nocapture") end }

make.recipe { name = "test-import", desc = "state snapshot validation, atomic import and executable admin workflows",
  run = function() sh.cargo("test", "--locked", "-p", "muros-server", "--test", "import_state", "--", "--nocapture") end }

make.recipe { name = "test-import-postgres", desc = "atomic state imports and conflicts on disposable PostgreSQL",
  run = function() script("tests/import-postgres.sh") end }

make.recipe { name = "test-import-vm", desc = "SQLite/PostgreSQL imports, SSH source preservation and actual remote builds",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.import-state", "--no-link") end }

make.recipe { name = "test-forge", desc = "muros-forge: signed webhooks to triggers, feed to statuses, release emits, SVG badges",
  run = function() sh.cargo("test", "--locked", "-p", "muros-forge", "-p", "muros-server", "--test", "end_to_end", "--test", "badge", "--", "--nocapture") end }

make.recipe { name = "test-forge-postgres", desc = "trigger admission and repository rules on disposable PostgreSQL",
  run = function() script("tests/forge-postgres.sh") end }

make.recipe { name = "test-forge-browser", desc = "render SVG badge states in Chromium on light and dark backgrounds",
  run = function() sh.cargo("test", "--locked", "-p", "muros-server", "--test", "badge", "browser_badges", "--", "--ignored", "--nocapture") end }

make.recipe { name = "test-forge-vm", desc = "real Gitea webhooks, remote builds, commit statuses and crash recovery",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.forge", "--no-link") end }

make.recipe { name = "check", desc = "type-check the workspace",
  run = function() sh.cargo("check", "--workspace", "--all-targets", "--all-features") end }

make.recipe { name = "clippy", desc = "lint with warnings denied",
  run = function() sh.cargo("clippy", "--workspace", "--all-targets", "--all-features", "--", "-Dwarnings") end }

make.recipe { name = "rustdoc", desc = "build documentation with warnings denied",
  run = function()
    assert(oslo.run { "env", "RUSTDOCFLAGS=-Dwarnings", "cargo", "doc", "--workspace", "--no-deps" }.ok)
  end }

make.recipe { name = "fmt", desc = "format Rust sources",
  run = function() sh.cargo("fmt", "--all") end }

make.recipe { name = "fmt-check", desc = "check Rust formatting",
  run = function() sh.cargo("fmt", "--all", "--", "--check") end }

make.recipe { name = "verify", desc = "all local Rust gates",
  deps = { "fmt-check", "check", "test", "clippy", "rustdoc" } }
make.alias("v", "verify")

make.recipe { name = "test-nix", desc = "isolated Nix unit tests, Clippy and formatting (self-hosted CI attributes)",
  run = function()
    script("tests/nix-build.sh", "ci.x86_64-linux.tests", "--no-link")
    script("tests/nix-build.sh", "ci.x86_64-linux.clippy", "--no-link")
    script("tests/nix-build.sh", "ci.x86_64-linux.fmt", "--no-link")
  end }

make.recipe { name = "docs", desc = "build the mdBook and check rendered local links",
  run = function()
    sh.mdbook("build", "book")
    assert(oslo.run { assert(os.getenv("MUROS_TEST_NODE")), "tests/docs.cjs", "target/book" }.ok)
  end }

make.recipe { name = "test-docs-nix", desc = "build and check the mdBook in an isolated Nix build",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.book", "--no-link") end }

make.recipe { name = "smoke", desc = "exercise the daemon, admin tool, and CLI over HTTP", deps = { "build" },
  run = function() script("tests/smoke.sh") end }

make.recipe { name = "test-vm", desc = "NixOS service-start integration test",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.service", "--no-link") end }

make.recipe { name = "test-eval", desc = "sandboxed evaluation, cache states, and OOM VM test",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.eval", "--no-link") end }

make.recipe { name = "test-fairness", desc = "three queued repositories rotate through real remote builds under the global cap",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.fairness", "--no-link") end }

make.recipe { name = "test-container", desc = "user-namespaced deployment-style container, sandbox isolation and real SSH build",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.container", "--no-link") end }

make.recipe { name = "test-selfhost", desc = "Muros runs its actual Rust tests, Clippy and fmt remotely and publishes the results",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.selfhost", "--no-link") end }

make.recipe { name = "test-auth", desc = "trusted reverse proxy, CSRF, session restart and logout on SQLite/PostgreSQL",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.auth", "--no-link") end }

make.recipe { name = "test-oidc-postgres", desc = "OIDC protocol, signed claims and concurrent state consumption on disposable PostgreSQL",
  run = function() script("tests/oidc-postgres.sh") end }

make.recipe { name = "test-oidc", desc = "real Kanidm TLS and Chromium sign-in, roles, rotation, restart and logout VM",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.oidc", "--no-link") end }

make.recipe { name = "test-ui", desc = "Chromium UI, forms, live logs and desktop/mobile captures",
  run = function() sh.cargo("test", "--locked", "-p", "muros-server", "--test", "ui", "browser_ui", "--", "--ignored", "--nocapture") end }

make.recipe { name = "test-ui-postgres", desc = "UI queries, forms and Chromium workflows on disposable PostgreSQL",
  run = function() script("tests/ui-postgres.sh") end }

make.recipe { name = "test-builders", desc = "pinned SSH builder management and machines-file VM test",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.builders", "--no-link") end }

make.recipe { name = "test-worker-policy", desc = "per-SSH-session Nix policy, dependency confinement and core hints",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.worker-policy", "--no-link") end }

make.recipe { name = "build-worker-setup", desc = "build and lint the explicit portable Linux worker preparation tool",
  run = function()
    script("tests/nix-build.sh", "muros-worker-setup", "--out-link", "target/worker-setup")
    script("tests/nix-build.sh", "muros-probe", "--out-link", "target/worker-probe")
  end }

make.recipe { name = "test-worker-portable", desc = "real Debian VM enrollment, root-flake builds, reboot and reversible setup",
  deps = { "build", "build-worker-setup" },
  run = function() script("tests/worker-portable.sh") end }

make.recipe { name = "build-worker-emulation", desc = "build and lint optional reviewed portable QEMU preparation",
  run = function() script("tests/nix-build.sh", "muros-worker-emulation", "--out-link", "target/worker-emulation") end }

make.recipe { name = "test-worker-portable-emulation", desc = "real Debian ARM execution, binfmt conflicts, reboot and rollback",
  deps = { "build", "build-worker-setup", "build-worker-emulation" },
  run = function() script("tests/worker-portable.sh", "--emulation") end }

make.recipe { name = "test-worker-emulation", desc = "explicit ARM execution probes, sandbox, reboot and emulation rollback",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.worker-emulation", "--no-link") end }

make.recipe { name = "test-pipeline", desc = "repository-to-remote-build, logs, cancellation and GC roots VM test",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.pipeline", "--no-link") end }

make.recipe { name = "test-lua-vm", desc = "Lua conditions, multiple remote recipes, restart, failure and recovery VM",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.recipes", "--no-link") end }

make.recipe { name = "test-retry", desc = "a cached output that fails to download is fetched again or built on a worker",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.retry", "--no-link") end }

make.recipe { name = "test-reuse", desc = "failed-result reuse, provenance, manual retry and available-output precedence VM test",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.reuse", "--no-link") end }

make.recipe { name = "test-publish-queue", desc = "durable post-build queue, named outputs, GC retention and crash recovery VM test",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.publish-queue", "--no-link") end }

make.recipe { name = "test-jobs", desc = "Lua CI jobs in DynamicUser units on a real worker VM test",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.jobs", "--no-link") end }

make.recipe { name = "test-publish", desc = "real atticd, deployment pins, HTTP faults and large direct-upload VM test",
  run = function() script("tests/nix-build.sh", "checks.x86_64-linux.publish", "--no-link") end }

make.recipe { name = "build-static", desc = "build the three static Linux binaries",
  run = function() script("tests/nix-build.sh", "muros-static") end }

make.recipe { name = "verify-static", desc = "check static ELF metadata and run all three programs", deps = { "build-static" },
  run = function()
    script("tests/check-static.sh", "result/bin")
    script("tests/smoke.sh", "result/bin")
  end }

make.recipe { name = "build-static-aarch64", desc = "build the release AArch64 static package (native or binfmt)",
  run = function() script("tests/nix-build.sh", "packages.aarch64-linux.muros-static", "--out-link", "result-aarch64") end }

make.recipe { name = "verify-static-aarch64", desc = "verify release AArch64 ELF and actual HTTP/import runtime", deps = { "build-static-aarch64" },
  run = function()
    script("tests/check-static.sh", "result-aarch64/bin", "aarch64")
    script("tests/smoke.sh", "result-aarch64/bin")
  end }

make.recipe { name = "clean", desc = "remove Cargo output",
  run = function() sh.cargo("clean") end }

make.recipe { name = "release", desc = "cut a conventional version",
  params = { { "--type", desc = "patch | minor | major | M.m.p" } },
  run = function(a)
    assert(type(a.type) == "string", "use --type patch|minor|major|M.m.p")
    sh.git("rel", a.type)
  end }
