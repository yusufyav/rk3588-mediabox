#!/usr/bin/env bash
#
# The half of scripts/intel/install.sh that runs on the Intel box.
#
#   on-box.sh install <stage> [<files>]
#                                install a stage; what it replaces is kept
#   on-box.sh rollback           put the last kept state back
#   on-box.sh receiver <files>   the satellite receiver's files only; no
#                                state is kept
# <files> is a directory with the receiver's files, removed at the end.
#
# A kept state is a directory under $kept, one per install:
#
#   previous        yes: there was a product, and it is in prefix/ once it has
#                   been moved there, in place until then; no: there was none
#   files, created  every /etc file the install writes or removes, and those
#                   of them that did not exist
#   etc/            the previous copy of the others
#   units           the units that were enabled, in the order they start
#   cli             the /usr/local/bin/mediaboxctl there was, link or file
#   unmasked        those of $masked that were not masked; a state from before
#                   this was kept has neither it nor cli
#   hdmi-level/     the VBT and GRUB's file of mediabox-hdmi-level, if they were
#                   in place
#   ready           written last: the state is whole and can be gone back to
#
# `$kept/in-progress` is a link to the state while the box is between two
# versions: made at once or not at all, and without room on the disk.
# An install or a rollback cut short -- killed, the disk full, the power gone
# -- is finished backwards from it: by the trap where there is one, else by
# the next rollback or install. Every step of going back can be run again.
#
# Installing what is installed already leaves no state: it would be one that
# goes back to the same version, in front of the one that does not.
#
# Not put back: packages installed for the product, bluealsa-aplay's
# enablement, /var/lib/mediabox/display-owner. State under /var/lib is the
# box's and is in no kept state; so are the receiver's files, which are of no
# version: each is one known by its sum, before and after.
#
# What depends on the box's distribution -- its packages, who has its network,
# how it boots -- is in on-box-debian.sh and on-box-arch.sh: the same functions
# in both. A stage has one of them, in front of this file, in its on-box.sh:
#
#   box_known            whether this is a box of that distribution
#   net_files            the /etc files the network's functions put
#   pending              under $kept, a change of the network waiting for a boot
#   network_known, network_reads <stage>    whether the network can be changed
#   network_keep <state>, network_forward, network_back <state>
#   packages <list>, fan_tools <stage>
#   system_forward       before the product's units start
#   system_back <state>  after its files are back
set -euo pipefail
umask 022

prefix=/opt/rk3588-mediabox
kept=/var/lib/mediabox-install
units=(mediabox-console-off mediabox-display-seed mediabox-display-observer
  mediabox-wireless mediabox-bt-agent mediabox-media-worker mediaboxd-rs mediabox-tv-ui
  mediabox-fan-driver mediabox-hdmi-level)

# What the product masks, and the command it puts in the path.
masked=(ctrl-alt-del.target systemd-rfkill.service systemd-rfkill.socket)
cli=/usr/local/bin/mediaboxctl

# The last installed version's script for the HDMI signal level, which puts
# back what was kept of it: the version gone back to may have none.
level="$kept/mediabox-hdmi-level"

intel_box() {
  [ "$(uname -m)" = x86_64 ] && [ ! -e /proc/device-tree ] &&
    grep -qsx DRIVER=i915 /sys/class/drm/card*/device/uevent
}

stop_all() {
  systemctl stop mediabox-player.service mediabox-dvb.service 2>/dev/null || true
  # The daemon before Kodi and the browser, and what Kodi's end asks for after
  # them: else the interface comes up in the middle of this.
  systemctl stop mediaboxd-rs 2>/dev/null || true
  systemctl stop kodi mediabox-browser 2>/dev/null || true
  systemctl stop mediabox-display-recover 2>/dev/null || true
  systemctl stop mediabox-tv-ui mediabox-media-worker \
    mediabox-display-observer mediabox-bt-agent 2>/dev/null || true
  # After the daemon that writes to the chip: the firmware's fan curve goes back
  # in it and the driver out, by the script of the version that is there.
  systemctl stop mediabox-fan-driver 2>/dev/null || true
  # Started again it says anew what is so; stopped it changes nothing.
  systemctl stop mediabox-hdmi-level 2>/dev/null || true
}

