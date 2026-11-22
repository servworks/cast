local muros = require("muros")

muros.recipe { name = "build", attribute = "artifacts.x86_64-linux" }

muros.defaults = { shell = ".#ci", timeout = "1h" }
local target = {
    key = "cargo-" .. string.sub(muros.files.hash("Cargo.lock", "rust-toolchain.toml"), 1, 16),
    paths = { "target", "~/.cargo/registry" },
}
muros.job { name = "fmt", run = "cargo fmt --all -- --check" }
muros.job {
    name = "clippy",
    cache = target,
    run = "cargo clippy --locked --workspace --all-targets --all-features -- -Dwarnings",
}
muros.job {
    name = "test",
    cache = target,
    run = "cargo test --locked --workspace --all-targets --all-features",
}

-- Suites needing PostgreSQL, a browser or bubblewrap run in the full dev shell.
for _, suite in ipairs({
    { "lua-worker", "cargo test --locked -p muros-server --test recipes -- --include-ignored --nocapture" },
    { "oidc-postgres", "bash tests/oidc-postgres.sh" },
    { "forge-postgres", "bash tests/forge-postgres.sh" },
    { "import-postgres", "bash tests/import-postgres.sh" },
    { "ui-postgres", "bash tests/ui-postgres.sh" },
    { "badges", "cargo test --locked -p muros-server --test badge browser_badges -- --ignored --nocapture" },
    { "ui", "cargo test --locked -p muros-server --test ui browser_ui -- --ignored --nocapture" },
}) do
    muros.job { name = suite[1], shell = ".#default", features = { "userns" }, cache = target, run = suite[2] }
end

-- NixOS VM tests, built on a builder with the kvm and nixos-test features.
for _, check in ipairs({
    "service", "eval", "auth", "oidc", "forge", "import-state", "fairness", "container", "builders", "pipeline",
    "recipes", "retry", "reuse", "publish-queue", "publish", "jobs", "worker-policy", "worker-emulation",
    "selfhost", "selfhost-jobs", "book",
}) do
    muros.recipe { name = "vm-" .. check, attribute = "checks.x86_64-linux." .. check }
end

-- Pushes to main and develop run the checks; v* tags also release static builds.
muros.trigger = { mode = "push_or_tag", branches = { "main", "develop" }, tags = { "v*" } }
if muros.context.event == "tag" then
    -- arm64 is cross-compiled on x86_64; verify-arm64 runs it natively or under QEMU.
    local targets = {
        { "x86_64-linux", "amd64", "packages.x86_64-linux.muros-static" },
        { "aarch64-linux", "arm64", "packages.x86_64-linux.muros-static-aarch64" },
    }
    local needs = {}
    for _, target in ipairs(targets) do
        local system, arch = target[1], target[2]
        muros.recipe { name = "static-" .. arch, attribute = target[3] }
        muros.job {
            name = "verify-" .. arch,
            system = system,
            shell = ".#release",
            features = { "userns" },
            needs = { "static-" .. arch },
            run = function(step)
                local bin = step.inputs["static-" .. arch].out .. "/bin"
                step.sh("bash tests/check-static.sh " .. bin)
                step.sh("bash tests/smoke.sh " .. bin)
            end,
        }
        needs[#needs + 1] = "static-" .. arch
        needs[#needs + 1] = "verify-" .. arch
    end
    muros.job {
        name = "release",
        shell = ".#release",
        needs = needs,
        cancel = false,
        run = function(step)
            local names = {}
            for _, target in ipairs(targets) do
                local name = "muros-linux-" .. target[2]
                local bin = step.inputs["static-" .. target[2]].out .. "/bin"
                step.sh("mkdir -p " .. name .. " && cp " .. bin .. "/muros " .. bin .. "/murosd " .. bin .. "/murosadm " .. name .. "/")
                step.artifact(name, { name .. "/*" })
                names[#names + 1] = name
            end
            step.emit("release", { tag = muros.context.tag, artifacts = names })
        end,
    }
end
