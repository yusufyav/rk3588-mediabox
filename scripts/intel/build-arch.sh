#!/usr/bin/env bash
#
# The product for an Intel box that runs Arch: what scripts/intel/build.sh
# builds in Debian's image, in Arch's, and the media libraries the product
# carries itself, so that an Arch update does not change them.
#
#   scripts/intel/build-arch.sh [step ...]    default: all, in this order
#   steps: image rust ui media player gstreamer live bluealsa libraries stage check
#   player-arch: mpv on Arch's own FFmpeg instead (a comparison, not shipped)
#
# Each run writes into $MEDIABOX_ARCH_BUILD; start from an empty one for a
# release.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=../build-container.sh
source "$here/scripts/build-container.sh"
# shellcheck source=../../packaging/intel/arch/pins.env
source "$here/packaging/intel/arch/pins.env"
out="${MEDIABOX_ARCH_BUILD:-$here/build/arch}"
src="${MEDIABOX_ARCH_SOURCES:-$out/src}"
engine="$(mediabox_build_engine)"
context="$here/packaging/intel/arch"
prefix=/opt/rk3588-mediabox
triple=x86_64-unknown-linux-gnu
MPV_VERSION="$(sed -n 's/^mpv_version=v//p' "$here/scripts/intel/build.sh")"
MPV_SHA256="$(sed -n 's/^mpv_sha256=//p' "$here/scripts/intel/build.sh")"
tag="$(cat "$context"/{pins.env,Containerfile,runtime-packages.txt} "$here/rust/rust-toolchain.toml" | sha256sum | cut -c1-16)"
mkdir -p "$out"/{cargo,root} "$src" "$MEDIABOX_CARGO_HOME"

image() {
  local target
  for target in build box; do
    "$engine" image inspect "localhost/mediabox-arch-$target:$tag" >/dev/null 2>&1 ||
      "$engine" build -q -t "localhost/mediabox-arch-$target:$tag" --target "$target" -f "$context/Containerfile" \
        --build-arg ARCH_IMAGE="$ARCH_IMAGE" --build-arg ARCH_SNAPSHOT="$ARCH_SNAPSHOT" \
        --build-arg RUSTUP_VERSION="$MEDIABOX_RUSTUP_VERSION" --build-arg RUSTUP_SHA256="$MEDIABOX_RUSTUP_SHA256" \
        --build-arg RUST_VERSION="$(mediabox_toolchain_value channel)" "$context"
  done
}

# run <bash>: in the image, as the caller; $out/root is the product's prefix.
run() {
  "$engine" run --rm --user "$(id -u):$(id -g)" -v "$here:/work:ro" -v "$out:/out" -v "$src:/src" \
    -v "$out/root:$prefix" -v "$MEDIABOX_CARGO_HOME:/cargo" -w /tmp \
    -e PREFIX="$prefix" -e MPV_VERSION="$MPV_VERSION" -e MPV_SHA256="$MPV_SHA256" -e TRIPLE="$triple" \
    -e ARCH_SNAPSHOT="$ARCH_SNAPSHOT" -e FFMPEG_VERSION="$FFMPEG_VERSION" -e FFMPEG_SHA256="$FFMPEG_SHA256" \
    -e LIBPLACEBO_VERSION="$LIBPLACEBO_VERSION" -e LIBPLACEBO_SHA256="$LIBPLACEBO_SHA256" \
    -e BLUEZ_ALSA_VERSION="$BLUEZ_ALSA_VERSION" -e BLUEZ_ALSA_SHA256="$BLUEZ_ALSA_SHA256" \
    "localhost/mediabox-arch-build:$tag" bash -euo pipefail -c "$helpers
$1"
}
# shellcheck disable=SC2016 # expanded in the container
helpers='
fetch() { # fetch <file> <sha256> <url>
  [ -e "/src/$1" ] || { curl -fsSL --retry 3 -o "/src/$1.part" "$3" && mv "/src/$1.part" "/src/$1"; }
  echo "$2  /src/$1" | sha256sum -c --quiet -
}
quiet() { # quiet <log> <command...>
  local log="/out/$1.log"; shift
  "$@" >"$log" 2>&1 || { tail -n 40 "$log"; return 1; }
}
media=$PREFIX/media-runtime
export PKG_CONFIG_PATH=$media/lib/pkgconfig
'

rust() {
  local crate
  for crate in mediabox-platform mediaboxd-rs mediaboxctl mediabox-media-worker mediabox-tv mediabox-dvb; do
    echo "== $crate"
    run "cd /work/rust/crates/$crate && CARGO_TARGET_DIR=/out/cargo/$crate cargo build -q --locked --release --target \$TRIPLE"
  done
}