reload_all() {
  systemctl daemon-reload
  systemd-hwdb update
  udevadm control --reload
  udevadm trigger --subsystem-match=input --action=change
  systemctl kill -s HUP systemd-logind.service
}

# The product's units: the installed version's own, and this one's.
product_units() {
  { cat "$prefix/share/units" 2>/dev/null || true; printf '%s\n' "${units[@]}"; } | awk '!seen[$0]++'
}

# start_all <file naming the units>
start_all() {
  local list
  mapfile -t list <"$1"
  systemctl enable -q "${list[@]}" && systemctl start "${list[@]}"
}

# check install | back: of a version gone back to, live television is only told
# about: it is that version, whatever it has.
check() {
  local unit failed=0
  sleep 8
  for unit in mediabox-display-observer mediabox-media-worker mediaboxd-rs mediabox-tv-ui; do
    if [ "$(systemctl is-active $unit)" = active ] && [ "$(systemctl show -P NRestarts $unit)" = 0 ]; then
      echo "  ok    $unit"
    else
      echo "  FAIL  $unit"; journalctl -b -u $unit -n 15 --no-pager; failed=1
    fi
  done
  if ! check_live; then
    if [ "$1" = back ]; then echo "  --    (live television, of the version gone back to: a warning only)"; else failed=1; fi
  fi
  return $failed
}

# Live television's programs start on this box and its decoders are there. No
# USB is opened and nothing is drawn.
check_live() {
  local gst="$prefix/gstreamer-1.26" bin name said failed=0
  # Straight at its libraries: started without a plan of the sound it ends by
  # itself, and would open nothing.
  for bin in mediabox-live mediabox-dvb; do
    if [ ! -e "$prefix/bin/$bin" ]; then echo "  FAIL  $bin is not in this version"; failed=1; continue; fi
    if said="$(ldd "$prefix/bin/$bin" 2>&1)" && ! grep -q 'not found' <<<"$said"; then
      echo "  ok    $bin"
    else
      echo "  FAIL  $bin"; grep 'not found' <<<"$said" || true; failed=1
    fi
  done
  # libusb is opened by name as the program runs, so asked of the program; the
  # receiver's files only where the box has the ones known (receiver_files says).
  said="$("$prefix/bin/mediabox-dvb" selftest 2>/dev/null || true)"
  if python3 -c '
import json, sys
report = json.loads(sys.argv[1])
bad = [c for c in report["checks"] if not c["ok"] and (c["name"] != "firmware" or sys.argv[2] == "files")]
for c in bad: print("       ", c["name"], c["detail"])
sys.exit(bool(bad) or report["usb_open_attempts"] != 0)' "$said" \
    "$(receiver_known /var/lib/mediabox-dvb/firmware && echo files || true)" 2>/dev/null; then
    echo "  ok    mediabox-dvb selftest"
  else
    echo "  FAIL  mediabox-dvb selftest"; failed=1
  fi
  mkdir -p /var/cache/mediabox-live
  for name in vah264dec vah265dec vampeg2dec vadeinterlace; do
    if GST_PLUGIN_SYSTEM_PATH_1_0="$gst/lib/gstreamer-1.0" GST_REGISTRY_1_0="/var/cache/mediabox-live/gstreamer-registry.$(uname -m).bin" \
      timeout 60 "$gst/bin/gst-inspect-1.0" --exists "$name" 2>/dev/null; then
      echo "  ok    $name"
    elif [ "$name" = vadeinterlace ]; then
      echo "  --    $name is not there: interlaced channels (1080i, 576i) do not open"
    else
      echo "  FAIL  $name"; failed=1
    fi
  done
  return $failed
}

