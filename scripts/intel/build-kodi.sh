#!/usr/bin/env bash
#
# Debian 13's Kodi for amd64 with the GLES renderer in place of the GL one,
# which never signals HDR. Debian's own source; the render system in
# debian/rules and the version are all that differ.
#
#   scripts/intel/build-kodi.sh [<directory>]    default: build/intel/kodi
#
# Leaves the packages an install needs there, with their SHA256SUMS. Needs
# about 15 GB beside it while it works.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=../build-container.sh
source "$here/scripts/build-container.sh"
out="${1:-${MEDIABOX_INTEL_BUILD:-$here/build/intel}/kodi}"
version=21.2+dfsg-4
mkdir -p "$out"
src="$(mktemp -d "$out/src.XXXXXX")"
trap 'rm -rf "$src"' EXIT
"$(mediabox_build_engine)" run --rm -v "$src:/src" -w /src -e OWNER="$(id -u):$(id -g)" -e VERSION="$version" \
  "$MEDIABOX_BUILD_BASE_IMAGE" bash -euc '
  trap "chown -R $OWNER /src" EXIT
  export DEBIAN_FRONTEND=noninteractive
  sed "s/^Types: deb$/Types: deb-src/" /etc/apt/sources.list.d/debian.sources >/etc/apt/sources.list.d/src.sources
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends dpkg-dev fakeroot >/dev/null
  apt-get source -qq "kodi=2:$VERSION"
  cd "kodi-${VERSION%-*}"
  sed -i "s/^ifneq (,\$(filter armel armhf arm64,\$(DEB_HOST_ARCH)))$/ifneq (,\$(filter amd64 armel armhf arm64,\$(DEB_HOST_ARCH)))/" debian/rules
  grep -A1 "filter amd64 armel armhf arm64" debian/rules | grep -q "APP_RENDER_SYSTEM=gles"
  { printf "%s\n" "kodi (2:$VERSION+mediabox1) trixie; urgency=medium" "" \
      "  * amd64: GLES render system, whose renderer signals HDR." "" \
      " -- MediaBox <mediabox@localhost>  Sun, 27 Dec 2026 12:00:00 +0000" ""
    cat debian/changelog; } >../changelog && mv ../changelog debian/changelog
  apt-get build-dep -y -qq ./ >/dev/null
  DEB_BUILD_OPTIONS="nocheck parallel=$(nproc)" dpkg-buildpackage -b -us -uc' >"$out/build.log" 2>&1 || {
  tail -n 20 "$out/build.log" >&2; exit 1; }
rm -f "$out"/*.deb "$out/SHA256SUMS"
for package in kodi kodi-bin kodi-data; do cp "$src/${package}_$version+mediabox1_"*.deb "$out/"; done
( cd "$out" && sha256sum ./*.deb >SHA256SUMS )
