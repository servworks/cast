# Generic Remote Builder

`cast` is a universal Nix-powered build and artifact engine. You do **not** need a `flake.nix` or pure Nix derivations to run reproducible builds, tests, cross-compiles, or artifact packaging: any `.cast.lua` `cast.job` runs inside a synthesized Nix toolchain (`packages = { ... }` or `shell = ".#..."`) either locally or on remote workers.

## Workflow: Tiny Laptop to Remote Worker

1. Log in to your `cast` server once (`cast auth login prod https://build.example.com --web` or `--ssh`, or mint a token with `--allow-exec`).
2. Run a `.cast.lua` target **or** any inline command straight from your dirty working tree without committing, pushing, or even writing a `.cast.lua`:

```sh
# Inline command on a specific builder (auto-detects builder's system and flake default devShell)
cast exec --builder tron -- cargo test

# Inline command with explicit Nix packages, persistent cache, and artifact pull-back (no flake or .cast.lua needed)
cast exec --builder rpi5 -p cargo,rustc --cache target,~/.cargo/registry \
  --artifact target/release/myapp --extract . -- cargo build --release

# Shell pipeline via --sh
cast exec --remote -p cargo,rustc --sh "cargo fmt --check && cargo test"

# Named target from .cast.lua
cast exec --remote build --extract .
```

Passing `--builder <name>` automatically implies `--remote` and resolves the target system from that builder's native architecture when `--system` is omitted. Add `--label <label>` to constrain scheduling to workers with matching policy labels. Logs stream live while the command runs, and `Ctrl+C` cancels the remote run.

`cast` scans your working tree (Git or non-Git), negotiates missing BLAKE3 blobs via `/api/v1/cas/missing`, uploads only changed files in zstd-compressed batches, runs the job on remote workers (or hits the content-addressed Action Cache in milliseconds), streams live logs, and atomically extracts artifacts straight into your working tree while reporting ELF `/nix/store` portability.

### Inline Environment Resolution

When running an inline command (`-- <CMD...>` or `--sh <SCRIPT>`):

- `--shell .#name` evaluates `devShells.<system>.<name>` from the workspace's `flake.nix`.
- `-p, --packages cargo,rustc` builds a `mkShell` with those nixpkgs attributes or flake references.
- If neither is given, `cast` automatically uses `devShells.<system>.default` when `flake.nix` provides one, and otherwise falls back to the base Nix toolset (`bash`, `coreutils`, `findutils`, `grep`, `sed`, `tar`, `gzip`, `git`, `curl`).

Inline commands also work locally without `--remote` or `--builder` (`cast exec -p cargo,rustc -- cargo test`).

## Non-Flake `.cast.lua` Examples

### Static Rust Binary (with Incremental Cache & Action Cache)

```lua
local cast = require("cast")

cast.job {
  name = "build",
  desc = "Build static release binary",
  packages = { "cargo", "rustc", "pkg-config" },
  inputs = { "src/**/*.rs", "Cargo.toml", "Cargo.lock" },
  network = false,
  cache = { key = "cargo-release", paths = { "target", "~/.cargo/registry" } },
  artifacts = { "target/release/myapp" },
  run = "cargo build --release --offline",
}

cast.job {
  name = "test",
  desc = "Run test suite",
  packages = { "cargo", "rustc" },
  inputs = { "src/**/*.rs", "tests/**", "Cargo.toml", "Cargo.lock" },
  cache = { key = "cargo-test", paths = { "target" } },
  run = "cargo test --all-targets",
}
```

### C/C++ (CMake + Ninja + ccache) or Cross-Arch (`aarch64-linux`)

```lua
local cast = require("cast")

cast.job {
  name = "build-arm64",
  desc = "Native ARM64 build on an aarch64-linux worker",
  system = "aarch64-linux",
  packages = { "cmake", "ninja", "gcc", "ccache" },
  inputs = { "CMakeLists.txt", "src/**", "include/**" },
  network = false,
  cache = { key = "cmake-arm64", paths = { "build", "~/.cache/ccache" } },
  artifacts = { "build/myapp" },
  run = [[
    cmake -B build -G Ninja -DCMAKE_BUILD_TYPE=Release
    cmake --build build
  ]],
}
```

### Pulling Pure Nix Recipe Outputs

```sh
# Extract $out files into ./dist (works even without Nix on the laptop)
cast exec --remote release --extract ./dist

# Or restore directly as a Nix store path / symlink
cast exec --remote release --out-link ./result
```

## Integrating `.make.lua` (`oslo make`) with `.cast.lua`

`cast` stays shell-agnostic via `cast exec --list --json` and `cast exec --remote --extract .`. To have `make build` in `oslo` automatically build remotely on a tiny laptop and locally on a workstation, add a helper to `~/.config/oslo/init.lua`:

```lua
-- ~/.config/oslo/init.lua
oslo.cast = {}

function oslo.cast.import(make, opts)
  opts = opts or {}
  local res = oslo.run { "cast", "exec", "--list", "--json", capture = true }
  if not res.ok then return end
  local items = oslo.json.decode(res.out)
  for _, item in ipairs(items) do
    make.recipe {
      name = item.name,
      desc = item.desc or ("cast " .. item.kind .. ": " .. item.name),
      params = {
        { "--remote", desc = "force remote cast execution", flag = true },
        { "--local",  desc = "force local cast execution",  flag = true },
        { "--system", desc = "target system override" },
      },
      run = function(a)
        local args = { "exec", item.name }
        local use_remote = a.remote or (not a["local"] and (opts.remote or os.getenv("CAST_REMOTE") == "1"))
        if use_remote then
          args[#args + 1] = "--remote"
        else
          args[#args + 1] = "--local"
        end
        if a.system then
          args[#args + 1] = "--system"
          args[#args + 1] = a.system
        end
        if opts.extract then
          args[#args + 1] = "--extract"
          args[#args + 1] = opts.extract
        end
        sh.cast(table.unpack(args))
      end,
    }
  end
end
```

Then in any project's `.make.lua`:

```lua
local make = oslo.make
oslo.cast.import(make, { extract = "." })
```

Set `export CAST_REMOTE=1` in your laptop's `~/.config/oslo/init.lua` and leave it unset on your workstation.

## Security & Isolation Guarantees

- **Explicit `exec` permission**: Remote CAS uploads and `POST /api/v1/exec` require `exec: true` (or `admin: true`) in your token (`cast admin token create --sub alice --allow-exec`).
- **Private per-user caches**: Dirty runs never write to CI branch caches; workers mount the optional `--repo` default-branch cache read-only and write only to `user:<sub_hash>/<project_key>`.
- **Zero stored-secret leakage**: Ad-hoc runs never receive repository secrets stored on the coordinator; only ephemeral client `--secret` entries (held in memory and erased on completion) are forwarded.
- **Safe extraction**: `--extract` and `--out` reject path traversal, absolute paths, device/FIFO nodes, and escaping symlinks, writing files atomically with preserved executable bits.