# receiver_put <dir>: the receiver's files from there, each whole or not at
# all, and only as they are known. By the program of the version installed.
receiver_put() {
  local from="$1" to=/var/lib/mediabox-dvb/firmware name
  receiver_known "$from" || { echo "$from does not hold the receiver's two files as they are known; they were not changed" >&2; return 1; }
  install -d -m 0700 /var/lib/mediabox-dvb "$to"
  for name in libdvb_usb_phy.so dvb-usb-it9303-01.fw; do
    chown root:root "$from/$name"
    chmod 0600 "$from/$name"
    put "$from/$name" "$to/$name"
  done
  sync
}

receiver_known() {
  "$prefix/bin/mediabox-dvb" firmware-check --firmware-dir "$1" >/dev/null 2>&1 &&
    echo "5213a5a38872661277a2cc1b2dfdfe88faf06f41205f460f3b51857f0568b484  $1/dvb-usb-it9303-01.fw" | sha256sum --quiet -c - 2>/dev/null
}

# The receiver's own files, which no package has (install.sh).
receiver_files() {
  local dir=/var/lib/mediabox-dvb/firmware
  if [ ! -e "$dir/libdvb_usb_phy.so" ] || [ ! -e "$dir/dvb-usb-it9303-01.fw" ]; then
    echo "its files are not on this box; live television does not start (MEDIABOX_DVB_FIRMWARE, install.sh --receiver)"
  elif receiver_known "$dir"; then
    echo "its files are there"
  else
    echo "its files are not the ones known; live television does not start (MEDIABOX_DVB_FIRMWARE, install.sh --receiver)"
  fi
}

# put <from> <to>: a file with its mode, whole or not at all. Directories
# that are there keep theirs.
put() {
  if cmp -s "$1" "$2" && [ "$(stat -c %a:%u:%g "$1")" = "$(stat -c %a:%u:%g "$2")" ]; then return; fi
  mkdir -p "$(dirname "$2")"
  rm -f "$2.mediabox-new"
  cp -a "$1" "$2.mediabox-new"
  mv -fT "$2.mediabox-new" "$2"
}

# under_way: the state an install or a rollback was cut short on, if one was.
under_way() {
  if [ -L "$kept/in-progress" ]; then readlink "$kept/in-progress"; else rm -f "$kept/in-progress"; fi
}

# prepare <stage>: the new version beside the old, from here on without the
# stage, which may go away: what it was to hold is said by its sums, and the
# copies are held against them.
prepare() {
  rm -rf "$prefix.new" "$kept/.etc" "$kept/.network"
  cp "$1/SHA256SUMS" "$kept/.sums"
  ( cd "$1" && sha256sum --quiet -c "$kept/.sums" )
  cp -a "$1/root/opt/rk3588-mediabox" "$prefix.new"
  mkdir "$kept/.etc"
  cp -a "$1/root/etc" "$kept/.etc/"
  cp -a "$1/network" "$kept/.network"
  sed "/  packages\//d; s#  root/opt/rk3588-mediabox/#  $prefix.new/#; s#  root/etc/#  $kept/.etc/etc/#; s#  network/#  $kept/.network/#" "$kept/.sums" |
    sha256sum --quiet -c -
  sed -n 's#^[^ ]*  root/etc/#etc/#p' "$kept/.sums" >"$prefix.new/share/etc-files"
  printf '%s\n' "${units[@]}" >"$prefix.new/share/units"
  cp "$kept/.sums" "$prefix.new/share/stage-sums"
}

