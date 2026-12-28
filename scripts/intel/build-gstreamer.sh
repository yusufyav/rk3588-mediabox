#!/usr/bin/env bash
#
# The GStreamer an RK3588 box has (scripts/build-gstreamer-runtime.sh: its
# version, sums and patches), with VA-API's elements in place of Rockchip's.
# Run in the build image of either distribution, by build.sh and build-arch.sh;
# mediabox-live is held to these very libraries by their build-ids
# (src/gst_abi.rs): the distribution's own cannot be used.
#
#   build-gstreamer.sh <what it is built in, for BUILD-INFO>
#
#   /work the tree, /src the archives, /out the logs; MEDIA: the prefix of a
#   FFmpeg of the product's own, empty for the distribution's
set -euo pipefail

gst=/opt/rk3588-mediabox/gstreamer-1.26
recipe=/work/scripts/build-gstreamer-runtime.sh
version="$(sed -n 's/^GST_VERSION="\(.*\)"/\1/p' "$recipe")"
export PKG_CONFIG_PATH="$gst/lib/pkgconfig${MEDIA:+:$MEDIA/lib/pkgconfig}"
export LDFLAGS="-Wl,-rpath,$gst/lib${MEDIA:+:$MEDIA/lib}"
off="-Dauto_features=disabled -Dtests=disabled -Dexamples=disabled -Dnls=disabled"

quiet() { # quiet <log> <command...>
  local log="/out/$1.log"; shift
  "$@" >"$log" 2>&1 || { tail -n 40 "$log"; return 1; }
}

cd "$(mktemp -d)"
while read -r m sum <&3; do
  file="$m-$version.tar.xz"
  [ -e "/src/$file" ] || {
    curl -fsSL --retry 3 -o "/src/$file.part" "https://gstreamer.freedesktop.org/src/$m/$file"
    mv "/src/$file.part" "/src/$file"
  }
  echo "$sum  /src/$file" | sha256sum -c --quiet -
  tar -xf "/src/$file"
  for p in /work/patches/gstreamer/"$m"/*.patch; do
    if [ -e "$p" ]; then patch -d "$m-$version" -p1 --forward --quiet <"$p"; fi
  done
  case $m in
    gstreamer) o="$off -Dtools=enabled -Dintrospection=disabled -Dregistry=true -Dgst_parse=true -Dcheck=enabled" ;;
    gst-plugins-base) o="$off -Dtools=enabled -Dintrospection=disabled -Dorc=enabled -Dapp=enabled -Daudioconvert=enabled -Daudioresample=enabled -Dvolume=enabled -Dtypefind=enabled -Dalsa=enabled -Dpbtypes=enabled" ;;
    gst-plugins-good) o="$off -Dorc=enabled -Daudioparsers=enabled -Dmpg123=enabled" ;;
    gst-plugins-bad) o="$off -Dtools=disabled -Dintrospection=disabled -Dorc=enabled -Dmpegtsdemux=enabled -Dvideoparsers=enabled -Dva=enabled" ;;
    gst-libav) o="-Dtests=disabled" ;;
  esac
  # shellcheck disable=SC2086 # options, a word each
  quiet "$m-setup" meson setup "b-$m" "$m-$version" --prefix=$gst --libdir=lib --buildtype=release -Ddoc=disabled \
    -Dpackage-origin=rk3588-mediabox -Dpackage-name="MediaBox-GStreamer-$version" $o
  quiet "$m" ninja -C "b-$m" install
  echo "built $m"
done 3< <(sed -n 's/^  \[\([^]]*\)\]=\([0-9a-f]\{64\}\)$/\1 \2/p' "$recipe")
{ echo "GStreamer $version for x86_64, prefix $gst"
  echo "$1"
  find "$gst/lib/gstreamer-1.0" -name '*.so' -printf '  %f\n' | sort; } >"$gst/BUILD-INFO"
cat "$gst/BUILD-INFO"