ui() {
  "$engine" run --rm --user "$(id -u):$(id -g)" -v "$here:/work" -v "$out:/out" -v "$MEDIABOX_CARGO_HOME:/cargo" \
    -v "${MEDIABOX_WASM_BINDGEN:?}:/usr/local/bin/wasm-bindgen:ro" -e MEDIABOX_UI_DIST=/out/ui \
    "localhost/mediabox-arch-build:$tag" bash /work/scripts/build-mediabox-ui.sh
}

# FFmpeg and libplacebo of the product's own, for the player, for GStreamer's
# decoders and as the media worker's ffprobe and ffmpeg. What FFmpeg finds by
# itself is off: what it is linked with is named here.
media() {
  # shellcheck disable=SC2016
  run '
    fetch "ffmpeg-$FFMPEG_VERSION.tar.xz" "$FFMPEG_SHA256" "https://ffmpeg.org/releases/ffmpeg-$FFMPEG_VERSION.tar.xz"
    fetch "libplacebo-$LIBPLACEBO_VERSION.tar.gz" "$LIBPLACEBO_SHA256" "https://github.com/haasn/libplacebo/archive/refs/tags/v$LIBPLACEBO_VERSION.tar.gz"
    tar -xf "/src/libplacebo-$LIBPLACEBO_VERSION.tar.gz"
    quiet libplacebo-setup meson setup pl "libplacebo-$LIBPLACEBO_VERSION" --prefix=$media --libdir=lib --buildtype=release \
      -Dauto_features=disabled -Dvulkan=disabled -Dopengl=disabled -Dlcms=enabled -Ddemos=false
    quiet libplacebo ninja -C pl install
    patchelf --set-rpath $media/lib $media/lib/libplacebo.so.*
    tar -xf "/src/ffmpeg-$FFMPEG_VERSION.tar.xz" && cd "ffmpeg-$FFMPEG_VERSION"
    quiet ffmpeg-setup ./configure --prefix=$media --enable-rpath --enable-shared --disable-static --disable-doc \
      --disable-ffplay --disable-autodetect --enable-gpl --enable-version3 --enable-zlib --enable-bzlib --enable-lzma \
      --enable-iconv --enable-alsa --enable-libdrm --enable-vaapi --enable-gnutls --enable-libdav1d --enable-libxml2
    quiet ffmpeg make -j"$(nproc)"
    quiet ffmpeg-install make install
    $media/bin/ffprobe -version | head -1'
}

