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
