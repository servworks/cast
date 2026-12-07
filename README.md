# Muros

Single-binary Rust remote Nix flake build server, CI runner, admin utility, and CLI (`muros`) that builds on remote SSH builders and publishes outputs to Attic.

## Quick Start

```sh
# Build & verify with Nix or oslo make
nix build .#muros
oslo make verify

# Run the build server
cp server.example.toml server.toml
muros serve -f server.toml

# Manage repositories, runs, and builders
printf %s "$TOKEN" | muros login local https://build.example.com -
muros use local
muros repo add https://git.example.com/team/project.git --branch main
muros run list
```

## Documentation

Full architecture, recipes (`.muros.lua`), worker, forge, and deployment guides live in [`book/`](./book/src/SUMMARY.md).
