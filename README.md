# Cast

Single-binary Rust remote Nix flake build server, CI runner, admin utility, and CLI (`cast`) that builds on remote SSH builders and publishes outputs to Bank.

## Quick Start

```sh
# Build & verify with Nix or oslo make
nix build .#cast
oslo make verify

# Run the build server
cp config/server.example.toml server.toml
cast serve -f server.toml

# Manage repositories, runs, and builders
printf %s "$TOKEN" | cast login local https://build.example.com -
cast use local
cast repo add https://git.example.com/team/project.git --branch main
cast run list
```

## Documentation

Full architecture, recipes (`.cast.lua`), worker, forge, and deployment guides live in [`book/`](./book/src/SUMMARY.md).
