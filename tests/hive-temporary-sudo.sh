#!/usr/bin/env bash
set -euo pipefail

script=$(realpath scripts/hive-temporary-sudo.sh)
shell=${MUROS_TEST_SHELL:?enter the Nix dev shell}
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
bash -n "$script"
unshare --user --map-root-user --mount "$shell" -s -- "$script" "$scratch" <<'TEST'
set -euo pipefail
source "$1"
sudoers="$2/policy"
state="$2/state"
grant_user=$(id -un)
printf 'root ALL=(ALL:ALL) ALL\n' > "$sudoers"
chmod 0440 "$sudoers"
cp "$sudoers" "$2/baseline"
before=$(sha256sum "$sudoers")
enable_grant
own_mount
grep -F "$grant_user ALL=(ALL:ALL) NOPASSWD: ALL" "$sudoers"
[[ $(stat -c '%a' "$sudoers") == 440 ]]
findmnt -rn -M "$sudoers" -o OPTIONS | grep -E '(^|,)ro(,|$)'
if (enable_grant); then
  echo 'Duplicate enable unexpectedly succeeded' >&2
  exit 1
fi
own_mount
revoke_grant
[[ ! -e "$state" ]]
[[ $(sha256sum "$sudoers") == "$before" ]]
revoke_grant
TEST
cmp "$scratch/policy" "$scratch/baseline"

unshare --user --map-root-user --mount "$shell" -s -- "$script" "$scratch" <<'TEST'
set -euo pipefail
source "$1"
sudoers="$2/policy"
state="$2/state"
grant_user=$(id -un)
enable_grant
TEST
cmp "$scratch/policy" "$scratch/baseline"
rm -rf -- "$scratch/state"

if unshare --user --map-root-user --mount "$shell" -s -- "$script" "$scratch" <<'TEST'
set -euo pipefail
source "$1"
sudoers="$2/policy"
state="$2/state"
grant_user=$(id -un)
mount() { return 1; }
enable_grant
TEST
then
  echo 'Failed mount unexpectedly succeeded' >&2
  exit 1
fi
[[ ! -e "$scratch/state" ]]
cmp "$scratch/policy" "$scratch/baseline"

if unshare --user --map-root-user --mount "$shell" -s -- "$script" "$scratch" <<'TEST'
set -euo pipefail
source "$1"
sudoers="$2/policy"
state="$2/state"
grant_user=$(id -un)
marker="$2/unmounted"
mount() {
  if [[ $1 == --bind ]]; then command mount "$@"; else return 1; fi
}
umount() {
  command umount "$@"
  printf 'unmounted\n' > "$marker"
}
enable_grant
TEST
then
  echo 'Failed remount unexpectedly succeeded' >&2
  exit 1
fi
[[ ! -e "$scratch/state" && -f "$scratch/unmounted" ]]
cmp "$scratch/policy" "$scratch/baseline"
echo MUROS_TEMPORARY_SUDO_OK
