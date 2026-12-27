#!/usr/bin/env bash
#
# Put the product on an Intel box, or take the last install back.
#
#   export MEDIABOX_HOST=<the box's address>
#   scripts/intel/install.sh              build, stage, install
#   scripts/intel/install.sh --stage      install what is already built
#   scripts/intel/install.sh --rollback   back to what was there before the
#                                         last install (again: one further)
#
# The box is asked first whether it is one of these: an i915 display and no
# device tree. An RK3588 is refused before anything is copied to it; its own
# installers are scripts/deploy-mediabox-v3.sh and scripts/install/.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=../env.sh
source "$here/scripts/env.sh"
stage="${MEDIABOX_INTEL_BUILD:-$here/build/intel}/stage"

mediabox_ssh 'test "$(uname -m)" = x86_64 && test ! -e /proc/device-tree &&
  grep -qsx DRIVER=i915 /sys/class/drm/card*/device/uevent' || {
  echo "$MEDIABOX_HOST is not an Intel box (x86_64, i915, no device tree); nothing was changed" >&2
  exit 1
}

case "${1:-}" in
  --rollback) mediabox_ssh 'bash -s rollback' <"$here/scripts/intel/on-box.sh"; exit ;;
  "") "$here/scripts/intel/build.sh" ;;
  --stage) "$here/scripts/intel/build.sh" --stage ;;
  *) echo "usage: install.sh [--stage | --rollback]" >&2; exit 2 ;;
esac

remote="$(mediabox_ssh 'mktemp -d /var/tmp/mediabox-intel.XXXXXX')"
trap 'mediabox_ssh "rm -rf $remote"' EXIT
tar -C "$stage" --owner=0 --group=0 -czf - . | mediabox_ssh "tar -C $remote -xzf -"
# From here the stage is the box's to remove, when it is done with it: the
# install goes on there if this end is cut off.
trap - EXIT
mediabox_ssh "bash $remote/on-box.sh install $remote; status=\$?; rm -rf $remote; exit \$status"
