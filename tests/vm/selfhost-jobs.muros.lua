local muros = require("muros")

muros.flake_dir = "source"
muros.recipe { name = "vendor", attribute = "cargoVendor.x86_64-linux", flake_dir = "source" }
muros.defaults = { shell = ".#ci", timeout = "2h", concurrency = "rust", needs = { "vendor" } }
for _, check in ipairs({
    { "fmt", "cargo fmt --all -- --check" },
    { "clippy", "cargo clippy --offline --locked --workspace --all-targets --all-features -- -Dwarnings" },
    { "test", "cargo test --offline --locked --workspace --all-targets --all-features" },
}) do
    muros.job {
        name = check[1],
        run = function(step)
            step.sh("mkdir -p source/.cargo && cp " .. step.inputs.vendor.out .. "/config.toml source/.cargo/config.toml")
            step.sh(check[2], { cwd = "source" })
        end,
    }
end