# player_on <name> <PKG_CONFIG_PATH>: mpv, on the FFmpeg found there. The last
# line of options: what Arch's ffmpeg brings into the image and Debian's did not.
player_on() {
  # shellcheck disable=SC2016
  run "name=$1 PKG_CONFIG_PATH=$2"'
    export PKG_CONFIG_PATH
    fetch "mpv-$MPV_VERSION.tar.gz" "$MPV_SHA256" "https://github.com/mpv-player/mpv/archive/refs/tags/v$MPV_VERSION.tar.gz"
    tar -xf "/src/mpv-$MPV_VERSION.tar.gz" && cd "mpv-$MPV_VERSION"
    cp /work/packaging/mpv/vo_mediabox.c video/out/
    for p in /work/packaging/mpv-patches/*.patch /work/packaging/intel/mpv-patches/*.patch; do
      patch -s -p1 --forward --no-backup-if-mismatch <"$p"
    done
    if [ -n "$PKG_CONFIG_PATH" ]; then export LDFLAGS="-Wl,-rpath,$media/lib"; fi
    quiet $name-setup meson setup build --prefix=$PREFIX/player -Dcplayer=true -Dlibmpv=false \
      -Ddrm=enabled -Dgbm=enabled -Degl-drm=enabled -Dvaapi=enabled -Dwayland=disabled -Dx11=disabled \
      -Dsdl2-audio=disabled -Dsdl2-video=disabled -Dalsa=enabled -Dpipewire=disabled \
      -Dlibarchive=enabled -Dlua=enabled -Dvulkan=disabled -Dshaderc=disabled \
      -Djack=disabled -Dpulse=disabled -Dsndio=disabled -Drubberband=disabled -Dx11-clipboard=disabled -Dvapoursynth=disabled
    quiet $name ninja -C build
    mkdir -p "/out/$name" && strip -o "/out/$name/mpv" build/mpv
    "/out/$name/mpv" --version
    "/out/$name/mpv" --vo=help | grep "^  mediabox "
    "/out/$name/mpv" --hwdec=help | grep vaapi'
}
player() {
  player_on player "$prefix/media-runtime/lib/pkgconfig"
  install -D -m 0755 "$out/player/mpv" "$out/root/player/bin/mpv"
}
player-arch() { player_on player-arch ""; }

gstreamer() {
  # shellcheck disable=SC2016
  run 'MEDIA=$media /work/scripts/intel/build-gstreamer.sh "image: Arch Linux $ARCH_SNAPSHOT; FFmpeg $FFMPEG_VERSION of the product"'
}

live() {
  # shellcheck disable=SC2016
  run 'gst=$PREFIX/gstreamer-1.26
    export PKG_CONFIG_PATH=$gst/lib/pkgconfig CARGO_TARGET_DIR=/out/cargo/mediabox-live
    export RUSTFLAGS="-C link-arg=-Wl,-rpath,$gst/lib"
    cd /work/rust/crates/mediabox-live && cargo build -q --locked --release --target $TRIPLE
    readelf -d $CARGO_TARGET_DIR/$TRIPLE/release/mediabox-live | grep RUNPATH'
}

# Not in Arch's repositories: a package of the product's own.
bluealsa() {
  # shellcheck disable=SC2016
  run 'mkdir -p /out/packages pkg && cp /work/packaging/intel/arch/PKGBUILD pkg/ && cd pkg
    SRCDEST=/src PKGDEST=/out/packages PACKAGER="rk3588-mediabox" quiet bluealsa makepkg -d
    ls /out/packages'
}

# What the player, FFmpeg and GStreamer are linked with goes along with them: a
# library of Arch's that gets another soname would leave the box without a
# player (in 2026: libbluray, libdisplay-info). Not what the display's, the
# decoder's and the sound's drivers have in the same process, those they open by
# name included: two versions of one library there would be worse, and what we
# link with of them keeps its soname.
libraries() {
  # shellcheck disable=SC2016
  run 'libs=/out/libraries
    rm -rf /out/libraries && mkdir $libs
    ours="$PREFIX/player/bin/mpv $(find $media/bin $media/lib $PREFIX/gstreamer-1.26 -type f \( -name "*.so*" -o -path "*/bin/*" -o -path "*/libexec/*" \)) /out/cargo/mediabox-live/$TRIPLE/release/mediabox-live"
    paths() { { ldd "$@" 2>/dev/null || true; } | sed -n "s/.*=> \(\/usr\/lib\/[^ ]*\) .*/\1/p" | sort -u; }
    cd /usr/lib
    paths libgbm.so.1 libEGL.so.1 libva.so.2 libva-drm.so.2 libasound.so.2 libdrm.so.2 dri/iHD_drv_video.so \
      libEGL_mesa.so.0 libgallium-*.so gbm/*.so alsa-lib/*.so pkcs11/p11-kit-trust.so \
      libgio-2.0.so.0 libdbus-1.so.3 libbluetooth.so.3 libp11-kit.so.0 libudev.so.1 libfontconfig.so.1 >/tmp/system
    printf "/usr/lib/%s\n" libgbm.so.1 libEGL.so.1 libva.so.2 libva-drm.so.2 libasound.so.2 libdrm.so.2 \
      libgio-2.0.so.0 libp11-kit.so.0 libfontconfig.so.1 >>/tmp/system
    for path in $(paths $ours | grep -vxFf /tmp/system); do
      install -m 0755 "$path" "$libs/"
      patchelf --set-rpath "\$ORIGIN" "$libs/${path##*/}"
    done
    paths $ours | grep -xFf /tmp/system | sed "s#.*/##" >/out/libraries.arch
    echo "with the product:" $(ls $libs)
    echo "of Arch:" $(cat /out/libraries.arch)'
}

