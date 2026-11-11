#!@bash@/bin/bash
set -euo pipefail
export PATH='@tools@:/usr/sbin:/usr/bin:/sbin:/bin'
umask 077
state=/var/lib/muros-worker-emulation
config=/etc/muros-worker-emulation
unit=/etc/systemd/system/muros-worker-emulation.service
root=/nix/var/nix/gcroots/muros-worker-emulation
binfmt=/proc/sys/fs/binfmt_misc
package='@package@'
formats='@formats@'

die() { printf '%s\n' "$*" >&2; exit 1; }
hash() { sha256sum "$1" | cut -d ' ' -f 1; }
exists() { [[ -e $1 || -L $1 ]]; }
plain() { [[ -f $1 && ! -L $1 ]] || die "Expected a regular file: $1"; }
mounted() { findmnt -rn -t binfmt_misc -M "$binfmt" >/dev/null; }
hex() { printf '%b' "$1" | od -An -v -tx1 | tr -d ' \n'; }

host_checks() {
  [[ $EUID == 0 ]] || die 'Run on the selected worker as root.'
  [[ $(uname -s) == Linux && "$(uname -m)-linux" == '@native@' ]] || die 'Package does not match the native Linux host.'
  [[ ! -e /etc/NIXOS ]] || die 'Use services.muros-worker.emulatedSystems on NixOS.'
  [[ -d /run/systemd/system ]] || die 'An existing systemd installation is required.'
  plain /etc/nix/nix.conf
  plain /etc/machine-id
  plain /var/lib/muros-worker/plan.json
  [[ $(cat /var/lib/muros-worker/phase) == installed ]] || die 'Prepare the native worker first.'
  /usr/bin/systemctl cat proc-sys-fs-binfmt_misc.mount >/dev/null || die 'The standard systemd binfmt mount unit is required.'
  /usr/bin/systemctl is-active --quiet nix-daemon.service || die 'nix-daemon.service must be active.'
  [[ $(stat -c %u /etc/nix/nix.conf) == 0 && $(stat -c %a /etc/nix/nix.conf) =~ ^[0-7][024][024]$ ]] || die 'nix.conf must be root-owned and not writable by others.'
}

