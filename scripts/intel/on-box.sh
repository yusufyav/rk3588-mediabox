#!/usr/bin/env bash
#
# The half of scripts/intel/install.sh that runs on the Intel box.
#
#   on-box.sh install <stage>    install a stage; what it replaces is kept
#   on-box.sh rollback           put the last kept state back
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
# Not put back: packages installed for the product (systemd-resolved goes on
# answering, for ifupdown's dhcpcd as well), bluealsa-aplay's
# enablement, /var/lib/mediabox/display-owner. State under /var/lib is the
# box's and is in no kept state.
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
  systemctl stop mediabox-player.service 2>/dev/null || true
  systemctl stop mediabox-tv-ui mediaboxd-rs mediabox-media-worker \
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

# ---------------------------------------------------------------- the network
#
# The wired ports are networkd's in the product (packaging/intel/network), and
# ifupdown's on the Debian it is installed over. Who has them is said by these
# files, and they change together or not at all: with the new ones on the disk
# and the old owner still on the port, the first `netplan apply` or `networkctl
# reload` of the running product would give the port two owners, or none. So
# while a cable is in -- it may be what this runs over -- they are left as they
# are and the change waits in $pending for the next boot, where a unit makes it
# before anything looks at a port. With no cable in, the same script makes it
# at once.
net_files=(etc/netplan/10-dhcp-all-interfaces.yaml etc/network/interfaces)
pending="$kept/network-pending"
handover=mediabox-network-handover
# While the change waits, networkd is not to take a port ifupdown has, whatever
# file is written for it (an address tried on the television): first in order,
# and gone with /run at the boot.
hands_off=/run/systemd/network/00-mediabox-ifupdown.network
# There while the ports change hands at once: found by the next run, that was
# cut short, and the files being right says nothing of who has the ports. A
# boot settles it, and it is gone with /run.
begun=/run/mediabox-network-begun

net_file() { [ "$1" = "${net_files[0]}" ] || [ "$1" = "${net_files[1]}" ]; }

# The wired ports ifupdown has, by its own record: written as it starts on a
# port, and the same for an `auto` one, which networking.service brings up, as
# for an `allow-hotplug` one, which has a unit of its own.
ifupdown_ports() {
  { ifquery --state 2>/dev/null || true; } | sed -n 's/^\(e[^=]*\)=.*/\1/p'
}

# ifupdown_has <root>: the interfaces there gives ifupdown a wired port.
ifupdown_has() { grep -qsE '^[[:space:]]*iface[[:space:]]+e' "$1/etc/network/interfaces"; }

# ifupdown_drop <port>: by the file that gave it the port, which is still there.
ifupdown_drop() {
  systemctl stop "ifup@$1.service"
  if ifupdown_ports | grep -xF "$1" >/dev/null; then ifdown "$1"; fi
}

# ifupdown_take <port>: as the boot does it. The unit is for `allow-hotplug`
# ports only and does nothing to another; that one's DHCP client is given a
# unit too, not to be left in the session this runs in.
ifupdown_take() {
  if ifquery --allow hotplug -l | grep -xF "$1" >/dev/null; then
    systemctl start "ifup@$1.service"
  else
    systemd-run -q --no-block -p Type=oneshot -p RemainAfterExit=yes ifup "$1"
  fi
}

wired_in_use() {
  local port
  for port in /sys/class/net/e*; do
    if [ "$(cat "$port/carrier" 2>/dev/null)" = 1 ]; then return 0; fi
  done
  return 1
}

# The wired ports are set up as Debian's installer leaves them, or as this
# product does: DHCP and nothing else. Anything written by hand -- an address,
# a bridge, a radio given to ifupdown, another netplan file for the wires --
# would be lost, and is a person's to move first. So is a port given to
# ifupdown in a file of its own: the product's interfaces reads that one too.
# The file the product puts its own in the place of is looked into as well:
# DHCP on the wires, as Armbian, an installer or this product writes it, and
# nothing else.
network_known() {
  local other='' file
  for file in /etc/network/interfaces /etc/network/interfaces.d/*; do
    [ -f "$file" ] || continue
    # What is known is named; any other line is somebody's.
    other+="$(awk -v main="$([ "$file" = /etc/network/interfaces ] && echo 1)" '
      { sub(/#.*/, "") } NF == 0 { next }
      $1 == "iface" && NF == 4 && $2 == "lo" && $3 ~ /^inet6?$/ && $4 == "loopback" { next }
      $1 == "iface" && NF == 4 && main && $2 ~ /^e/ && $3 ~ /^inet6?$/ && $4 ~ /^(dhcp|auto)$/ { next }
      $1 ~ /^source/ && $2 ~ /^\/etc\/network\/interfaces\.d(\/\*)?$/ { next }
      $1 == "auto" || $1 ~ /^allow-/ || $1 ~ /^no-/ { next }
      { print }' "$file")"
  done
  other+="$(grep -lE '^[[:space:]]*(ethernets|bridges|bonds|vlans):' /etc/netplan/*.yaml 2>/dev/null |
    grep -vE '/(10-dhcp-all-interfaces|60-mediabox-ethernet)\.yaml$' || true)"
  file="/${net_files[0]}"
  if [ -f "$file" ] && ! plain_dhcp "$file"; then other+="${other:+$'\n'}$file"; fi
  [ -z "$other" ] || {
    printf '%s\n' "the wired network is set up by hand; move it to netplan first. Nothing was changed:" "$other" >&2
    return 1
  }
}

