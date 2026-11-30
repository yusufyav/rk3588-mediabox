#!/usr/bin/env bash
#
# Build MediaBox YuTube: the application, its two native pieces and the
# runtime it runs on, as one tree for /opt/rk3588-mediabox/yutube.
#
#   bin/yutube-desktop            apps/yutube, GTK 4 + WebKitGTK 6.0
#   lib/navguard/                 WebKit web process extension: the player
#                                 page can never navigate itself away
#   runtime/usr/                  Debian trixie arm64 packages
#                                 (packaging/yutube/runtime-packages.txt and
#                                 everything they need), unpacked, not installed
#   runtime-board/usr/            what this board adds on top of Debian:
#     lib/aarch64-linux-gnu/      Mali g24p0 in its Wayland+GBM build
#     lib/.../gstreamer-1.0/      yutubemppdec: mppvideodec ! RGA3 scaling
#     bin/bwrap                   WebKit's sandbox with the VPU and RGA in it
#
# mediabox-yutube lays runtime-board over runtime over /usr for YuTube's own
# process tree (bwrap --overlay); the appliance's /usr, its Mali runtime and
# everything Kodi and the interface use stay as they are.
#
# Everything is built in the pinned image (scripts/build-container.sh) from
# pinned inputs: the Debian snapshot and Rust of packaging/build-image, the
# librga revision and the Mali build in packaging/yutube/pins.env, and
# apps/yutube/Cargo.lock.
#
# Output: build/yutube/mediabox-yutube-aarch64.tar.xz (+ .sha256), the tree
# rooted at /, and build/yutube/MANIFEST (every file, sha256).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=build-container.sh
source "$here/scripts/build-container.sh"
# shellcheck source=../packaging/yutube/pins.env
source "$here/packaging/yutube/pins.env"

out="$here/build/yutube"
prefix=/opt/rk3588-mediabox/yutube
stage="$out/root$prefix"
rm -rf "$out/root" "$out/debs"
mkdir -p "$out" "$stage"

triple=aarch64-unknown-linux-gnu
list="$(sed -e 's/#.*//' -e 's/[[:space:]]*$//' -e '/^$/d' "$here/packaging/yutube/runtime-packages.txt")"
packages="$(grep -v '^!' <<<"$list" | sed 's/$/:arm64/' | tr '\n' ' ')"
skip="$(grep '^!' <<<"$list" | sed 's/^!//' | tr '\n' ' ')"

