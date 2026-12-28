#!/usr/bin/env bash
#
# Put the product on an Intel box, or take the last install back.
#
#   export MEDIABOX_HOST=<the box's address>
#   scripts/intel/install.sh              build, stage, install
#   scripts/intel/install.sh --stage      install what is already built
#   scripts/intel/install.sh --rollback   back to what was there before the
#                                         last install (again: one further)
#   scripts/intel/install.sh --receiver   the satellite receiver's files only;
#                                         nothing else, and nothing to go back
#
# The satellite receiver (Kanky Link-4K) needs two files that are its owner's
# and in no package (docs/platform/dvb.md):
#
#   export MEDIABOX_DVB_FIRMWARE=<a directory with libdvb_usb_phy.so and
#                                 dvb-usb-it9303-01.fw>
#
# puts them on the box, checked here and there. Without it the install goes on
# and says whether the box has them; they are not touched by a later one.
#
# The box is asked first whether it is one of these: an i915 display and no
# device tree. An RK3588 is refused before anything is copied to it; its own
# installers are scripts/deploy-mediabox-v3.sh and scripts/install/. What is
# built and how it is installed go by the box's distribution: Debian, or Arch.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=../env.sh
source "$here/scripts/env.sh"

mediabox_ssh 'test "$(uname -m)" = x86_64 && test ! -e /proc/device-tree &&
  grep -qsx DRIVER=i915 /sys/class/drm/card*/device/uevent' || {
  echo "$MEDIABOX_HOST is not an Intel box (x86_64, i915, no device tree); nothing was changed" >&2
  exit 1
}

if mediabox_ssh 'test -e /etc/arch-release'; then
  part=arch
  stage="${MEDIABOX_ARCH_BUILD:-$here/build/arch}/stage"
  build=("$here/scripts/intel/build-arch.sh")
  restage=("${build[@]}" stage)
else
  part=debian
  stage="${MEDIABOX_INTEL_BUILD:-$here/build/intel}/stage"
  build=("$here/scripts/intel/build.sh")
  restage=("${build[@]}" --stage)
fi

# The receiver's two files, sent once they are known to be those: the library
# by what is read from it (mediabox-dvb), the other by its own sum.
dvb="${MEDIABOX_DVB_FIRMWARE:-}"
receiver_known() {
  [ -s "$dvb/dvb-usb-it9303-01.fw" ] &&
    "$stage/root/opt/rk3588-mediabox/bin/mediabox-dvb" firmware-check --firmware-dir "$dvb" >/dev/null &&
    echo "5213a5a38872661277a2cc1b2dfdfe88faf06f41205f460f3b51857f0568b484  $dvb/dvb-usb-it9303-01.fw" | sha256sum --quiet -c - || {
    echo "$dvb does not hold the receiver's two files as they are known; nothing was changed" >&2; exit 1; }
}
# Sent into the box's memory, not its disk: gone with the power, whatever
# becomes of this. $receiver is where.
receiver=
receiver_send() {
  receiver="$(mediabox_ssh 'mktemp -d /run/mediabox-receiver.XXXXXX')"
  tar -C "$dvb" -h --owner=0 --group=0 --mode=0600 -cf - libdvb_usb_phy.so dvb-usb-it9303-01.fw |
    mediabox_ssh "tar -C $receiver -xf -"
}

case "${1:-}" in
  --receiver)
    : "${dvb:?--receiver needs MEDIABOX_DVB_FIRMWARE}"
    receiver_known
    remote="$(mediabox_ssh 'mktemp -d /var/tmp/mediabox-intel.XXXXXX')"
    trap 'mediabox_ssh "rm -rf $remote $receiver"' EXIT
    receiver_send
    mediabox_ssh "cat >$remote/on-box.sh" <"$stage/on-box.sh"
    mediabox_ssh "bash $remote/on-box.sh receiver $receiver"
    exit ;;
  --rollback) cat "$here/scripts/intel/on-box-$part.sh" "$here/scripts/intel/on-box.sh" | mediabox_ssh 'bash -s rollback'; exit ;;
  "") "${build[@]}" ;;
  --stage) "${restage[@]}" ;;
  *) echo "usage: install.sh [--stage | --receiver | --rollback]" >&2; exit 2 ;;
esac

[ -z "$dvb" ] || receiver_known

remote="$(mediabox_ssh 'mktemp -d /var/tmp/mediabox-intel.XXXXXX')"
trap 'mediabox_ssh "rm -rf $remote $receiver"' EXIT
tar -C "$stage" --owner=0 --group=0 -czf - . | mediabox_ssh "tar -C $remote -xzf -"
# Beside the stage and not of it: the box takes them over once it holds its lock.
[ -z "$dvb" ] || receiver_send
# From here the stage is the box's to remove, when it is done with it: the
# install goes on there if this end is cut off.
trap - EXIT
mediabox_ssh "bash $remote/on-box.sh install $remote $receiver; status=\$?; rm -rf $remote; exit \$status"