# plain_dhcp <netplan file>: what the product's own file does for the ports it
# names, and nothing beside it: DHCP of both kinds, no wait at boot, on ports
# the product's `e*` takes too. Every line is a known one with the value it has
# there; anything else would be lost, or come out otherwise.
plain_dhcp() {
  awk '
    function no() { bad = 1; exit }
    function ours(port) { return port ~ /^e[][A-Za-z0-9_.*?-]*$/ }
    function done_with() { if (port != "" && !(four && six && free && ours(port))) bad = 1 }
    { sub(/(^|[ \t])#.*/, ""); sub(/[ \t\r]+$/, "") }
    $0 == "" || $0 == "---" { next }
    /\t/ { no() }
    {
      match($0, /^ */); depth = RLENGTH
      line = substr($0, depth + 1); gsub(/["\047]/, "", line)
      while (levels && depth <= at[levels]) levels--
      up = levels ? key[levels] : ""
      if (line !~ /^[^ :]+:( |$)/) no()
      name = line; sub(/:.*/, "", name)
      value = line; sub(/^[^:]*:[ ]*/, "", value)
      at[++levels] = depth; key[levels] = name
      yes = value ~ /^(true|yes|on)$/
    }
    levels == 1 { if (name != "network" || value != "") no(); next }
    levels == 2 && name == "version" { if (value != "2") no(); next }
    levels == 2 && name == "renderer" { if (value != "networkd") no(); next }
    levels == 2 { if (name != "ethernets" || value != "") no(); next }
    key[2] != "ethernets" { no() }
    levels == 3 { if (value != "") no(); done_with(); port = name; four = six = free = 0; next }
    levels == 4 && name == "dhcp4" && yes { four = 1; next }
    levels == 4 && name == "dhcp6" && yes { six = 1; next }
    levels == 4 && name == "optional" && yes { free = 1; next }
    levels == 4 && name == "match" && value == "" { port = "?"; next }
    levels == 4 && name == "match" && value ~ /^[{] *name: *[^,{}]+[}]$/ {
      port = value; sub(/^[{] *name: */, "", port); sub(/ *[}]$/, "", port); next
    }
    levels == 5 && up == "match" && name == "name" && value != "" { port = value; next }
    { no() }
    END { done_with(); exit bad }' "$1"
}

# netplan takes the files there are with the ones of <stage>. One it does not
# take, were it the radio's alone, would keep the wired ports from networkd at
# every boot. Tried in a directory of its own.
netplan_reads() {
  local root="$kept/.netplan-try" said
  rm -rf "$root"
  mkdir -p "$root/etc" "$root/run"
  if [ -d /etc/netplan ]; then cp -a /etc/netplan "$root/etc/"; fi
  if [ -d /run/netplan ]; then cp -a /run/netplan "$root/run/"; fi
  cp -a "$1/network/etc/netplan" "$root/etc/"
  if ! said="$(/usr/libexec/netplan/generate --root-dir "$root" 2>&1)"; then
    printf '%s\n' "netplan does not take the files in /etc/netplan; correct them first. The product was not changed:" \
      "${said//$root/}" >&2
    rm -rf "$root"
    return 1
  fi
  rm -rf "$root"
}

# The script and the unit that make a waiting change.
write_handover() {
  cat >"$kept/$handover" <<'HANDOVER'
#!/bin/bash
# Written by scripts/intel/on-box.sh: gives the wired ports to networkd, or
# back to ifupdown, by the files in network-pending. Whose the ports are is said
# by one file, /etc/network/interfaces: it changes first on the way back, and
# on the way to networkd last, when netplan has written what networkd is to
# read. Wherever this ends, by itself or not, the ports are the one's or the
# other's; what is left of the change is made at the next boot.
#
# "settle" is for after it, however it ended: while the change waits and the
# ports are ifupdown's, networkd is to take none, whatever file there is for it.
set -euo pipefail
umask 022
pending=/var/lib/mediabox-install/network-pending
hand=/etc/netplan/60-mediabox-ethernet.yaml
hands_off=/run/systemd/network/00-mediabox-ifupdown.network
ifupdowns() { grep -qsE '^[[:space:]]*iface[[:space:]]+e' "$1/etc/network/interfaces"; }
if [ "${1:-}" = settle ]; then
  if [ -d "$pending" ] && ifupdowns ""; then
    mkdir -p /run/systemd/network
    printf '[Match]\nName=e*\n\n[Link]\nUnmanaged=yes\n' >"$hands_off"
  else
    rm -f "$hands_off"
  fi
  exit 0
fi
[ -d "$pending" ] || exit 0
put() {
  [ -e "$pending/files/$1" ] || return 0
  mkdir -p "/$(dirname "$1")"
  cp -a "$pending/files/$1" "/$1.mediabox-new"
  mv -fT "/$1.mediabox-new" "/$1"
}
if ifupdowns "$pending/files"; then put etc/network/interfaces; fi
put etc/netplan/10-dhcp-all-interfaces.yaml
while read -r rel; do rm -f "/$rel"; done <"$pending/remove"
# An address given to a port on the television is netplan's: put by while
# ifupdown has the port, and there again when networkd does.
if [ -e "$pending/aside" ]; then
  if [ -e "$hand" ]; then mv -fT "$hand" "$hand.ifupdown"; fi
  rm -f "/run${hand#/etc}" # one still being tried
elif [ -e "$hand.ifupdown" ] && [ ! -e "$hand" ]; then
  mv -T "$hand.ifupdown" "$hand"
fi
/usr/libexec/netplan/generate
put etc/network/interfaces
sync
rm -rf "$pending.done"
mv -T "$pending" "$pending.done"
if [ -e "$pending.done/last" ]; then
  rm -f /etc/systemd/system/mediabox-network-handover.service \
    /etc/systemd/system/sysinit.target.wants/mediabox-network-handover.service
fi
rm -rf "$pending.done"
HANDOVER
  cat >"/etc/systemd/system/$handover.service" <<'UNIT'
# Written by scripts/intel/on-box.sh.
[Unit]
Description=Hand the wired ports over between ifupdown and networkd
DefaultDependencies=no
ConditionPathExists=/var/lib/mediabox-install/network-pending
After=systemd-remount-fs.service
# udev starts ifupdown's ports as it finds them; networkd reads its files as
# it starts, and is only started by netplan where there were netplan files
# before this ran.
Before=systemd-udev-trigger.service network-pre.target systemd-networkd.service networking.service shutdown.target
Wants=network-pre.target systemd-networkd.service
Conflicts=shutdown.target

[Service]
Type=oneshot
ExecStart=/bin/bash /var/lib/mediabox-install/mediabox-network-handover
ExecStopPost=/bin/bash /var/lib/mediabox-install/mediabox-network-handover settle
# The network waits for this, and a oneshot has no end of its own.
TimeoutStartSec=90

[Install]
WantedBy=sysinit.target
UNIT
  systemctl enable -q "$handover.service"
}

drop_handover() {
  systemctl disable -q "$handover.service" 2>/dev/null || true
  rm -f "/etc/systemd/system/$handover.service" "$kept/$handover"
}

# network_to <wanted>: files/, what is to be there; remove, what is not;
# ports, what ifupdown is to have up; aside and last, as the script reads them.
network_to() {
  local want="$1" rel port same=yes back=no
  # A change that was still waiting is not wanted any more: the files are
  # what they were before it. Gone at once: the next boot would make what a
  # removal cut short had left of it.
  rm -rf "$pending.old"
  if [ -d "$pending" ]; then
    mv -T "$pending" "$pending.old"
    sync
    rm -rf "$pending.old"
  fi
  rm -f "$hands_off"
  if [ -e "$begun" ]; then same=no; fi
  for rel in "${net_files[@]}"; do
    if [ -e "$want/files/$rel" ] && ! cmp -s "$want/files/$rel" "/$rel"; then same=no; fi
    if grep -qxF "$rel" "$want/remove" && [ -e "/$rel" ]; then same=no; fi
  done
  # An address given on the television while the change waited.
  if [ -e "$want/aside" ] &&
    { [ -e /etc/netplan/60-mediabox-ethernet.yaml ] || [ -e /run/netplan/60-mediabox-ethernet.yaml ]; }; then same=no; fi
  if [ "$same" = yes ]; then
    if [ -e "$want/last" ]; then drop_handover; fi
    rm -rf "$want"
    return
  fi
  write_handover
  sync
  mv -T "$want" "$pending"
  sync
  if wired_in_use; then
    bash "$kept/$handover" settle
    echo "== a cable is in: the wired ports change hands at the next boot, and may get another address then"
    return
  fi
  local ports
  ports="$(cat "$pending/ports")"
  : >"$begun"
  for port in $(ifupdown_ports); do ifupdown_drop "$port"; done
  if ifupdown_has "$pending/files"; then back=yes; fi
  if ! bash "$kept/$handover"; then
    bash "$kept/$handover" settle
    # On the way back the ports are ifupdown's by now, and netplan's part can
    # wait: a file netplan does not take is no reason to stay half way.
    if [ "$back" = no ] || ! ifupdown_has ""; then return 1; fi
    echo "== netplan's files were not written anew; it is tried again at every boot"
  fi
  systemctl daemon-reload
  systemctl start systemd-networkd.service
  networkctl reload
  if [ "$back" = yes ] && [ -z "$ports" ]; then
    echo "== ifupdown had no wired port up when this state was kept; the ones it is to have come up at the next boot"
  fi
  for port in $ports; do
    ifupdown_take "$port" || echo "== $port was not taken back by ifupdown; the next boot does it"
  done
  rm -f "$begun"
}

# The network this version is to have.
network_forward() {
  local want="$kept/.network-want"
  rm -rf "$want"
  mkdir -p "$want"
  cp -a "$kept/.network" "$want/files"
  : >"$want/remove"
  : >"$want/ports"
  network_to "$want"
}

# network_back <state>: the network there was when the state was kept.
network_back() {
  local keep="$1" want="$kept/.network-want" rel
  rm -rf "$want"
  if [ -d "$keep/network-pending" ]; then
    cp -a "$keep/network-pending" "$want"
    network_to "$want"
    return
  fi
  mkdir -p "$want/files/etc"
  : >"$want/remove"
  for rel in "${net_files[@]}"; do
    if grep -qxF "$rel" "$keep/created"; then
      echo "$rel" >>"$want/remove"
    elif [ -e "$keep/$rel" ]; then
      ( cd "$keep" && cp -a --parents "$rel" "$want/files/" )
    fi
  done
  cat "$keep/ifupdown" 2>/dev/null >"$want/ports" || true
  [ -e "$keep/handover" ] || : >"$want/last"
  if [ ! -e "$keep/hand" ] && ifupdown_has "$want/files"; then
    : >"$want/aside"
  fi
  network_to "$want"
}

# start_all <file naming the units>
start_all() {
  local list
  mapfile -t list <"$1"
  systemctl enable -q "${list[@]}"
  systemctl start "${list[@]}"
}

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
  return $failed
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

packages() {
  local package port names missing=()
  while read -r package; do
    dpkg-query -W -f='${Status}' "$package" 2>/dev/null | grep 'ok installed' >/dev/null || missing+=("$package")
  done <"$1"
  [ "${#missing[@]}" -gt 0 ] || return 0
  echo "== packages: ${missing[*]}"
  names="$(grep '^nameserver' /etc/resolv.conf 2>/dev/null || true)"
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends "${missing[@]}" >/dev/null
  # Started before the bus knew its user, it has no name there until it is
  # started again.
  case " ${missing[*]} " in
    *" systemd-resolved "*)
      systemctl restart systemd-resolved.service
      # A port ifupdown keeps until the next boot: its dhcpcd tells resolved of
      # its name servers only when the lease is renewed. Told now, as it would.
      for port in $(ifupdown_ports); do
        [ -z "$names" ] || resolvconf -a "$port" <<<"$names" || true
      done
      ;;
  esac
}

# What the fan's driver is built with on this box (mediabox-fan-driver): the
# headers of the kernel that runs, those that come with each later one, and
# make; the compiler comes with the headers. Not among the product's packages:
# without them the fan runs by the firmware's curve, and nothing else is less.
# Not where the kernel's own driver knows the chip (Linux 7.4).
fan_tools() {
  local package missing=()
  "$1/root$prefix/bin/mediabox-fan-driver" builds || return 0
  for package in "linux-headers-$(uname -r)" linux-headers-amd64 make; do
    dpkg-query -W -f='${Status}' "$package" 2>/dev/null | grep 'ok installed' >/dev/null || missing+=("$package")
  done
  [ "${#missing[@]}" -gt 0 ] || return 0
  echo "== for the fan's driver: ${missing[*]}"
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq || true
  for package in "${missing[@]}"; do
    apt-get install -y -qq --no-install-recommends "$package" >/dev/null ||
      echo "== $package was not installed; the fan may stay on the firmware's curve"
  done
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
  sed "s#  root/opt/rk3588-mediabox/#  $prefix.new/#; s#  root/etc/#  $kept/.etc/etc/#; s#  network/#  $kept/.network/#" "$kept/.sums" |
    sha256sum --quiet -c -
  sed -n 's#^[^ ]*  root/etc/#etc/#p' "$kept/.sums" >"$prefix.new/share/etc-files"
  printf '%s\n' "${units[@]}" >"$prefix.new/share/units"
}

# keep_state <dir>: what is installed now, but for the prefix itself.
keep_state() {
  local keep="$1" rel unit
  mkdir -p "$keep/etc"
  if [ -d "$prefix" ]; then echo yes; else echo no; fi >"$keep/previous"
  { cat "$prefix.new/share/etc-files"; printf '%s\n' "${net_files[@]}"
    cat "$prefix/share/etc-files" 2>/dev/null || true; } |
    LC_ALL=C sort -u >"$keep/files"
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
  ifupdown_ports >"$keep/ifupdown"
  if [ -e "/etc/systemd/system/$handover.service" ]; then : >"$keep/handover"; fi
  if [ -e /etc/netplan/60-mediabox-ethernet.yaml ]; then : >"$keep/hand"; fi
  # A change still waiting for its boot is part of the state.
  if [ -d "$pending" ]; then cp -a "$pending" "$keep/network-pending"; fi
  "$prefix.new/bin/mediabox-hdmi-level" keep "$keep/hdmi-level"
  sync
  : >"$keep/ready"
  sync
}

install_() {
  local stage="$1" keep rel unit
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
  netplan_reads "$stage" || exit 1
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

  systemctl mask -q "${masked[@]}"
  systemctl disable -q --now bluealsa-aplay.service 2>/dev/null || true
  reload_all
  network_forward
  systemctl enable -q bluealsa.service
  systemctl restart bluealsa.service
  # This box's television is the interface's (mediaboxd_rs::owner); only said
  # once, a choice made later in Settings stays.
  [ -e /var/lib/mediabox/display-owner ] || echo mediabox >/var/lib/mediabox/display-owner
  start_all "$prefix/share/units"
  echo "== installed $(cat "$prefix/BUILD-INFO"); before it: $keep"
  check
  echo "== fan: $(cat /run/mediabox-fan/driver 2>/dev/null || echo "no driver")"
  echo "== hdmi level: $(cat /run/mediabox-hdmi-level/status 2>/dev/null || echo "not known")"
  sync
  rm -f "$kept/in-progress"
  trap - EXIT HUP INT TERM PIPE
  rm -rf "$kept/.etc" "$kept/.network" "$kept/.sums"
  prune
}

# The install's EXIT trap. Whoever was listening may be gone: what is said
# goes to a file, and to them if they are there.
taken_back() {
  local status=$?
  trap - EXIT
  trap '' HUP INT TERM PIPE
  echo "the install failed ($status); taking it back" >&2 || true
  local went
  # Not in an `||` list: set -e would be off inside it.
  set +e
  ( set -e; go_back "$taking" ) >"$kept/taken-back.log" 2>&1
  went=$?
  cat "$kept/taken-back.log" >&2 || true
  [ "$went" = 0 ] || echo "it could not be taken back; run --rollback" >&2 || true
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
  network_back "$keep"
  if [ "$previous" = yes ]; then
    start_all "$keep/units"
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
  if [ "$previous" = yes ]; then check; fi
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

rollback() {
  local keep
  keep="$(under_way)"
  [ -n "$keep" ] || keep="$(states | tail -n 1)"
  [ -n "$keep" ] || { echo "nothing kept to go back to; nothing was changed" >&2; exit 1; }
  go_back "$keep"
}

intel_box || { echo "$(uname -n) is not an Intel box (x86_64, i915, no device tree); nothing was changed" >&2; exit 1; }
case "${1:-}" in
  install) : "${2:?install needs the stage}" ;;
  rollback) ;;
  *) echo "usage: on-box.sh install <stage> | rollback" >&2; exit 2 ;;
esac
mkdir -p "$kept"
exec 9>"$kept/.lock"
flock -n 9 || { echo "another install or rollback is running; nothing was changed" >&2; exit 1; }
rm -rf "$kept/.done"
case "$1" in
  install) install_ "$2" ;;
  rollback) rollback ;;
esac
