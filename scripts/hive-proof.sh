#!/usr/bin/env bash
set -euo pipefail
[[ $EUID -eq 0 && $(hostname -s) == ci ]]
umask 077
cli() { /opt/muros/0.1.0/bin/muros --config /var/lib/muros-migration/client.toml "$@"; }
cli repo disable bresilla/nixbuildtest
cli repo disable bresilla/nixos
install -d -m 0700 /var/lib/muros-migration/attic
cat > /var/lib/muros-migration/attic/config.toml <<'ATTIC'
default-server = "hive"
[servers.hive]
endpoint = "http://10.231.1.2:8080/"
token-file = "/var/lib/muros-migration/secrets/proof-attic-token"
ATTIC
export XDG_CONFIG_HOME=/var/lib/muros-migration
attic=/nix/store/iassghi279ag8qhxp2h5xv4hi71jkplz-attic-0-unstable-2025-09-24/bin/attic
"$attic" cache create hive:muros-migration --public
install -d -o murosd -g murosd -m 0755 /var/lib/muros-fixtures /var/lib/muros-fixtures/proof
cat > /var/lib/muros-fixtures/proof/flake.nix <<'FLAKE'
{
  outputs = { self }: {
    checks = builtins.listToAttrs (map (system: {
      name = system;
      value.proof = builtins.derivation {
        name = "muros-hive-proof-20261109-${system}";
        inherit system;
        builder = "/bin/sh";
        args = [ "-c" "echo MUROS_HIVE_REMOTE_BUILD >&2; echo '${system}' > $out" ];
      };
    }) [ "x86_64-linux" "aarch64-linux" "riscv64-linux" ]);
  };
}
FLAKE
cat > /var/lib/muros-fixtures/proof/.muros.lua <<'LUA'
local muros = require("muros")
assert(muros.files.is_file("flake.nix"))
muros.cache = { default = "muros-migration", pin = true, pin_name = "muros-hive-migration-proof-{system}" }
muros.recipe { name = "proof", attribute = "checks" }
LUA
chmod 0644 /var/lib/muros-fixtures/proof/{flake.nix,.muros.lua}
chown -R murosd:murosd /var/lib/muros-fixtures
git=/nix/store/ngx7v0gbiqp14vcbgd5s9218pdyyf1lh-git-minimal-2.54.0/bin/git
runuser -u murosd -- "$git" -C /var/lib/muros-fixtures/proof init -q -b main
runuser -u murosd -- "$git" -C /var/lib/muros-fixtures/proof add .
runuser -u murosd -- "$git" -C /var/lib/muros-fixtures/proof -c user.name=Muros -c user.email=fixture@localhost -c commit.gpgsign=false commit -q -m 'test:prove live remote builds'
systemd-run --unit=muros-fixture-git --property=User=murosd --property=NoNewPrivileges=yes \
  "$git" daemon --reuseaddr --export-all --base-path=/var/lib/muros-fixtures --listen=127.0.0.1 --port=19418 /var/lib/muros-fixtures
cp /etc/murosd-staging.toml /var/lib/muros-migration/no-publication.toml
cat >> /etc/murosd-staging.toml <<'PUBLISH'
[publish]
attic-endpoint = "http://10.231.1.2:8080"
direct-endpoint = "http://10.231.1.2:8080"
upstream = "https://cache.nixos.org"
default-cache = "muros-migration"
attic-token-file = "/run/credentials/murosd.service/proof-attic-token"
pin-token-file = "/run/credentials/murosd.service/pin-token"
PUBLISH
install -d -m 0755 /run/systemd/system/murosd.service.d
printf '[Service]\nLoadCredential=proof-attic-token:/var/lib/muros-migration/secrets/proof-attic-token\n' > /run/systemd/system/murosd.service.d/proof.conf
chmod 0644 /run/systemd/system/murosd.service.d/proof.conf
systemctl daemon-reload
systemctl restart murosd
curl -fsS --retry 20 --retry-delay 1 --retry-connrefused http://127.0.0.1:8090/health
cli repo add git://127.0.0.1:19418/proof --owner migration --name proof --interval 1h
printf 'MUROS_HIVE_PROOF_STARTED\n'