# keep_state <dir>: what is installed now, but for the prefix itself.
keep_state() {
  local keep="$1" rel unit
  mkdir -p "$keep/etc"
  if [ -d "$prefix" ]; then echo yes; else echo no; fi >"$keep/previous"
  { cat "$prefix.new/share/etc-files"; printf '%s\n' "${net_files[@]}"
    cat "$prefix/share/etc-files" 2>/dev/null || true; } |
    sed '/^$/d' | LC_ALL=C sort -u >"$keep/files"
  : >"$keep/created"
  while read -r rel; do
    if [ -e "/$rel" ]; then ( cd / && cp -a --parents "$rel" "$keep/" ); else echo "$rel" >>"$keep/created"; fi
  done <"$keep/files"
  product_units | while read -r unit; do
    if [ "$(systemctl is-enabled "$unit.service" 2>/dev/null)" = enabled ]; then echo "$unit"; fi
  done >"$keep/units"
  if [ -e "$cli" ] || [ -L "$cli" ]; then cp -a "$cli" "$keep/cli"; fi
  for unit in "${masked[@]}"; do
    case "$(systemctl is-enabled "$unit" 2>/dev/null || true)" in masked*) ;; *) echo "$unit" ;; esac
  done >"$keep/unmasked"
  network_keep "$keep"
  "$prefix.new/bin/mediabox-hdmi-level" keep "$keep/hdmi-level"
  sync
  : >"$keep/ready"
  sync
}

# The EXIT trap until the product is touched.
untouched() {
  local status=$?
  receiver_gone
  [ "$status" = 0 ] || echo "the install ended before it changed the product ($(cat "$prefix/BUILD-INFO" 2>/dev/null || echo none)); there is nothing to roll back" >&2 || true
}

# The receiver's files this was given, wherever this ends. In /run, for an end
# that asks nobody.
receiver_gone() { [ -z "$receiver" ] || rm -rf "$receiver"; }

install_() {
  local stage="$1" keep rel unit same
  trap untouched EXIT
  trap 'exit 129' HUP INT TERM PIPE
  keep="$(under_way)"
  if [ -n "$keep" ]; then
    echo "== an install or a rollback was cut short; it is taken back first"
    go_back "$keep"
  fi
  # The switch is made of renames: both sides on one file system.
  [ "$(stat -c %d "$kept")" = "$(stat -c %d "$(dirname "$prefix")")" ] || {
    echo "$kept and $prefix are not on one file system; nothing was changed" >&2; exit 1; }
  network_known || exit 1
  packages "$stage/runtime-packages.txt"
  network_reads "$stage" || exit 1
  fan_tools "$stage"

  # Everything that takes room or time, with the product still running.
  prepare "$stage"
  keep="$kept/$(date +%Y%m%d-%H%M%S)"
  mkdir "$keep"
  keep_state "$keep"
  put "$prefix.new/bin/mediabox-hdmi-level" "$level"

  # From here to the end, anything that fails is taken back.
  taking="$keep"
  trap taken_back EXIT
  trap 'exit 129' HUP INT TERM PIPE
  ln -s "$keep" "$kept/in-progress"
  sync
  stop_all
  for unit in $(cat "$keep/units"); do
    grep -qx "$unit" "$prefix.new/share/units" || systemctl disable -q "$unit.service" 2>/dev/null || true
  done
  if [ -d "$prefix" ]; then mv -T "$prefix" "$keep/prefix"; fi
  mv -T "$prefix.new" "$prefix"
  while read -r rel; do
    if net_file "$rel"; then continue; fi
    if grep -qxF "$rel" "$prefix/share/etc-files"; then put "$kept/.etc/$rel" "/$rel"; else rm -f "/$rel"; fi
  done <"$keep/files"
  ln -sfn "$prefix/bin/mediaboxctl" "$cli"
  # Named by the control plane's ReadWritePaths=, which systemd wants there.
  install -d -m 0755 /etc/netplan
  install -d -m 0750 /var/lib/mediabox /var/lib/mediabox-browser
  # Kodi's home, which its unit wants there (tmpfiles.d/mediabox-kodi.conf).
  install -d -m 0755 /var/tmp/kodi-home

  systemctl mask -q "${masked[@]}"
  systemctl disable -q --now bluealsa-aplay.service 2>/dev/null || true
  reload_all
  system_forward
  network_forward
  systemctl enable -q bluealsa.service
  systemctl restart bluealsa.service
  # This box's television is the interface's (mediaboxd_rs::owner); only said
  # once, a choice made later in Settings stays.
  [ -e /var/lib/mediabox/display-owner ] || echo mediabox >/var/lib/mediabox/display-owner
  start_all "$prefix/share/units"
  if [ -n "$receiver" ]; then receiver_put "$receiver"; fi
  check install
  echo "== fan: $(cat /run/mediabox-fan/driver 2>/dev/null || echo "no driver")"
  echo "== hdmi level: $(cat /run/mediabox-hdmi-level/status 2>/dev/null || echo "not known")"
  echo "== satellite receiver: $(receiver_files)"
  if cmp -s "$prefix/share/stage-sums" "$keep/prefix/share/stage-sums"; then same=yes; else same=no; fi
  sync
  rm -f "$kept/in-progress"
  trap receiver_gone EXIT
  trap - HUP INT TERM PIPE
  echo "== installed $(cat "$prefix/BUILD-INFO"); before it: $keep"
  rm -rf "$kept/.etc" "$kept/.network" "$kept/.sums"
  if [ "$same" = yes ]; then
    rm -rf "$keep"
    echo "== the same version was there; what --rollback goes back to is as it was"
  fi
  prune
}

