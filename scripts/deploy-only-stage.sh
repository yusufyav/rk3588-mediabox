#!/usr/bin/env bash
#
# The stage scripts/deploy-only-install.sh installs from, made from built
# binaries: one per <name>=<path>, under its product name, with SHA256SUMS;
# the media worker with its unit in units/ and that directory's SHA256SUMS;
# and install.sh itself.
#
#   scripts/deploy-only-stage.sh <empty stage dir> <name>=<path> [...]
#
# Used by deploy-mediabox-v3.sh for --only and for the full deploy's media
# worker, and by tests/check-deploy-only.sh, so the stage a test installs from
# is made the way a deploy makes it. The stage and units/ are 0700.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
stage=${1:?usage: deploy-only-stage.sh <empty stage dir> <name>=<path> [...]}
shift
[ "$#" -gt 0 ] || { echo "deploy-only-stage.sh: nothing to stage" >&2; exit 2; }
[ -d "$stage" ] && [ ! -L "$stage" ] && [ -z "$(ls -A "$stage")" ] ||
  { echo "deploy-only-stage.sh: $stage is not an empty directory" >&2; exit 2; }
chmod 0700 "$stage"

names=()
for spec in "$@"; do
  name=${spec%%=*}
  path=${spec#*=}
  case "$name" in
    mediaboxd-rs | mediaboxctl | mediabox-dvb | mediabox-tv | mediabox-platform | \
      mediabox-display-observer | mediabox-media-worker) ;;
    *) echo "deploy-only-stage.sh: $name is not one of the product's binaries" >&2; exit 2 ;;
  esac
  case " ${names[*]} " in *" $name "*) echo "deploy-only-stage.sh: $name twice" >&2; exit 2 ;; esac
  [ -f "$path" ] || { echo "deploy-only-stage.sh: no built $name at $path" >&2; exit 2; }
  install -m 0755 "$path" "$stage/$name"
  names+=("$name")
  if [ "$name" = mediabox-media-worker ]; then
    # The unit is what says the worker is this binary.
    install -d -m 0700 "$stage/units"
    install -m 0644 "$here/packaging/systemd/mediabox-media-worker.service" "$stage/units/"
    (cd "$stage/units" && sha256sum mediabox-media-worker.service >SHA256SUMS)
  fi
done
(cd "$stage" && sha256sum "${names[@]}" >SHA256SUMS)
install -m 0644 "$here/scripts/deploy-only-install.sh" "$stage/install.sh"
