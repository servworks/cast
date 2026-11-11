# Development and verification

The workspace has four crates: shared `muros`, daemon/admin `server`, CLI
`client`, and JWT `token`. Nix packaging uses crane; the NixOS module and
multi-node acceptance fixtures live in `nixos/` and `integration-tests/`.

The repository uses Oslo's `.make.lua`, not a GNU Makefile. Install Oslo separately;
the flake dev shell contains build dependencies but does not install Oslo.
Run one recipe at a time:

```sh
nix develop -c oslo make verify
nix develop -c oslo make smoke
nix develop -c oslo make test-import
nix develop -c oslo make test-import-postgres
nix develop -c oslo make docs
```

`verify` includes format, check, tests, Clippy with warnings denied and rustdoc.
`smoke` exercises the three executables over HTTP. Browser tests are opt-in and
produce captures under `target/`; inspect those captures rather than treating
DOM assertions as complete visual acceptance.

| Recipe | Additional acceptance |
| --- | --- |
| `test-vm` | Hardened service startup/restart with SQLite and PostgreSQL |
| `test-eval` | Exact-commit sandbox, cache states and cgroup OOM |
| `test-fairness` | Three repositories, nine remote builds, round-robin and global cap |
| `test-container` | User-namespaced container, private Nix store, secret isolation and SSH build |
| `test-builders` | Pinned SSH, builder management and machines file |
| `test-pipeline` | Remote builds, caps, cancellation, recovery, roots and CLI |
| `test-retry`, `test-reuse` | Transport retry bounds and failed-result provenance |
| `test-publish-queue`, `test-publish` | Durable queue, real atticd, pin handler, faults |
| `test-auth` | Trusted proxy and durable sessions |
| `test-oidc-postgres`, `test-oidc` | Signed protocol and real Kanidm/TLS/browser flows |
| `test-ui`, `test-ui-postgres` | Browser pages, controls and narrow layouts |
| `test-forge`, `test-forge-postgres` | Hook/status protocol, faults and concurrency |
| `test-forge-browser`, `test-forge-status-browser` | Badges and delivery UI captures |
| `test-forge-vm` | Actual Gitea pushes, remote builds, statuses and crash recovery |
| `test-import`, `test-import-postgres` | Snapshot validation, conflicts, executable imports |
| `test-import-vm` | Imported SQLite/PostgreSQL state, exact SCP fetch and remote build |
| `verify-static` | x86_64 static ELF metadata and executable smoke |
| `verify-static-aarch64` | Release ARM64 ELF and executable smoke, native or binfmt |

VM recipes require Linux virtualization support and substantial memory/disk.
They use disposable synthetic accounts, keys and services, not live credentials.
The native runner snapshots tracked and unignored source so uncommitted files
participate without copying `target/` into Nix. Shell fixtures use the real Bash
from `MUROS_TEST_SHELL` supplied by the dev shell.

`docs` builds this book into `target/book` and checks local rendered links. The
flake's `book` package/check builds it in a clean Nix environment. CI invokes
the underlying tools directly because hosted runners need not have Oslo.

See `IMPLEMENTATION.md` for accepted commands, logs and exact limitations.
Live deployment and actual self-hosted CI are independent acceptance requirements;
do not infer them from a passing local unit suite.

