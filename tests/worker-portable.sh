#!/usr/bin/env bash
set -euo pipefail
emulation=${1:-}
[[ $# -le 1 && ( -z $emulation || $emulation == --emulation ) ]] || { echo 'Usage: worker-portable.sh [--emulation]' >&2; exit 1; }
[[ $(uname -m) == x86_64 && -r /dev/kvm && -w /dev/kvm ]] || { echo 'This fixture requires local x86_64 KVM.' >&2; exit 1; }
[[ ${NIX_CONFIG:-} == *'builders ='* ]] || { echo 'Set an explicit local-only Nix build policy first.' >&2; exit 1; }
base="$PWD/target/portable-worker"
mkdir -p "$base/downloads"
work=$(mktemp -d "$base/run.XXXXXX")
printf '%s\n' "$work" > "$base/latest"
qemu_pid= controller_invocation= git_pid=
cleanup() {
  if [[ -n $controller_invocation && $(systemctl --user show murosd.service -p InvocationID --value) == "$controller_invocation" ]]; then
    systemctl --user stop murosd.service || true
  fi
  for pid in "$git_pid" "$qemu_pid"; do
    if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  done
}
trap cleanup EXIT
trap 'printf "Portable fixture failed at line %s; evidence: %s\n" "$LINENO" "$work" >&2' ERR
download() {
  local url=$1 file=$2 digest=$3 algorithm=$4
  if [[ ! -f $file ]]; then curl --fail --location --retry 3 --output "$file.partial" "$url"; mv "$file.partial" "$file"; fi
  printf '%s  %s\n' "$digest" "$file" | "$algorithm" --check
}
image="$base/downloads/debian-13-genericcloud-amd64-20261103-2651.qcow2"
download 'https://cloud.debian.org/images/cloud/trixie/20261103-2651/debian-13-genericcloud-amd64-20261103-2651.qcow2' "$image" \
  d25999de0770d4cde1be72c299ba3ad94eac7ea8fd4d18f8cc86c69df69337e2e8a91d64465a9bfd8f2a78c566fcbcb0842eacc91c09efdef72d719d9f13b535 sha512sum
installer="$base/downloads/nix-2.31.4-x86_64-linux.tar.xz"
download 'https://releases.nixos.org/nix/nix-2.31.4/nix-2.31.4-x86_64-linux.tar.xz' "$installer" \
  a21fde5116b1f28ef4990cc9fdb2b5002cff43bbd85171e199f2e72b7fc0b9fa sha256sum
for key in admin admin-host controller; do ssh-keygen -q -t ed25519 -N '' -f "$work/$key"; done
cat > "$work/user-data" <<EOF
#cloud-config
disable_root: false
ssh_pwauth: false
users:
  - name: root
    ssh_authorized_keys:
      - $(cat "$work/admin.pub")
ssh_keys:
  ed25519_private: |
$(sed 's/^/    /' "$work/admin-host")
  ed25519_public: $(cat "$work/admin-host.pub")
runcmd:
  - [touch, /root/cloud-ready]
EOF
printf 'instance-id: muros-portable-%s\nlocal-hostname: muros-debian\n' "${work##*/}" > "$work/meta-data"
"$MUROS_TEST_MKISOFS" -quiet -output "$work/seed.iso" -volid cidata -joliet -rock "$work/user-data" "$work/meta-data"
"$MUROS_TEST_QEMU/qemu-img" create -f qcow2 -F qcow2 -b "$image" "$work/disk.qcow2" 16G
"$MUROS_TEST_QEMU/qemu-system-x86_64" -enable-kvm -cpu host -smp 2 -m 3072 \
  -display none -serial "file:$work/console.log" -monitor none \
  -drive "file=$work/disk.qcow2,if=virtio,format=qcow2" -drive "file=$work/seed.iso,format=raw,media=cdrom,readonly=on" \
  -netdev user,id=net,hostfwd=tcp:127.0.0.1:22260-:22,hostfwd=tcp:127.0.0.1:22261-:2222 \
  -device virtio-net-pci,netdev=net > "$work/qemu.log" 2>&1 &
qemu_pid=$!
printf '[127.0.0.1]:22260 %s\n' "$(cat "$work/admin-host.pub")" > "$work/known_hosts"
ssh_options=(-F /dev/null -oBatchMode=yes -oStrictHostKeyChecking=yes -oUserKnownHostsFile="$work/known_hosts" -oConnectTimeout=3 -i "$work/admin" -p 22260)
guest() { ssh "${ssh_options[@]}" root@127.0.0.1 "$@"; }
for _ in $(seq 1 150); do
  if guest 'test -f /root/cloud-ready' 2>/dev/null; then break; fi
  kill -0 "$qemu_pid"
  sleep 2
done
guest 'test -f /root/cloud-ready; grep -E "^(ID|VERSION_ID)=" /etc/os-release; test ! -e /etc/NIXOS' | tee "$work/os-release"
cat "$installer" | guest 'cat > /root/nix.tar.xz; tar -xJf /root/nix.tar.xz -C /root'
guest '/root/nix-2.31.4-x86_64-linux/install --daemon --yes --no-channel-add --no-modify-profile' > "$work/nix-install.log" 2>&1
guest 'systemctl start nix-daemon.service; /nix/var/nix/profiles/default/bin/nix --version'
setup=$(readlink -f target/worker-setup)
mapfile -t paths < <(nix-store -qR "$setup")
nix-store --export "${paths[@]}" | guest '/nix/var/nix/profiles/default/bin/nix-store --import' > "$work/import.log"
cat "$work/controller.pub" | guest 'cat > /root/controller.pub'
setup_bin="$setup/bin/muros-worker-setup"
ack='--acknowledge-root-equivalent-nix-access --restart-nix-daemon'
guest 'sha256sum /etc/nix/nix.conf > /root/nix-before.sha256; sha256sum /etc/ssh/sshd_config > /root/ssh-before.sha256'
guest "$setup_bin plan /root/controller.pub 10.0.2.15 2222 > /root/plan.json"
guest 'sha256sum -c /root/nix-before.sha256; sha256sum -c /root/ssh-before.sha256; test ! -e /etc/muros-worker'
if guest "$setup_bin apply /root/plan.json"; then echo 'Unacknowledged apply was accepted.' >&2; exit 1; fi
guest "sed 's/machine_id/other_machine/' /root/plan.json > /root/tampered-plan.json"
if guest "$setup_bin apply /root/tampered-plan.json $ack"; then echo 'Tampered plan was accepted.' >&2; exit 1; fi
guest 'test ! -e /var/lib/muros-worker; test ! -e /etc/muros-worker; sha256sum -c /root/nix-before.sha256'
guest "$setup_bin apply /root/plan.json $ack" | tee "$work/apply.log"
guest "$setup_bin status" > "$work/status.log"
host_key=$(guest "cut -d ' ' -f 1,2 /etc/muros-worker/host_key.pub")
guest 'sha256sum -c /root/ssh-before.sha256; test -L /nix/var/nix/gcroots/muros-worker'
mkdir -p "$work/state" "$work/git/test/project"
head -c 32 /dev/urandom > "$work/secret"
chmod 600 "$work/secret"
cat > "$work/server.toml" <<EOF
listen = "127.0.0.1:0"
api-endpoint = "http://localhost/"
allowed-hosts = ["127.0.0.1"]
[database]
url = "sqlite://$work/server.db?mode=rwc"
[state]
path = "$work/state"
[token]
hs256-secret-file = "$work/secret"
[eval]
workers = 1
max-memory-size = 128
memory-limit = 536870912
[build]
max-concurrent = 1
gc-roots = "$work/gcroots"
ssh-key-file = "$work/controller"
ssh-key-runtime-dir = "$work/runtime"
probe-expression = "$(readlink -f target/worker-probe)"
EOF
bin="$PWD/target/debug"
"$bin/muros" admin -f "$work/server.toml" db migrate
token=$("$bin/muros" admin -f "$work/server.toml" make-token --sub fixture --admin '*/*' --validity 1h)
[[ $(systemctl --user show murosd.service -p LoadState --value) == not-found ]] || { echo 'Refusing to replace an existing user murosd.service.' >&2; exit 1; }
systemd-run --user --collect --unit=murosd --property=Type=exec --property=Delegate=memory \
  --property="StandardOutput=append:$work/server.log" --property="StandardError=append:$work/server.log" \
  --setenv="PATH=$PATH" --setenv="NIX_CONFIG=$NIX_CONFIG" --setenv=NIX_USER_CONF_FILES=/dev/null \
  "$bin/muros" serve -f "$work/server.toml"
controller_invocation=$(systemctl --user show murosd.service -p InvocationID --value)
address=
for _ in $(seq 1 100); do
  address=$(grep -oE '127\.0\.0\.1:[0-9]+' "$work/server.log" | tail -1 || true)
  if [[ -n $address ]] && curl -fsS "http://$address/health" >/dev/null; then break; fi
  systemctl --user is-active --quiet murosd.service
  sleep 0.1
done
api() { curl --fail-with-body -sS -H "Authorization: Bearer $token" -H 'Content-Type: application/json' "$@"; }
export MUROS_CONFIG="$work/client.toml"
"$bin/muros" login portable "http://$address" "$token"
"$bin/muros" builder add debian --address 127.0.0.1:22261 --user muros-worker --systems x86_64-linux --host-key "$host_key"
"$bin/muros" builder inspect debian | tee "$work/inspection.json" | jq -e '
  .inspection_status == "available" and .reported_system == "x86_64-linux"
  and .inventory.memory_total_bytes > 0 and .inventory.store_available_bytes > 0
  and .inventory.processors_available > 0 and .profile.policy == "local-only"'
"$bin/muros" builder capabilities debian | jq -e 'length == 0'
test ! -s "$work/state/machines"
"$bin/muros" builder probe debian --system x86_64-linux | tee "$work/probe.json"
"$bin/muros" builder capabilities debian | jq -e 'length == 1 and .[0].ready == true and .[0].proof.profile.policy == "local-only"'
"$bin/muros" builder add debian --address 127.0.0.1:22261 --user muros-worker --systems x86_64-linux --host-key "$host_key" --enabled
cat > "$work/git/test/project/flake.nix" <<EOF
{
  inputs.nixpkgs.url = "path:$MUROS_TEST_NIXPKGS";
  outputs = { self, nixpkgs }: let
    pkgs = import nixpkgs { system = "x86_64-linux"; };
    dependency = builtins.derivation {
      name = "muros-portable-dependency-${work##*/}"; system = "x86_64-linux";
      builder = "\${pkgs.bash}/bin/bash"; preferLocalBuild = true;
      args = [ "-eu" "-c" "test \"\$NIX_BUILD_CORES\" = 1; echo dependency > \"\$out\"" ];
    };
    proof = builtins.derivation {
      name = "muros-portable-root-${work##*/}"; system = "x86_64-linux";
      builder = "\${pkgs.bash}/bin/bash"; preferLocalBuild = true;
      inherit dependency; outputs = [ "out" "dev" ];
      args = [ "-eu" "-c" "test \"\$NIX_BUILD_CORES\" = 1; read -r value < \"\$dependency\"; test \"\$value\" = dependency; echo debian-worker > \"\$out\"; echo headers > \"\$dev\"" ];
    };
  in { packages.x86_64-linux.default = proof; checks.x86_64-linux.proof = proof; };
}
EOF
nix flake lock "path:$work/git/test/project"
git -C "$work/git/test/project" init -b main
git -C "$work/git/test/project" add -f -- flake.nix flake.lock
git -C "$work/git/test/project" -c user.name=fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null commit -m 'test:portable root flake'
git daemon --reuseaddr --export-all --listen=127.0.0.1 --port=19418 --base-path="$work/git" "$work/git" > "$work/git.log" 2>&1 &
git_pid=$!
api -X POST "http://$address/api/v1/repos" -d '{"owner":"test","name":"project","url":"git://127.0.0.1:19418/test/project","poll_interval":3600}' > "$work/repo.json"
for _ in $(seq 1 120); do
  api "http://$address/api/v1/runs" > "$work/runs.json"
  if jq -e 'length == 1 and (.[0].status == "succeeded" or .[0].status == "failed")' "$work/runs.json" >/dev/null; then break; fi
  sleep 1
done
cat "$work/runs.json"
jq -e 'length == 1 and .[0].status == "succeeded"' "$work/runs.json"
run=$(jq -r '.[0].id' "$work/runs.json")
api "http://$address/api/v1/runs/$run/jobs" > "$work/jobs.json"
api "http://$address/api/v1/runs/$run/manifests" > "$work/manifests.json"
jq -e 'length == 2 and all(.[]; .status == "succeeded" or .status == "cached")' "$work/jobs.json"
jq -e 'length == 1 and ([.[0].content.jobs[] | select(.alias_of != null)] | length) == 1 and all(.[0].content.jobs[]; (.named_outputs | keys | sort) == ["dev", "out"])' "$work/manifests.json"
output=$(jq -r '.[0].outputs[0]' "$work/jobs.json")
guest "grep -E 'debian-worker|headers' '$output'"
if [[ -n $emulation ]]; then
  emulator=$(readlink -f target/worker-emulation)
  emu="$emulator/bin/muros-worker-emulation"
  emu_ack='--acknowledge-host-wide-emulation --restart-nix-daemon'
  mapfile -t paths < <(nix-store -qR "$emulator")
  nix-store --export "${paths[@]}" | guest '/nix/var/nix/profiles/default/bin/nix-store --import' > "$work/emulator-import.log"
  guest 'systemctl start proc-sys-fs-binfmt_misc.mount; mkdir -p /etc/binfmt.d'
  printf '%s\n' ':fixture-unrelated:M::\xca\xfe\xba\xbe::/bin/true:' | guest 'cat > /etc/binfmt.d/70-fixture-unrelated.conf; cat /etc/binfmt.d/70-fixture-unrelated.conf > /proc/sys/fs/binfmt_misc/register'
  guest 'sha256sum /proc/sys/fs/binfmt_misc/fixture-unrelated > /root/unrelated.sha256; sha256sum /etc/nix/nix.conf > /root/pre-emulation.sha256'
  if guest "$emu plan x86_64-linux"; then echo 'Native emulation plan was accepted.' >&2; exit 1; fi
  guest "$emu plan aarch64-linux" > "$work/emulation-plan.json"
  jq -r '.registrations[0] | ":fixture-conflict:M:0:" + (.magic|gsub("(?<byte>..)"; "\\x\(.byte)")) + ":" + (.mask|gsub("(?<byte>..)"; "\\x\(.byte)")) + ":" + .interpreter + ":PF"' "$work/emulation-plan.json" | guest 'cat > /proc/sys/fs/binfmt_misc/register'
  if guest "$emu plan aarch64-linux"; then echo 'Conflicting format was accepted.' >&2; exit 1; fi
  guest "printf '%s\\n' -1 > /proc/sys/fs/binfmt_misc/fixture-conflict"
  cat "$work/emulation-plan.json" | guest 'cat > /root/emulation-plan.json'
  if guest "$emu apply /root/emulation-plan.json"; then echo 'Unacknowledged emulation was accepted.' >&2; exit 1; fi
  jq '.registrations[0].flags = "PCF"' "$work/emulation-plan.json" | guest 'cat > /root/tampered-emulation.json'
  if guest "$emu apply /root/tampered-emulation.json $emu_ack"; then echo 'Tampered emulation plan was accepted.' >&2; exit 1; fi
  guest 'test ! -e /var/lib/muros-worker-emulation; sha256sum -c /root/pre-emulation.sha256 /root/unrelated.sha256'
  "$bin/muros" builder add debian --address 127.0.0.1:22261 --user muros-worker --systems x86_64-linux,aarch64-linux --host-key "$host_key" --enabled
  if "$bin/muros" builder probe debian --system aarch64-linux --emulated-on x86_64-linux > "$work/arm-before.json"; then echo 'ARM worked before emulation preparation.' >&2; exit 1; fi
  jq -e '.ready == false and .status == "failed"' "$work/arm-before.json"
  guest 'mkdir -p /run/systemd/system/nix-daemon.service.d; printf "[Service]\nExecStartPre=/bin/false\n" > /run/systemd/system/nix-daemon.service.d/fixture-failure.conf; systemctl daemon-reload; systemctl show nix-daemon.service -p ExecStartPre | grep /bin/false'
  if guest "$emu apply /root/emulation-plan.json $emu_ack"; then echo 'Injected daemon restart failure was ignored.' >&2; exit 1; fi
  guest 'rm /run/systemd/system/nix-daemon.service.d/fixture-failure.conf; rmdir /run/systemd/system/nix-daemon.service.d; systemctl daemon-reload; systemctl reset-failed nix-daemon.service; test "$(cat /var/lib/muros-worker-emulation/phase)" = preparing; ! systemctl is-active --quiet muros-worker.service'
  if guest "$emu status"; then echo 'Interrupted preparation was reported installed.' >&2; exit 1; fi
  guest 'mkdir -p /run/systemd/system/muros-worker.service.d; printf "[Service]\nExecStartPre=/bin/false\n" > /run/systemd/system/muros-worker.service.d/fixture-failure.conf; systemctl daemon-reload; systemctl show muros-worker.service -p ExecStartPre | grep /bin/false'
  if guest "$emu rollback $emu_ack"; then echo 'Injected listener restoration failure was ignored.' >&2; exit 1; fi
  guest 'test "$(cat /var/lib/muros-worker-emulation/phase)" = rolling-back; test -f /var/lib/muros-worker-emulation/listener-restore; test ! -e /etc/muros-worker-emulation; sha256sum -c /root/pre-emulation.sha256 /root/unrelated.sha256'
  guest 'rm /run/systemd/system/muros-worker.service.d/fixture-failure.conf; rmdir /run/systemd/system/muros-worker.service.d; systemctl daemon-reload; systemctl reset-failed muros-worker.service'
  guest "$emu rollback $emu_ack" | tee "$work/emulation-recovery.log"
  guest 'systemctl is-active --quiet muros-worker.service; test ! -e /var/lib/muros-worker-emulation; sha256sum -c /root/pre-emulation.sha256 /root/unrelated.sha256'
  guest "$emu plan aarch64-linux > /root/emulation-plan.json"
  guest "$emu apply /root/emulation-plan.json $emu_ack" | tee "$work/emulation-apply.json"
  if guest "$setup_bin rollback $ack"; then echo 'Native worker removal bypassed emulation ownership.' >&2; exit 1; fi
  guest 'sha256sum -c /root/unrelated.sha256 /root/ssh-before.sha256; grep "flags: PF" /proc/sys/fs/binfmt_misc/muros-aarch64-linux'
  "$bin/muros" builder probe debian --system aarch64-linux --emulated-on x86_64-linux > "$work/arm-proof.json"
  jq -e '.ready and .request.mode == "emulated" and .proof.report.bash_hosttype == "aarch64"' "$work/arm-proof.json"
  mkdir -p "$work/git/test/arm"
  sed 's/x86_64-linux/aarch64-linux/g' "$work/git/test/project/flake.nix" > "$work/git/test/arm/flake.nix"
  cp "$work/git/test/project/flake.lock" "$work/git/test/arm/flake.lock"
  git -C "$work/git/test/arm" init -b main
  git -C "$work/git/test/arm" add -f -- flake.nix flake.lock
  git -C "$work/git/test/arm" -c user.name=fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null commit -m 'test:portable ARM flake'
  api -X POST "http://$address/api/v1/repos" -d '{"owner":"test","name":"arm","url":"git://127.0.0.1:19418/test/arm","poll_interval":3600}' > "$work/arm-repo.json"
  for _ in $(seq 1 120); do
    api "http://$address/api/v1/repos/test/arm/runs" > "$work/arm-runs.json"
    if jq -e 'length == 1 and (.[0].status == "succeeded" or .[0].status == "failed")' "$work/arm-runs.json" >/dev/null; then break; fi
    sleep 1
  done
  jq -e 'length == 1 and .[0].status == "succeeded"' "$work/arm-runs.json"
  arm_run=$(jq -r '.[0].id' "$work/arm-runs.json")
  api "http://$address/api/v1/runs/$arm_run/jobs" > "$work/arm-jobs.json"
  jq -e 'length == 2 and all(.[]; .system == "aarch64-linux" and (.status == "succeeded" or .status == "cached"))' "$work/arm-jobs.json"
  arm_bash=$(nix derivation show "$(jq -r '.[0].drv_path' "$work/arm-jobs.json")" | jq -er 'to_entries[0].value.env.builder')
  native_bash=$(nix derivation show "$(jq -r '.[0].drv_path' "$work/jobs.json")" | jq -er 'to_entries[0].value.env.builder')
  guest "$native_bash -s -- '$arm_bash'" <<'EOF'
exec -a muros-argv0 "$1" -c 'test "$0" = muros-argv0'
EOF
fi
old_boot=$(guest 'cat /proc/sys/kernel/random/boot_id')
guest reboot || true
sleep 3
for _ in $(seq 1 90); do
  new_boot=$(guest 'cat /proc/sys/kernel/random/boot_id' 2>/dev/null || true)
  if [[ -n $new_boot && $new_boot != "$old_boot" ]]; then break; fi
  sleep 2
done
[[ -n $new_boot && $new_boot != "$old_boot" ]]
guest "$setup_bin status"
"$bin/muros" builder probe debian --system x86_64-linux > "$work/probe-after-reboot.json"
if [[ -n $emulation ]]; then
  guest "$emu status" > "$work/emulation-after-reboot.json"
  guest 'sha256sum -c /root/unrelated.sha256'
  "$bin/muros" builder probe debian --system aarch64-linux --emulated-on x86_64-linux > "$work/arm-after-reboot.json"
  guest 'printf "0\n" > /proc/sys/fs/binfmt_misc/status'
  if guest "$emu status"; then echo 'Globally disabled emulation was reported healthy.' >&2; exit 1; fi
  guest 'printf "1\n" > /proc/sys/fs/binfmt_misc/status'
  guest 'cp -p /etc/muros-worker-emulation/nix.conf /root/emulation-nix.conf; printf "\n# operator edit\n" >> /etc/muros-worker-emulation/nix.conf'
  if guest "$emu rollback $emu_ack"; then echo 'Emulation rollback overwrote file drift.' >&2; exit 1; fi
  guest 'cp -p /root/emulation-nix.conf /etc/muros-worker-emulation/nix.conf; printf "0\n" > /proc/sys/fs/binfmt_misc/muros-aarch64-linux'
  if guest "$emu rollback $emu_ack"; then echo 'Emulation rollback overwrote kernel drift.' >&2; exit 1; fi
  guest 'printf "1\n" > /proc/sys/fs/binfmt_misc/muros-aarch64-linux; systemctl is-active --quiet muros-worker.service'
  guest "$emu rollback $emu_ack" | tee "$work/emulation-rollback.log"
  guest 'sha256sum -c /root/pre-emulation.sha256 /root/unrelated.sha256 /root/ssh-before.sha256; test ! -e /proc/sys/fs/binfmt_misc/muros-aarch64-linux; test ! -e /etc/muros-worker-emulation; test ! -L /nix/var/nix/gcroots/muros-worker-emulation; ! systemctl is-enabled --quiet muros-worker-emulation.service'
  if "$bin/muros" builder probe debian --system aarch64-linux --emulated-on x86_64-linux > "$work/arm-after-rollback.json"; then echo 'ARM remained enabled after rollback.' >&2; exit 1; fi
  jq -e '.ready == false and .status == "failed"' "$work/arm-after-rollback.json"
  "$bin/muros" builder probe debian --system x86_64-linux > "$work/native-after-emulation.json"
  old_boot=$(guest 'cat /proc/sys/kernel/random/boot_id')
  guest reboot || true
  sleep 3
  for _ in $(seq 1 90); do
    new_boot=$(guest 'cat /proc/sys/kernel/random/boot_id' 2>/dev/null || true)
    if [[ -n $new_boot && $new_boot != "$old_boot" ]]; then break; fi
    sleep 2
  done
  [[ -n $new_boot && $new_boot != "$old_boot" ]]
  guest 'sha256sum -c /root/pre-emulation.sha256 /root/unrelated.sha256; test ! -e /proc/sys/fs/binfmt_misc/muros-aarch64-linux'
  guest "$setup_bin status"
  "$bin/muros" builder probe debian --system x86_64-linux > "$work/native-after-rollback-reboot.json"
  printf '%s\n' 'MUROS_PORTABLE_EMULATION_OK Debian13 ARM-sandbox argv0 reviewed-plan conflict-refusal reboot drift-refusal interrupted-apply rollback-retry native-continuity unrelated-formats-preserved'
fi
guest 'cp -p /etc/nix/nix.conf /root/installed.nix.conf; printf "\n# operator edit\n" >> /etc/nix/nix.conf'
if guest "$setup_bin rollback $ack"; then echo 'Rollback overwrote operator drift.' >&2; exit 1; fi
guest 'grep -q "operator edit" /etc/nix/nix.conf; systemctl is-active --quiet muros-worker.service; cp -p /root/installed.nix.conf /etc/nix/nix.conf'
guest "$setup_bin rollback $ack" | tee "$work/rollback.log"
guest 'sha256sum -c /root/nix-before.sha256; sha256sum -c /root/ssh-before.sha256; ! getent passwd muros-worker; test ! -e /etc/muros-worker; test ! -L /nix/var/nix/gcroots/muros-worker; systemctl is-active --quiet nix-daemon.service; ! systemctl is-active --quiet muros-worker.service'
printf '%s\n' 'MUROS_PORTABLE_WORKER_OK Debian13 existing-Nix reviewed-setup native-probe root-flake dependency aliases named-outputs reboot rollback-drift preserved-admin-SSH'
