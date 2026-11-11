#!@bash@/bin/bash
set -euo pipefail
export PATH='@tools@:/usr/sbin:/usr/bin:/sbin:/bin'
unset NIX_CONFIG NIX_REMOTE NIX_CONF_DIR
export NIX_USER_CONF_FILES=/dev/null
umask 077
state=/var/lib/muros-worker
config=/etc/muros-worker
unit=/etc/systemd/system/muros-worker.service
root=/nix/var/nix/gcroots/muros-worker
user=muros-worker
session='@session@'
package='@package@'

die() { printf '%s\n' "$*" >&2; exit 1; }
hash() { sha256sum "$1" | cut -d ' ' -f 1; }
exists() { [[ -e $1 || -L $1 ]]; }
plain() { [[ -f $1 && ! -L $1 ]] || die "Expected a regular file: $1"; }

host_checks() {
  [[ $(uname -s) == Linux ]] || die 'Only systemd Linux workers are supported.'
  [[ ! -e /etc/NIXOS ]] || die 'Use nixosModules.worker on NixOS.'
  [[ -d /run/systemd/system ]] || die 'An existing systemd installation is required.'
  for binary in /usr/bin/systemctl /usr/sbin/sshd /usr/sbin/useradd /usr/sbin/userdel; do
    [[ -x $binary ]] || die "Missing prerequisite: $binary"
  done
  plain /etc/nix/nix.conf
  plain /etc/machine-id
  [[ -S /nix/var/nix/daemon-socket/socket ]] || die 'An existing multi-user Nix daemon is required.'
  /usr/bin/systemctl is-active --quiet nix-daemon.service || die 'nix-daemon.service must already be active.'
  [[ $(stat -c %u /etc/nix/nix.conf) == 0 ]] || die 'nix.conf must be root-owned.'
  [[ $(stat -c %a /etc/nix/nix.conf) =~ ^[0-7][024][024]$ ]] || die 'nix.conf must not be writable by other users.'
}

vacant() {
  for path in "$state" "$config" "$unit" "$root"; do
    ! exists "$path" || die "Refusing to replace an existing installation: $path"
  done
  ! getent passwd "$user" >/dev/null || die "Account already exists: $user"
  ! getent group "$user" >/dev/null || die "Group already exists: $user"
  ! /usr/bin/systemctl cat muros-worker.service >/dev/null 2>&1 || die 'A worker unit already exists.'
}

validate_inputs() {
  [[ $public_key =~ ^(ssh-ed25519|ssh-rsa|ecdsa-sha2-nistp(256|384|521))\ [A-Za-z0-9+/]+=*$ ]] || die 'Supply one plain SSH public key, without authorized_keys options.'
  ssh-keygen -lf /dev/stdin <<< "$public_key" >/dev/null || die 'Invalid controller public key.'
  [[ $listen =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}$ && $listen != 0.0.0.0 ]] || die 'Select one explicit local IPv4 address, not a wildcard.'
  ip -j -4 address show | jq -e --arg ip "$listen" 'any(.[].addr_info[]; .local == $ip)' >/dev/null || die 'Listen address is not assigned to this computer.'
  [[ $port =~ ^[1-9][0-9]{3,4}$ && $port -ge 1024 && $port -le 65535 ]] || die 'Port must be between 1024 and 65535.'
  ! ss -H -ltn | awk '{print $4}' | grep -Eq ":$port$" || die 'The selected TCP port is already listening.'
}

sshd_config() {
  cat <<EOF
AddressFamily inet
ListenAddress $listen
Port $port
HostKey $config/host_key
PidFile /run/muros-worker/sshd.pid
AllowUsers $user
AuthorizedKeysFile $config/authorized_keys
AuthenticationMethods publickey
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitEmptyPasswords no
PermitRootLogin no
UsePAM no
StrictModes yes
AllowAgentForwarding no
AllowTcpForwarding no
AllowStreamLocalForwarding no
PermitTTY no
PermitTunnel no
X11Forwarding no
PermitUserEnvironment no
PermitUserRC no
ForceCommand $session/bin/muros-worker-session
LogLevel VERBOSE
EOF
}

unit_config() {
  cat <<EOF
[Unit]
Description=Muros restricted Nix SSH worker
Wants=network-online.target
After=network-online.target nix-daemon.service

[Service]
Type=simple
RuntimeDirectory=muros-worker
ExecStartPre=/usr/sbin/sshd -t -f $config/sshd_config
ExecStart=/usr/sbin/sshd -D -e -f $config/sshd_config
Restart=on-failure
RestartSec=3
KillMode=control-group

[Install]
WantedBy=multi-user.target
EOF
}