# The install's EXIT trap. Whoever was listening may be gone: what is said
# goes to a file, and to them if they are there.
taken_back() {
  local status=$?
  trap - EXIT
  trap '' HUP INT TERM PIPE
  receiver_gone
  echo "the install failed ($status); taking it back" >&2 || true
  local went
  # Not in an `||` list: set -e would be off inside it.
  set +e
  ( set -e; go_back "$taking" ) >"$kept/taken-back.log" 2>&1
  went=$?
  cat "$kept/taken-back.log" >&2 || true
  if [ -L "$kept/in-progress" ]; then
    echo "it could not be taken back; run --rollback" >&2 || true
  elif [ "$went" != 0 ]; then
    echo "it is taken back and does not run; there is nothing to roll back" >&2 || true
  else
    echo "it is taken back; there is nothing to roll back" >&2 || true
  fi
  exit 1
}

# go_back <state>: the box as it was when the state was kept.
go_back() {
  local keep="$1" rel previous unit
  # Its last step is the state's own removal: then only the mark was left.
  if [ ! -d "$keep" ]; then rm -f "$kept/in-progress"; return; fi
  [ -e "$keep/ready" ] || { echo "$keep is not whole; nothing was changed" >&2; return 1; }
  previous="$(cat "$keep/previous")"
  if [ "$previous" = yes ] && [ ! -d "$keep/prefix" ] && [ ! -d "$prefix" ]; then
    echo "$keep: the version it kept is neither in it nor in $prefix; nothing was changed" >&2
    return 1
  fi
  [ -L "$kept/in-progress" ] || { ln -s "$keep" "$kept/in-progress"; sync; }
  stop_all
  # Units the kept version did not have enabled go before their files do.
  for unit in $(product_units); do
    grep -qx "$unit" "$keep/units" || systemctl disable -q "$unit.service" 2>/dev/null || true
  done
  if [ "$previous" = no ]; then
    rm -rf "$prefix"
    rm -f "$cli"
    if [ -e "$keep/cli" ] || [ -L "$keep/cli" ]; then cp -a "$keep/cli" "$cli"; fi
  elif [ -d "$keep/prefix" ]; then
    rm -rf "$prefix"
    mv -T "$keep/prefix" "$prefix"
  fi
  rm -rf "$prefix.new" "$kept/.etc" "$kept/.network"
  # What is put back before what is removed.
  while read -r rel; do
    rm -f "/$rel.mediabox-new"
    if net_file "$rel" || grep -qxF "$rel" "$keep/created"; then continue; fi
    put "$keep/$rel" "/$rel"
  done <"$keep/files"
  while read -r rel; do
    if ! net_file "$rel"; then rm -f "/$rel"; fi
  done <"$keep/created"
  # The driver was built for the version that is gone, if the one that is back
  # has none; it is out of the kernel since stop_all.
  [ -e "$prefix/bin/mediabox-fan-driver" ] || rm -rf /var/lib/mediabox-fan
  # What the kernel is given changes at the next boot, not here.
  if [ -e "$level" ]; then bash "$level" back "$keep/hdmi-level"; fi
  reload_all
  system_back "$keep"
  network_back "$keep"
  if [ "$previous" = yes ]; then
    start_all "$keep/units" || {
      echo "the version before is in place and its units do not start; run --rollback again" >&2; return 1; }
    echo "== back to $(cat "$prefix/BUILD-INFO")"
  else
    if [ -e "$keep/unmasked" ]; then mapfile -t masked <"$keep/unmasked"; fi
    [ "${#masked[@]}" = 0 ] || systemctl unmask -q "${masked[@]}"
    rm -f /var/lib/mediabox-install/mediabox-hdmi-level
    echo "== the product is off this box; its state in /var/lib/mediabox* is kept"
  fi
  sync
  mv -T "$keep" "$kept/.done"
  rm -f "$kept/in-progress"
  rm -rf "$kept/.done"
  if [ "$previous" = yes ] && ! check back; then
    echo "the version before is in place and does NOT RUN (FAIL above); another --rollback would go to an older one" >&2
    return 1
  fi
}

