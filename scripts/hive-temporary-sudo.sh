#!/usr/bin/env bash
set -euo pipefail

sudoers=/etc/sudoers
state=/run/muros-migration-sudo
grant_user=bresilla

die() {
  printf '%s\n' "$*" >&2
  exit 1
}

own_mount() {
  [[ -f "$state/sudoers" ]] &&
    findmnt -rn -M "$sudoers" >/dev/null &&
    [[ $(stat -Lc '%d:%i' "$sudoers") == $(stat -Lc '%d:%i' "$state/sudoers") ]]
}

failed_enable() {
  local status=$?
  if own_mount && ! umount -- "$sudoers"; then
    printf 'Unmount failed; retained recovery files in %s\n' "$state" >&2
    return "$status"
  fi
  rm -rf -- "$state"
  return "$status"
}

enable_grant() {
  [[ -f "$sudoers" && ! -L "$sudoers" ]] || die 'Expected a regular, non-symlink sudoers file'
  [[ ! -e "$state" && ! -L "$state" ]] || die "State already exists: use status or revoke first"
  if findmnt -rn -M "$sudoers" >/dev/null; then
    die 'Refusing to replace an existing sudoers mount'
  fi
  getent passwd "$grant_user" >/dev/null || die "Unknown user: $grant_user"
  visudo -c -f "$sudoers"
  mkdir -m 0700 -- "$state"
  trap failed_enable EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  cp -- "$sudoers" "$state/original"
  chmod 0400 "$state/original"
  cat "$state/original" > "$state/sudoers"
  printf '\n# Temporary Muros migration grant.\n%s ALL=(ALL:ALL) NOPASSWD: ALL\n' "$grant_user" >> "$state/sudoers"
  chmod 0440 "$state/sudoers"
  visudo -c -f "$state/sudoers"
  mount --bind -- "$state/sudoers" "$sudoers"
  mount -o remount,bind,ro -- "$sudoers"
  visudo -c -f "$sudoers"
  own_mount || die 'Temporary sudoers mount verification failed'
  trap - EXIT HUP INT TERM
  printf 'Temporary passwordless sudo enabled for %s.\n' "$grant_user"
  printf 'Reboot or run this script with revoke to remove it.\n'
  printf 'Revoke before any NixOS activation that rewrites /etc/sudoers.\n'
}

revoke_grant() {
  if [[ ! -e "$state" && ! -L "$state" ]]; then
    printf 'No temporary grant state exists.\n'
    return
  fi
  [[ -d "$state" && ! -L "$state" && -f "$state/original" && ! -L "$state/sudoers" ]] ||
    die 'Unexpected temporary grant state; refusing cleanup'
  [[ $(stat -c '%u:%a' "$state") == '0:700' ]] || die 'Temporary grant state is not root-owned and private'
  if findmnt -rn -M "$sudoers" >/dev/null; then
    own_mount || die 'Sudoers mount is not ours; refusing to unmount it'
    umount -- "$sudoers"
  fi
  visudo -c -f "$sudoers"
  rm -rf -- "$state"
  printf 'Temporary grant removed; original sudoers policy is active.\n'
}

main() {
  export PATH=/run/current-system/sw/bin:/usr/sbin:/usr/bin:/sbin:/bin
  [[ $EUID -eq 0 ]] || die 'Run this script with sudo on Hive'
  [[ $(hostname -s) == hive ]] || die 'This script is restricted to Hive'
  [[ $# -le 1 ]] || die 'Usage: hive-temporary-sudo.sh [enable|status|revoke]'
  case ${1:-enable} in
    enable) enable_grant ;;
    revoke) revoke_grant ;;
    status)
      if own_mount; then
        printf 'Temporary passwordless sudo is active for %s.\n' "$grant_user"
      else
        printf 'Temporary passwordless sudo mount is not active.\n'
        return 1
      fi
      ;;
    *) die 'Usage: hive-temporary-sudo.sh [enable|status|revoke]' ;;
  esac
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  main "$@"
fi