selection() {
  [[ $# -gt 0 ]] || die 'Explicitly select at least one foreign Linux system.'
  selected=$(jq -cn --args '$ARGS.positional | unique | sort' "$@")
  while IFS= read -r system; do
    jq -e --arg system "$system" 'has($system)' "$formats" >/dev/null || die "Unsupported or native execution system: $system"
  done < <(jq -r '.[]' <<< "$selected")
}

registrations() {
  local system interpreter magic mask headers dynamic
  while IFS= read -r system; do
    interpreter=$(jq -r --arg system "$system" '.[$system].interpreter' "$formats")
    [[ -x $interpreter && ${#interpreter} -le 127 ]] || die "Invalid interpreter: $interpreter"
    headers=$(readelf -l "$interpreter")
    dynamic=$(readelf -d "$interpreter")
    ! grep -q INTERP <<< "$headers" || die 'Emulation requires static interpreters.'
    ! grep -q NEEDED <<< "$dynamic" || die 'Emulation requires static interpreters.'
    magic=$(hex "$(jq -r --arg system "$system" '.[$system].magicOrExtension' "$formats")")
    mask=$(hex "$(jq -r --arg system "$system" '.[$system].mask' "$formats")")
    jq -cn --arg system "$system" --arg interpreter "$interpreter" --arg digest "$(hash "$interpreter")" \
      --arg magic "$magic" --arg mask "$mask" \
      '{system:$system,name:("muros-"+$system),interpreter:$interpreter,sha256:$digest,offset:0,magic:$magic,mask:$mask,flags:"PF"}'
  done < <(jq -r '.[]' <<< "$selected")
}

kernel_record() {
  local text interpreter flags offset magic mask
  text=$(cat "$1")
  interpreter=$(awk '$1 == "interpreter" {print $2}' <<< "$text")
  flags=$(awk '$1 == "flags:" {print $2}' <<< "$text" | fold -w1 | sort | tr -d '\n')
  offset=$(awk '$1 == "offset" {print $2}' <<< "$text")
  magic=$(awk '$1 == "magic" {print $2}' <<< "$text")
  mask=$(awk '$1 == "mask" {print $2}' <<< "$text")
  if [[ -z $mask && $magic =~ ^([0-9a-f]{2})+$ ]]; then mask=${magic//?/f}; fi
  jq -cn --arg interpreter "$interpreter" --arg flags "$flags" --arg offset "$offset" \
    --arg magic "$magic" --arg mask "$mask" --arg status "${text%%$'\n'*}" \
    '{interpreter:$interpreter,flags:$flags,offset:$offset,magic:$magic,mask:$mask,status:$status}'
}

overlaps() {
  local a=$1 b=$2 ao bo am bm ak bk start end i ai bi av bv avm bvm
  ao=$(jq -r .offset <<< "$a"); bo=$(jq -r .offset <<< "$b")
  am=$(jq -r .magic <<< "$a"); bm=$(jq -r .magic <<< "$b")
  ak=$(jq -r .mask <<< "$a"); bk=$(jq -r .mask <<< "$b")
  [[ $ao =~ ^[0-9]+$ && $bo =~ ^[0-9]+$ && $am =~ ^([0-9a-f]{2})+$ && $bm =~ ^([0-9a-f]{2})+$ ]] || return 0
  [[ $ak =~ ^([0-9a-f]{2})+$ && $bk =~ ^([0-9a-f]{2})+$ && ${#am} == "${#ak}" && ${#bm} == "${#bk}" ]] || return 0
  start=$((ao > bo ? ao : bo)); end=$((ao + ${#am}/2 < bo + ${#bm}/2 ? ao + ${#am}/2 : bo + ${#bm}/2))
  for ((i=start; i<end; i++)); do
    ai=$(((i-ao)*2)); bi=$(((i-bo)*2))
    av=$((16#${am:ai:2})); bv=$((16#${bm:bi:2})); avm=$((16#${ak:ai:2})); bvm=$((16#${bk:bi:2}))
    if (((av ^ bv) & avm & bvm)); then return 1; fi
  done
  return 0
}

matches() {
  local actual expected=$2
  actual=$(kernel_record "$1")
  jq -e --argjson expected "$expected" '
    .status == "enabled" and .interpreter == $expected.interpreter and .flags == "FP"
    and .offset == ($expected.offset|tostring) and .magic == $expected.magic and .mask == $expected.mask
  ' <<< "$actual" >/dev/null
}

conflicts() {
  local records=$1 allow_owned=$2 row other name path
  local seen=()
  while IFS= read -r row; do
    name=$(jq -r .name <<< "$row")
    for other in "${seen[@]}"; do
      ! overlaps "$row" "$other" || die 'Selected systems have overlapping ELF formats; select one representation.'
    done
    seen+=("$row")
    if ! mounted; then continue; fi
    for path in "$binfmt"/*; do
      [[ ${path##*/} != register && ${path##*/} != status && -f $path ]] || continue
      if [[ ${path##*/} == "$name" && $allow_owned == yes ]]; then
        matches "$path" "$row" || die "Owned kernel registration changed: $path"
      else
        other=$(kernel_record "$path")
        ! overlaps "$row" "$other" || die "Existing binary format overlaps selected emulation: $path"
      fi
    done
  done < <(jq -c '.[]' <<< "$records")
}

inventory() {
  local path directory
  for directory in /etc/binfmt.d /run/binfmt.d /usr/local/lib/binfmt.d /usr/lib/binfmt.d; do
    [[ -d $directory ]] || continue
    while IFS= read -r -d '' path; do
      [[ -f $path || $(readlink -f "$path") == /dev/null ]] || die "Unsupported binfmt configuration: $path"
      jq -cn --arg path "$path" --arg digest "$(hash "$path")" --arg target "$(readlink -f "$path")" '{path:$path,sha256:$digest,target:$target}'
    done < <(find "$directory" -maxdepth 1 -name '*.conf' -print0 | sort -z)
  done
  if mounted; then
    for path in "$binfmt"/*; do
      [[ ${path##*/} != register && -f $path ]] || continue
      jq -cn --arg path "$path" --arg digest "$(hash "$path")" '{path:$path,sha256:$digest}'
    done
  fi
}

unit_config() {
  cat <<EOF
[Unit]
Description=Muros explicitly approved foreign Linux execution formats
Wants=proc-sys-fs-binfmt_misc.mount
After=proc-sys-fs-binfmt_misc.mount systemd-binfmt.service
Before=nix-daemon.service muros-worker.service
RequiresMountsFor=/nix/store

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=$package/bin/muros-worker-emulation _activate
ExecStop=$package/bin/muros-worker-emulation _deactivate

[Install]
WantedBy=multi-user.target
EOF
}

plan() {
  host_checks
  local path records active=false is_mounted=false
  for path in "$state" "$config" "$unit" "$root"; do
    ! exists "$path" || die "Refusing to replace an existing installation: $path"
  done
  ! /usr/bin/systemctl cat muros-worker-emulation.service >/dev/null 2>&1 || die 'An emulation unit already exists.'
  selection "$@"
  records=$(registrations | jq -s .)
  conflicts "$records" no
  if mounted; then
    is_mounted=true
    [[ $(cat "$binfmt/status") == enabled ]] || die 'The shared binfmt registry is disabled.'
  fi
  if /usr/bin/systemctl is-active --quiet muros-worker.service; then active=true; fi
  jq -n --arg machine "$(cat /etc/machine-id)" --arg package "$package" --arg before "$(hash /etc/nix/nix.conf)" \
    --arg worker "$(hash /var/lib/muros-worker/plan.json)" --argjson active "$active" --argjson mounted "$is_mounted" \
    --argjson registrations "$records" --argjson inventory "$(inventory | jq -s 'sort_by(.path)')" \
    --arg unit "$(unit_config)" --arg nix "extra-extra-platforms = $(jq -r 'join(" ")' <<< "$selected")" \
    '{schema:1,machine_id:$machine,package:$package,native_system:"@native@",nix_conf_sha256:$before,
      worker_plan_sha256:$worker,worker_active:$active,binfmt_mounted:$mounted,registrations:$registrations,inventory:$inventory,
      files:{"/etc/systemd/system/muros-worker-emulation.service":$unit,"/etc/muros-worker-emulation/nix.conf":$nix},
      actions:["stop and restore the current worker SSH listener if active",
        "mount the standard shared binfmt filesystem if necessary",
        "register only selected foreign ELF formats with static PF interpreters (host-wide)",
        "enable a dedicated boot unit without restarting systemd-binfmt or replacing other formats",
        "back up nix.conf and append a managed additive extra-platforms include",
        "restart nix-daemon.service (may interrupt unrelated Nix work)","retain this package with a GC root"],
      unchanged:["existing binary format registrations and binfmt.d files","administrator SSH","firewall","global builders and compiler-core settings","Muros enrollment and scheduling"],
      rollback:"refuse drift, remove only owned formats/files/unit/root, restore exact Nix config; leave shared kernel module and mount available"}'
}

acknowledge() {
  [[ $# == 2 && $1 == --acknowledge-host-wide-emulation && $2 == --restart-nix-daemon ]] || die 'Required: --acknowledge-host-wide-emulation --restart-nix-daemon'
  [[ $EUID == 0 ]] || die 'Apply and rollback require root on the selected worker.'
  exec 9>/run/muros-worker-setup.lock
  flock -n 9 || die 'Another worker preparation operation is running.'
}

remember() { printf '%s %s %s\n' "$(hash "$1")" "$(stat -c '%u:%g:%a' "$1")" "$1" >> "$state/managed.sha256"; }
replace_nix() {
  local temporary
  temporary=$(mktemp /etc/nix/.muros-emulation.XXXXXX)
  cp -p "$1" "$temporary"
  mv -T "$temporary" /etc/nix/nix.conf
}

unchanged() {
  [[ $EUID == 0 ]] || die 'Root is required to inspect preparation records.'
  plain "$state/plan.json"
  [[ $(jq -r .package "$state/plan.json") == "$package" ]] || die 'Use the exact package recorded in the plan.'
  [[ $(hash /var/lib/muros-worker/plan.json) == "$(jq -r .worker_plan_sha256 "$state/plan.json")" ]] || die 'Native worker installation changed.'
  local digest metadata path current row name
  while read -r digest metadata path; do
    if exists "$path"; then
      plain "$path"
      [[ $(hash "$path") == "$digest" && $(stat -c '%u:%g:%a' "$path") == "$metadata" ]] || die "Managed file changed: $path"
    else
      [[ $(cat "$state/phase") != installed ]] || die "Managed file is missing: $path"
    fi
  done < "$state/managed.sha256"
  plain /etc/nix/nix.conf
  current=$(hash /etc/nix/nix.conf)
  [[ $current == "$(hash "$state/nix.conf.before")" || $current == "$(hash "$state/nix.conf.after")" ]] || die 'nix.conf changed; reconcile it before rollback.'
  if exists "$root"; then [[ -L $root && $(readlink "$root") == "$package" ]] || die 'Emulator GC root changed.'; fi
  if [[ -d $config ]]; then
    while IFS= read -r path; do
      grep -Fq " $path" "$state/managed.sha256" || die "Unmanaged file found: $path"
    done < <(find "$config" -mindepth 1 -maxdepth 1 -print)
  fi
  while IFS= read -r row; do
    name=$(jq -r .name <<< "$row")
    if mounted && exists "$binfmt/$name"; then matches "$binfmt/$name" "$row" || die "Owned kernel registration changed: $name"; fi
  done < <(jq -c '.registrations[]' "$state/plan.json")
}

activate() {
  unchanged
  mounted || die 'binfmt_misc is not mounted; inspect the standard mount unit.'
  [[ $(cat "$binfmt/status") == enabled ]] || die 'The shared binfmt registry is disabled.'
  [[ $(hash /etc/nix/nix.conf) == "$(hash "$state/nix.conf.after")" ]] || die 'Prepared Nix configuration is not active.'
  local row name magic mask interpreter
  conflicts "$(jq -c .registrations "$state/plan.json")" yes
  while IFS= read -r row; do
    name=$(jq -r .name <<< "$row")
    if exists "$binfmt/$name"; then continue; fi
    magic=$(jq -r '.magic | gsub("(?<byte>..)"; "\\x\(.byte)")' <<< "$row")
    mask=$(jq -r '.mask | gsub("(?<byte>..)"; "\\x\(.byte)")' <<< "$row")
    interpreter=$(jq -r .interpreter <<< "$row")
    [[ $(hash "$interpreter") == "$(jq -r .sha256 <<< "$row")" ]] || die 'Interpreter content changed.'
    printf ':%s:M:0:%s:%s:%s:PF\n' "$name" "$magic" "$mask" "$interpreter" > "$binfmt/register"
    matches "$binfmt/$name" "$row" || die "Kernel registration did not match: $name"
  done < <(jq -c '.registrations[]' "$state/plan.json")
}

deactivate() {
  unchanged
  local name
  while IFS= read -r name; do
    if mounted && exists "$binfmt/$name"; then printf '%s\n' -1 > "$binfmt/$name"; fi
  done < <(jq -r '.registrations[].name' "$state/plan.json")
}

apply() {
  local input=$1 supplied expected was_active
  shift
  acknowledge "$@"
  plain "$input"
  supplied=$(jq -S . "$input")
  mapfile -t systems < <(jq -er '.registrations[].system' <<< "$supplied")
  expected=$(plan "${systems[@]}" | jq -S .)
  [[ $supplied == "$expected" ]] || die 'Plan is stale, modified, or belongs to another host/package; review a fresh plan.'
  install -d -m 700 "$state"
  printf '%s\n' "$supplied" > "$state/plan.json"
  printf '%s\n' preparing > "$state/phase"
  cp -p /etc/nix/nix.conf "$state/nix.conf.before"
  cp -p /etc/nix/nix.conf "$state/nix.conf.after"
  printf '\ninclude %s/nix.conf\n' "$config" >> "$state/nix.conf.after"
  : > "$state/managed.sha256"
  trap 'printf "Emulation setup stopped; inspect %s and use this package to rollback.\n" "$state" >&2' ERR
  install -d -m 755 "$config"
  jq -r '.files["/etc/muros-worker-emulation/nix.conf"]' <<< "$supplied" > "$config/nix.conf"
  chmod 644 "$config/nix.conf"; remember "$config/nix.conf"
  unit_config > "$unit"
  chmod 644 "$unit"; remember "$unit"
  ln -s "$package" "$root"
  was_active=$(jq -r .worker_active <<< "$supplied")
  if [[ $was_active == true ]]; then
    printf '%s\n' true > "$state/listener-restore"
    /usr/bin/systemctl stop muros-worker.service
  fi
  replace_nix "$state/nix.conf.after"
  /usr/bin/systemctl daemon-reload
  /usr/bin/systemctl enable --now muros-worker-emulation.service
  /usr/bin/systemctl is-active --quiet muros-worker-emulation.service
  /usr/bin/systemctl restart nix-daemon.service
  if [[ $was_active == true ]]; then
    /usr/bin/systemctl start muros-worker.service
    rm -- "$state/listener-restore"
  fi
  printf '%s\n' installed > "$state/phase"
  trap - ERR
  status
}

rollback() {
  acknowledge "$@"
  unchanged
  local active=false path archive
  if /usr/bin/systemctl is-active --quiet muros-worker.service; then active=true; fi
  if [[ $active == true ]]; then printf '%s\n' true > "$state/listener-restore"; fi
  if exists "$state/listener-restore"; then
    plain "$state/listener-restore"
    [[ $(cat "$state/listener-restore") == true ]] || die 'Listener recovery record changed.'
  fi
  printf '%s\n' rolling-back > "$state/phase"
  if [[ $active == true ]]; then /usr/bin/systemctl stop muros-worker.service; fi
  if /usr/bin/systemctl cat muros-worker-emulation.service >/dev/null 2>&1; then /usr/bin/systemctl disable --now muros-worker-emulation.service; fi
  deactivate
  replace_nix "$state/nix.conf.before"
  /usr/bin/systemctl restart nix-daemon.service
  while read -r _ _ path; do if exists "$path"; then rm -- "$path"; fi; done < "$state/managed.sha256"
  if [[ -d $config ]]; then rmdir "$config"; fi
  if [[ -L $root ]]; then rm -- "$root"; fi
  /usr/bin/systemctl daemon-reload
  if exists "$state/listener-restore"; then
    /usr/bin/systemctl start muros-worker.service
    rm -- "$state/listener-restore"
  fi
  printf '%s\n' rolled-back > "$state/phase"
  archive="$state.rolled-back-$(date -u +%Y%m%dT%H%M%SZ)-$$"
  mv "$state" "$archive"
  printf 'Owned emulation removed; original Nix configuration restored. Audit backup: %s\n' "$archive"
}

status() {
  unchanged
  [[ $(cat "$state/phase") == installed ]] || die 'Preparation is incomplete; inspect the journal before recovery.'
  [[ $(hash /etc/nix/nix.conf) == "$(hash "$state/nix.conf.after")" ]] || die 'Prepared Nix configuration is not active.'
  [[ -L $root ]] || die 'Emulator GC root is missing.'
  mounted || die 'The shared binfmt registry is not mounted.'
  [[ $(cat "$binfmt/status") == enabled ]] || die 'The shared binfmt registry is not enabled.'
  /usr/bin/systemctl is-active --quiet muros-worker-emulation.service || die 'Emulation boot unit is not active.'
  local row name
  while IFS= read -r row; do
    name=$(jq -r .name <<< "$row")
    [[ -f $binfmt/$name ]] || die "Emulation is not active: $name"
    matches "$binfmt/$name" "$row" || die "Emulation changed: $name"
  done < <(jq -c '.registrations[]' "$state/plan.json")
  jq '{phase:"installed",package,native_system,registrations,execution_verified:false}' "$state/plan.json"
}

case ${1:-} in
  plan) shift; plan "$@" ;;
  apply) [[ $# -ge 2 ]] || die 'Apply requires a reviewed plan.'; shift; apply "$@" ;;
  rollback) shift; rollback "$@" ;;
  status) [[ $# == 1 ]] || die 'Status takes no arguments.'; status ;;
  _activate) [[ $# == 1 ]] || die 'Invalid unit invocation.'; activate ;;
  _deactivate) [[ $# == 1 ]] || die 'Invalid unit invocation.'; deactivate ;;
  *) die 'Usage: muros-worker-emulation {plan SYSTEM...|apply PLAN ACKNOWLEDGEMENTS|status|rollback ACKNOWLEDGEMENTS}' ;;
esac