plan() {
  host_checks
  vacant
  validate_inputs
  jq -n --arg machine "$(cat /etc/machine-id)" --arg before "$(hash /etc/nix/nix.conf)" \
    --arg package "$package" --arg key "$public_key" --arg listen "$listen" --argjson port "$port" \
    --arg sshd "$(sshd_config)" --arg unit "$(unit_config)" \
    --argjson profile "$(SSH_ORIGINAL_COMMAND=muros-worker-info-v1 "$session/bin/muros-worker-session")" \
    '{schema:1, machine_id:$machine, nix_conf_sha256:$before, package:$package,
      public_key:$key, listen:$listen, port:$port, profile:$profile,
      files:{"/etc/muros-worker/sshd_config":$sshd,"/etc/systemd/system/muros-worker.service":$unit,
        "/etc/muros-worker/nix.conf":"extra-trusted-users = muros-worker"},
      actions:["create dedicated muros-worker account with root-equivalent Nix trust",
        "back up /etc/nix/nix.conf and append the managed include",
        "generate a private SSH host key and print its public fingerprint",
        "retain this package with a Nix GC root",
        "restart nix-daemon.service (may interrupt other Nix work)",
        "enable a separate restricted SSH listener on the specified address and port"],
      unchanged:["existing SSH configuration and listener","firewall","global builders and core limits",
        "emulation and binfmt registration","operating-system activation"],
      rollback:"stop worker sessions, restore Nix configuration, restart Nix daemon, remove only managed files and account; refuse operator drift"}'
}

