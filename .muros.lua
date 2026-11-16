local muros = require("muros")

muros.recipe { name = "build", attribute = "artifacts.x86_64-linux" }

muros.defaults = { shell = ".#ci", timeout = "1h" }
muros.job { name = "fmt", run = "cargo fmt --all -- --check" }
muros.job { name = "clippy", run = "cargo clippy --locked --workspace --all-targets --all-features -- -Dwarnings" }
muros.job { name = "test", run = "cargo test --locked --workspace --all-targets --all-features" }