# The whole states, oldest first.
states() {
  find "$kept/" -mindepth 2 -maxdepth 2 -name ready -printf '%h\n' | LC_ALL=C sort
}

# Three states back is enough to return to; the rest, and what was never
# whole, is disk.
prune() {
  local keep last
  last="$(states | tail -n 3)"
  for keep in "$kept"/*/; do
    keep="${keep%/}"
    # Not a state: the network's change, waiting for its boot.
    [ "$keep" != "$pending" ] || continue
    grep -qxF "$keep" <<<"$last" || rm -rf "$keep"
  done
}

version() {
  if [ -e "$1/BUILD-INFO" ]; then
    echo "$(date -r "$1/BUILD-INFO" '+%Y-%m-%d %H:%M') $(grep -o 'source=[^ ]*' "$1/BUILD-INFO" | tail -n 1)"
  else echo "no product"; fi
}

rollback() {
  local keep to
  keep="$(under_way)"
  [ -n "$keep" ] || keep="$(states | tail -n 1)"
  [ -n "$keep" ] || { echo "nothing kept to go back to; nothing was changed" >&2; exit 1; }
  # Cut short before the version was moved there, it is still in place.
  if [ -d "$keep/prefix" ]; then to="$keep/prefix"; elif [ "$(cat "$keep/previous" 2>/dev/null)" = no ]; then to=; else to="$prefix"; fi
  echo "== going back from $(version "$prefix") to $(version "$to")"
  go_back "$keep"
}

intel_box || { echo "$(uname -n) is not an Intel box (x86_64, i915, no device tree); nothing was changed" >&2; exit 1; }
box_known || { echo "$(uname -n) runs another distribution than this was built for; nothing was changed" >&2; exit 1; }
case "${1:-}" in
  install) : "${2:?install needs the stage}" ;;
  receiver) : "${2:?receiver needs a directory}" ;;
  rollback) ;;
  *) echo "usage: on-box.sh install <stage> [<files>] | receiver <files> | rollback" >&2; exit 2 ;;
esac
receiver=
case "$1" in install) receiver="${3:-}" ;; receiver) receiver="$2" ;; esac
trap receiver_gone EXIT
mkdir -p "$kept"
exec 9>"$kept/.lock"
flock -n 9 || { echo "another install or rollback is running; nothing was changed" >&2; exit 1; }
rm -rf "$kept/.done"
case "$1" in
  install) install_ "$2" ;;
  receiver)
    [ -z "$(under_way)" ] || { echo "an install or a rollback was cut short; run --rollback first" >&2; exit 1; }
    receiver_put "$receiver"
    echo "== satellite receiver: $(receiver_files)" ;;
  rollback) rollback ;;
esac