acknowledge() {
  [[ ${1:-} == --acknowledge-root-equivalent-nix-access && ${2:-} == --restart-nix-daemon && $# == 2 ]] || \
    die 'Explicit acknowledgement required: --acknowledge-root-equivalent-nix-access --restart-nix-daemon'
  [[ $EUID == 0 ]] || die 'Apply and rollback require root on the selected worker.'
  exec 9>/run/muros-worker-setup.lock
  flock -n 9 || die 'Another worker setup operation is running.'
}

remember() {
  printf '%s %s %s\n' "$(hash "$1")" "$(stat -c '%u:%g:%a' "$1")" "$1" >> "$state/managed.sha256"
}

replace_nix_config() {
  local temporary
  temporary=$(mktemp /etc/nix/.muros.XXXXXX)
  cp -p "$1" "$temporary"
  mv -T "$temporary" /etc/nix/nix.conf
}

apply() {
  local input=$1
  shift
  acknowledge "$@"
  plain "$input"
  local supplied expected
  supplied=$(jq -S . "$input")
  public_key=$(jq -er '.public_key' <<< "$supplied")
  listen=$(jq -er '.listen' <<< "$supplied")
  port=$(jq -er '.port' <<< "$supplied")
  expected=$(plan | jq -S .)
  [[ $supplied == "$expected" ]] || die 'Plan does not match this machine, package, inputs or current configuration. Review a fresh plan.'
  install -d -m 700 "$state"
  printf '%s\n' "$supplied" > "$state/plan.json"
  printf '%s\n' preparing > "$state/phase"
  cp -p /etc/nix/nix.conf "$state/nix.conf.before"
  cp -p /etc/nix/nix.conf "$state/nix.conf.after"
  printf '\ninclude %s/nix.conf\n' "$config" >> "$state/nix.conf.after"
  : > "$state/managed.sha256"
  trap 'printf "Setup stopped; backups are in %s. Inspect and use this package to rollback before retrying.\n" "$state" >&2' ERR
  install -d -m 755 "$config"
  printf '%s\n' "$public_key" > "$config/authorized_keys"
  chmod 644 "$config/authorized_keys"
  remember "$config/authorized_keys"
  ssh-keygen -l -f "$config/authorized_keys" >/dev/null
  ssh-keygen -q -t ed25519 -N '' -f "$config/host_key"
  remember "$config/host_key"
  remember "$config/host_key.pub"
  sshd_config > "$config/sshd_config"
  chmod 644 "$config/sshd_config"
  remember "$config/sshd_config"
  printf '%s\n' "extra-trusted-users = $user" > "$config/nix.conf"
  chmod 644 "$config/nix.conf"
  remember "$config/nix.conf"
  unit_config > "$unit"
  chmod 644 "$unit"
  remember "$unit"
  /usr/sbin/useradd --system --user-group --no-create-home --home-dir /nonexistent \
    --shell '@bash@/bin/bash' --password '*' "$user"
  getent passwd "$user" > "$state/account"
  getent group "$user" > "$state/group"
  ln -s "$package" "$root"
  /usr/sbin/sshd -t -f "$config/sshd_config"
  replace_nix_config "$state/nix.conf.after"
  /usr/bin/systemctl daemon-reload
  /usr/bin/systemctl restart nix-daemon.service
  /usr/bin/systemctl enable --now muros-worker.service
  /usr/bin/systemctl is-active --quiet muros-worker.service
  printf '%s\n' installed > "$state/phase"
  trap - ERR
  status
}

unchanged() {
  plain "$state/plan.json"
  [[ $(jq -er .package "$state/plan.json") == "$package" ]] || die 'Use the exact setup package recorded in the installation plan.'
  while read -r digest metadata path; do
    if exists "$path"; then
      plain "$path"
      [[ $(hash "$path") == "$digest" ]] || die "Operator change detected; refusing to overwrite $path"
      [[ $(stat -c '%u:%g:%a' "$path") == "$metadata" ]] || die "Ownership or permissions changed: $path"
    else
      [[ $(cat "$state/phase") != installed ]] || die "Managed file is missing: $path"
    fi
  done < "$state/managed.sha256"
  plain /etc/nix/nix.conf
  local current overlay=${1:-}
  current=$(hash /etc/nix/nix.conf)
  [[ $current == "$(hash "$state/nix.conf.before")" || $current == "$(hash "$state/nix.conf.after")" || $current == "$overlay" ]] || die 'nix.conf changed; reconcile it manually before rollback.'
  if exists "$root"; then
    [[ -L $root && $(readlink "$root") == "$package" ]] || die 'GC root changed; refusing rollback.'
  fi
  if [[ -f $state/account ]]; then
    [[ $(getent passwd "$user") == "$(cat "$state/account")" && $(getent group "$user") == "$(cat "$state/group")" ]] || die 'Worker account changed; refusing rollback.'
  elif getent passwd "$user" >/dev/null || getent group "$user" >/dev/null; then
    die 'Incomplete account creation; inspect it manually before rollback.'
  fi
  if [[ -d $config ]]; then
    while IFS= read -r path; do
      grep -Fq " $path" "$state/managed.sha256" || die "Unmanaged file found: $path"
    done < <(find "$config" -mindepth 1 -maxdepth 1 -print)
  fi
}

rollback() {
  acknowledge "$@"
  ! exists /var/lib/muros-worker-emulation || die 'Roll back the owned emulation layer before removing the native worker.'
  unchanged
  /usr/bin/systemctl disable --now muros-worker.service
  replace_nix_config "$state/nix.conf.before"
  /usr/bin/systemctl restart nix-daemon.service
  while read -r _ _ path; do
    if exists "$path"; then rm -- "$path"; fi
  done < "$state/managed.sha256"
  if [[ -d $config ]]; then rmdir "$config"; fi
  if [[ -f $state/account ]]; then /usr/sbin/userdel "$user"; fi
  if getent group "$user" >/dev/null; then /usr/sbin/groupdel "$user"; fi
  if [[ -L $root ]]; then rm -- "$root"; fi
  /usr/bin/systemctl daemon-reload
  printf '%s\n' rolled-back > "$state/phase"
  local archive
  archive="$state.rolled-back-$(date -u +%Y%m%dT%H%M%SZ)-$$"
  mv "$state" "$archive"
  printf 'Worker removed; original configuration restored. Audit backup: %s\n' "$archive"
}

status() {
  [[ $EUID == 0 ]] || die 'Status requires root to inspect the installation record.'
  local overlay='' emulation=/var/lib/muros-worker-emulation emulator
  if exists "$emulation"; then
    plain "$emulation/plan.json"
    plain "$emulation/nix.conf.before"
    [[ $(hash "$emulation/nix.conf.before") == "$(hash "$state/nix.conf.after")" ]] || die 'Emulation was not installed over the unchanged native worker configuration.'
    emulator=$(jq -er .package "$emulation/plan.json")
    [[ $emulator == /nix/store/* && -x $emulator/bin/muros-worker-emulation ]] || die 'Installed emulation package is unavailable.'
    "$emulator/bin/muros-worker-emulation" status >/dev/null
    overlay=$(hash "$emulation/nix.conf.after")
  fi
  unchanged "$overlay"
  printf 'phase: %s\n' "$(cat "$state/phase")"
  printf 'package: %s\n' "$package"
  /usr/bin/systemctl is-active muros-worker.service || true
  printf 'Verify this host key through your trusted admin channel before enrollment:\n'
  cat "$config/host_key.pub"
  ssh-keygen -lf "$config/host_key.pub"
}

case ${1:-} in
  plan)
    [[ $# == 4 ]] || die 'Usage: muros-worker-setup plan PUBLIC_KEY_FILE LOCAL_IPV4 PORT > plan.json'
    plain "$2"
    ssh-keygen -lf "$2" >/dev/null
    [[ $(awk 'NF && $1 !~ /^#/ {n++} END {print n+0}' "$2") == 1 ]] || die 'Provide exactly one controller public key.'
    public_key=$(awk 'NF && $1 !~ /^#/ {print $1 " " $2}' "$2")
    listen=$3
    port=$4
    plan
    ;;
  apply) [[ $# -ge 2 ]] || die 'Apply requires a reviewed plan.'; shift; apply "$@" ;;
  rollback) shift; rollback "$@" ;;
  status) [[ $# == 1 ]] || die 'Status takes no arguments.'; status ;;
  *) die 'Usage: muros-worker-setup {plan|apply|status|rollback}' ;;
esac