mediabox_build_run -- "
  export CARGO_HOME=/cargo
  stage=/work/build/yutube/root$prefix

  echo '== yutube-desktop'
  CARGO_TARGET_DIR=/work/build/cargo-arm64/yutube \\
    cargo build --locked --release --features desktop --bin yutube-desktop \\
      --target $triple --manifest-path /work/apps/yutube/Cargo.toml
  install -D -m 0755 /work/build/cargo-arm64/yutube/$triple/release/yutube-desktop \$stage/bin/yutube-desktop

  echo '== navguard'
  install -d \$stage/lib/navguard
  aarch64-linux-gnu-gcc -O2 -Wall -Werror -shared -fPIC \\
    -o \$stage/lib/navguard/libyutube-navguard.so /work/apps/yutube/navguard/navguard.c \\
    \$(pkg-config --cflags webkitgtk-web-process-extension-6.0)

  echo '== egldev (Weston preload: dma-buf feedback and NV12 LINEAR on Mali)'
  install -d \$stage/lib/egldev
  aarch64-linux-gnu-gcc -O2 -Wall -Werror -shared -fPIC \\
    -o \$stage/lib/egldev/libyutube-egldev.so /work/apps/yutube/egldev/egldev.c
  aarch64-linux-gnu-gcc -O2 -Wall -Werror -shared -fPIC \\
    -o \$stage/lib/egldev/libyutube-noopaque.so /work/apps/yutube/egldev/noopaque.c

  echo '== yutubemppdec (RGA)'
  rga=/tmp/librga
  git init -q \$rga && git -C \$rga fetch -q --depth 1 $YUTUBE_RGA_REPO $YUTUBE_RGA_REV && git -C \$rga checkout -q FETCH_HEAD
  plugdir=/work/build/yutube/root$prefix/runtime-board/usr/lib/aarch64-linux-gnu/gstreamer-1.0
  install -d \$plugdir
  # librga is linked by name and found at run time in MediaBox's media runtime,
  # which the web process sandbox has read-only (apps/yutube/sandbox).
  aarch64-linux-gnu-gcc -O2 -Wall -shared -fPIC -o \$plugdir/libgstyutuberga.so \\
    /work/apps/yutube/gst/gstyutuberga.c /work/apps/yutube/gst/gstyutubeplane.c -I\$rga/include \\
    \$(pkg-config --cflags --libs gstreamer-1.0 gstreamer-base-1.0 gstreamer-video-1.0 gstreamer-allocators-1.0) \\
    -L\$rga/libs/Linux/gcc-aarch64 -lrga -Wl,-rpath,/opt/rk3588-mediabox/media-runtime/lib

  echo '== runtime packages (resolved as on an empty system)'
  apt=/tmp/apt
  mkdir -p \$apt/lists/partial \$apt/cache/archives/partial
  : > \$apt/status
  opts=\"-o Dir::State::Lists=\$apt/lists -o Dir::State::status=\$apt/status -o Dir::Cache=\$apt/cache -o Dir::Cache::archives=\$apt/cache/archives -o APT::Architecture=arm64 -o APT::Architectures=arm64 -o Debug::NoLocking=1 -o Acquire::Retries=5\"
  apt-get -qq \$opts update
  apt-get -qq \$opts -o APT::Install-Recommends=0 --download-only -y install $packages >/dev/null
  mkdir -p /work/build/yutube/debs
  cp \$apt/cache/archives/*.deb /work/build/yutube/debs/
  for d in /work/build/yutube/debs/*.deb; do
    case \" $skip \" in *\" \$(dpkg-deb -f \"\$d\" Package) \"*) continue ;; esac
    dpkg-deb -x \"\$d\" \$stage/runtime
  done
  ls /work/build/yutube/debs | LC_ALL=C sort > \$stage/runtime/PACKAGES
"

echo "== Mali g24p0 Wayland+GBM"
mali="$out/mali-wayland-gbm.so"
if [ ! -f "$mali" ] || [ "$(sha256sum < "$mali" | cut -c1-64)" != "$YUTUBE_MALI_SHA256" ]; then
  curl -fsSL --retry 3 -o "$mali.part" "$YUTUBE_MALI_URL"
  mv "$mali.part" "$mali"
fi
echo "$YUTUBE_MALI_SHA256  $mali" | sha256sum -c --quiet
board="$stage/runtime-board/usr"
libdir="$board/lib/aarch64-linux-gnu"
install -d "$libdir" "$board/bin" "$board/lib/yutube"
install -m 0755 "$mali" "$libdir/libmali.so.1"
for name in libEGL.so.1 libGLESv2.so.2 libgbm.so.1 libwayland-egl.so.1; do
  ln -sf libmali.so.1 "$libdir/$name"
done

echo "== the remote's OK key"
# The MediaBox remote sends KEY_OK (packaging/rc/mediabox-remote.toml). XKB
# names its keycode (<I360>) and binds no symbol to it, so a GTK application
# never sees it. In YuTube's own layer, and only there, it is Return: what
# activates the focused button or row. The appliance's XKB data is untouched.
xkb="$board/share/X11/xkb/symbols"
install -d "$xkb"
sed '/^xkb_symbols "evdev" {/a\    key <I360>   {      [ Return                ]       };' \
  "$stage/runtime/usr/share/X11/xkb/symbols/inet" > "$xkb/inet"
grep -q '<I360>.*Return' "$xkb/inet"

echo "== WebKit sandbox wrapper"
install -m 0755 "$stage/runtime/usr/bin/bwrap" "$board/lib/yutube/bwrap-real"
install -m 0755 "$here/apps/yutube/sandbox/bwrap-webkit" "$board/bin/bwrap"

# Only what runs: documentation, manuals and locales of the runtime packages
# are dropped, and nothing under etc/ of a package is ever read from here.
rm -rf "$stage/runtime/usr/share/doc" "$stage/runtime/usr/share/man" "$stage/runtime/usr/share/info" \
  "$stage/runtime/usr/share/lintian" "$stage/runtime/etc"
find "$stage/runtime/usr/share/locale" -mindepth 1 -maxdepth 1 -type d \
  ! -name tr ! -name en ! -name 'en_*' -exec rm -rf {} +

( cd "$out/root" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum ) > "$out/MANIFEST"
tar -C "$out/root" --sort=name --owner=0 --group=0 --numeric-owner --mtime=@1761955200 \
  -cJf "$out/mediabox-yutube-aarch64.tar.xz" .
( cd "$out" && sha256sum mediabox-yutube-aarch64.tar.xz > mediabox-yutube-aarch64.tar.xz.sha256 )
du -sh "$out/root" "$out/mediabox-yutube-aarch64.tar.xz"
cat "$out/mediabox-yutube-aarch64.tar.xz.sha256"