# The Debian stage's layout, with what is Arch's own in place of Debian's.
stage() {
  local stage="$out/stage" opt
  opt="$stage/root$prefix"
  install -D -m 0755 "$out/player/mpv" "$out/player/mpv.bin"
  echo "arch=$ARCH_SNAPSHOT ffmpeg=$FFMPEG_VERSION libplacebo=$LIBPLACEBO_VERSION" >"$out/BUILD-INFO"
  MEDIABOX_KODI_LIB=/usr/lib/kodi MEDIABOX_INTEL_BUILD="$out" "$here/scripts/intel/build.sh" --stage
  mkdir -p "$opt"/media-runtime/{bin,lib}
  cp -P "$out"/root/media-runtime/bin/{ffmpeg,ffprobe} "$opt/media-runtime/bin/"
  cp -P "$out"/root/media-runtime/lib/lib*.so.* "$opt/media-runtime/lib/"
  find "$opt/media-runtime" -type f \( -name '*.so*' -o -path '*/bin/*' -o -path '*/libexec/*' \) -exec strip --strip-unneeded {} +
  cp "$out"/libraries/* "$opt/media-runtime/lib/"
  # GRUB's menu is not looked into where there is none.
  sed -i '/^# menu_loses <menu>/,/^}$/d' "$opt/bin/mediabox-hdmi-level"
  patch -s "$opt/bin/mediabox-hdmi-level" "$context/mediabox-hdmi-level.patch"
  install -D -m 0644 "$context/60-mediabox-hdmi.conf" "$stage/root/etc/mkinitcpio.conf.d/60-mediabox-hdmi.conf"
  install -D -m 0644 "$context/tmpfiles.conf" "$stage/root/etc/tmpfiles.d/mediabox.conf"
  local units="$stage/root/etc/systemd/system"
  install -D -m 0644 "$context/20-media-runtime.conf" "$units/mediabox-media-worker.service.d/20-media-runtime.conf"
  install -m 0644 "$context/30-run.conf" "$units/mediaboxd-rs.service.d/"
  install -m 0644 "$context/40-connector.conf" "$units/mediabox-tv-ui.service.d/"
  # The network is the image's.
  rm -r "$stage/network/etc"
  { sed -n 1p "$here/scripts/intel/on-box.sh"; cat "$here"/scripts/intel/on-box{-arch,}.sh; } >"$stage/on-box.sh"
  install -m 0644 "$context/runtime-packages.txt" "$stage/"
  install -D -m 0644 -t "$stage/packages" "$out"/packages/*.pkg.tar.zst
  ( cd "$stage" && find root network packages \( -type f -o -type l \) -print0 | LC_ALL=C sort -z | xargs -0 sha256sum >SHA256SUMS )
  echo "$stage: $(wc -l <"$stage/SHA256SUMS") files, $(du -sh "$stage" | cut -f1)"
}

# In the image of a box, where nothing of the build is: every program's and
# library's libraries are found, none is asked of a newer CPU, and each says
# its version.
check() {
  # shellcheck disable=SC2016
  "$engine" run --rm -v "$out/stage:/stage:ro" -v "$out/stage/root$prefix:$prefix:ro" \
    -v "$out/libraries.arch:/libraries.arch:ro" "localhost/mediabox-arch-box:$tag" bash -uo pipefail -c '
    pacman -U --noconfirm --noprogressbar /stage/packages/*.pkg.tar.zst >/dev/null || exit 1
    cd /opt/rk3588-mediabox; bad=0; n=0
    while IFS= read -r -d "" file; do
      [ "$(head -c 4 "$file" | tail -c 3)" = ELF ] || continue
      n=$((n + 1))
      if ldd "$file" 2>&1 | grep -E "not found|undefined"; then echo "  ^ $file"; bad=1; fi
      case "$file" in ./bin/mediabox-live) ;; ./bin/* | /usr/*) continue ;; esac
      # Nothing of Arch but the libraries that keep their names.
      if ldd "$file" | sed -n "s/.*=> \(\/usr\/lib\/[^ ]*\) .*/\1/p" | sed "s#.*/##" | grep -vxFf /libraries.arch; then echo "  ^ $file: Arch"; bad=1; fi
    done < <(find . -type f -print0; find /usr/bin/bluealsa* /usr/lib/alsa-lib/*bluealsa* -type f -print0)
    echo "$n ELF, eksik/karışık: $bad"
    player/bin/mpv --version | head -n 4
    media-runtime/bin/ffprobe -version | head -n 1
    media-runtime/bin/ffmpeg -version | head -n 1
    GST_PLUGIN_SYSTEM_PATH_1_0=$PWD/gstreamer-1.26/lib/gstreamer-1.0 GST_REGISTRY_1_0=/tmp/r gstreamer-1.26/bin/gst-inspect-1.0 | tail -n 22
    bluealsa --version; bluealsa-cli --version
    for b in bin/mediabox-platform bin/mediabox-display-observer bin/mediaboxd-rs bin/mediaboxctl bin/mediabox-media-worker bin/mediabox-tv bin/mediabox-live bin/mediabox-dvb; do
      echo "-- $b: $(timeout 5 $b --version 2>&1 </dev/null | head -n 2 | tr "\n" " ") (kod $?)"
    done
    for u in /stage/root/etc/systemd/system/*.service; do cp "$u" /etc/systemd/system/; done
    cp -r /stage/root/etc/systemd/system/*.d /etc/systemd/system/
    systemd-analyze verify /stage/root/etc/systemd/system/*.service 2>&1 | sort -u | head -n 20
    exit $bad'
}

all="image rust ui media player gstreamer live bluealsa libraries stage check"
steps=("$@")
[ $# -gt 0 ] || read -r -a steps <<<"$all"
for step in "${steps[@]}"; do
  case " $all player-arch " in *" $step "*) ;; *) echo "unknown step: $step" >&2; exit 2 ;; esac
  echo "=== $step"
  "$step"
done
