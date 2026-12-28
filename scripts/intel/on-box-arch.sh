# shellcheck shell=bash
# The Arch part of scripts/intel/on-box.sh, which says what is in here.
#
# The box is an ordinary Arch: pacman and mkinitcpio write what it boots, and
# its network is the image's. The product changes neither, but for having
# netplan's files read at boot, and writes nothing to the firmware.
# shellcheck disable=SC2034,SC2154 # net_files and pending are on-box.sh's, $prefix is from there

net_files=()
pending=

# Nor while the files the kernels boot from (UKIs, as mkinitcpio's presets name
# them) are not to be seen: an install and a rollback write them anew.
box_known() {
  local uki
  [ -e /etc/arch-release ] || return 1
  while read -r uki; do
    [ -s "$uki" ] || { echo "$uki is not there; is the EFI partition mounted? nothing was changed" >&2; exit 1; }
  done < <(sed -nE "s/^[a-z]+_uki=[\"']?([^\"' ]+).*/\1/p" /etc/mkinitcpio.d/*.preset)
}

net_file() { return 1; }

# The daemon reads and writes netplan's files, and looks for a radio by its own
# name (wl...). A box without a radio has nothing to ask; a radio nobody has
# given a network yet is the television's to give one. One that something else
# has would be reached for by two.
network_known() {
  local radio name holder
  for radio in /sys/class/net/*/phy80211; do
    [ -e "$radio" ] || continue
    name="${radio%/phy80211}"
    name="${name##*/}"
    if [[ "$name" != wl* ]]; then
      echo "the Wi-Fi is called $name and the product looks for wl...; nothing was changed" >&2
      return 1
    fi
    if [ -s "/run/netplan/wpa-$name.conf" ]; then continue; fi
    holder="$(radio_holder "$name")"
    if [ -z "$holder" ]; then continue; fi
    echo "the Wi-Fi ($name) is not netplan's (/etc/netplan), which the product needs, but has $holder; nothing was changed" >&2
    return 1
  done
}

# radio_holder <name>: what has a radio netplan has not, if anything does.
radio_holder() {
  local unit
  for unit in NetworkManager iwd connman "wpa_supplicant@$1" "wpa_supplicant-nl80211@$1" "netctl-auto@$1"; do
    if systemctl is-active -q "$unit.service" 2>/dev/null || systemctl is-enabled -q "$unit.service" 2>/dev/null; then
      echo "$unit.service"
      return
    fi
  done
  # On a network, whoever put it there.
  if [ "$(cat "/sys/class/net/$1/operstate" 2>/dev/null)" = up ]; then echo "a connection of something else's"; fi
}

network_reads() { :; }
# From netplan 1.2 on this service writes what networkd is to read, and Arch
# does not enable it. The supplicant's unit pulls it in; on a box with no Wi-Fi
# network nothing does, and an address given to a port on the television was
# gone after a restart (measured, 1.2.3).
network_keep() {
  # "enabled-runtime" is until the next boot, and is-enabled takes it for on.
  [ "$(systemctl is-enabled netplan-configure.service 2>/dev/null)" = enabled ] || : >"$1/netplan-configure-off"
}
network_forward() { systemctl enable -q netplan-configure.service; }
network_back() {
  if [ -e "$1/netplan-configure-off" ]; then systemctl disable -q netplan-configure.service; fi
}

# packages <list>: the box is brought up to date and has them in one
# transaction, the stage's own beside Arch's, or stays as it is.
packages() {
  local stage="${1%/*}" list file repo base status=0 conflict=()
  ( cd "$stage" && sha256sum --quiet -c SHA256SUMS ) || { echo "the stage is not whole; nothing was changed" >&2; exit 1; }
  mapfile -t list <"$1"
  # As on Debian; the kernels CachyOS and Arch have from 7.4 on know the chip.
  if "$stage/root$prefix/bin/mediabox-fan-driver" builds && base="$(cat "/usr/lib/modules/$(uname -r)/pkgbase" 2>/dev/null)"; then
    list+=("$base-headers" make gcc)
  fi
  # Where pacman's own user can read it.
  repo="$(mktemp -d /var/tmp/mediabox-packages.XXXXXX)"
  chmod 0755 "$repo"
  for file in "$stage"/packages/*.pkg.tar.zst; do
    cp "$file" "$repo/"
    rm -f "/var/cache/pacman/pkg/${file##*/}"
    list+=("mediabox/$(pacman -Qqp "$file")")
  done
  repo-add -q "$repo/mediabox.db.tar.gz" "$repo"/*.pkg.tar.zst >/dev/null
  printf '[options]\nInclude = /etc/pacman.conf\n[mediabox]\nSigLevel = Optional TrustAll\nServer = file://%s\n' "$repo" >"$repo/pacman.conf"
  # `kodi`, drawn with desktop GL, sends no HDR; `kodi-gles` takes its place. The
  # one question is answered yes (4: a conflict), which --noconfirm says no to.
  [ "$(pacman -Qq kodi 2>/dev/null)" != kodi ] || conflict=(--ask 4)
  echo "== packages, with the system's own update (pacman -Syu)"
  pacman --config "$repo/pacman.conf" -Syu --needed --noconfirm --noprogressbar "${conflict[@]}" "${list[@]}" >/dev/null || status=$?
  rm -rf "$repo"
  rm -f /var/lib/pacman/sync/mediabox.db
  [ "$status" = 0 ] || { echo "the packages could not be installed; the product was not changed" >&2; exit 1; }
  [ -d "/usr/lib/modules/$(uname -r)" ] || echo "== the update brought a new kernel; restart the box after this"
}

fan_tools() { :; }

system_forward() {
  systemd-tmpfiles --create mediabox.conf
  # mediabox-hdmi-level writes the boot files once in any case, as it starts.
  : >/var/lib/mediabox-install/boot-files-stale
  systemctl enable -q --now bluetooth.service
}
system_back() { :; }
