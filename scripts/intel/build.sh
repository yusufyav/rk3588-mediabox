#!/usr/bin/env bash
#
# Build the product for an Intel (x86_64) box and lay it out as it is
# installed. Nothing here is used by, or changes, an RK3588 build.
#
#   scripts/intel/build.sh            build, then stage into build/intel/stage
#   scripts/intel/build.sh --stage    stage what is already built
#
# The stage is a root file system of its own (opt/, etc/) with a manifest;
# scripts/intel/install.sh puts it on the box.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=../build-container.sh
source "$here/scripts/build-container.sh"
out="${MEDIABOX_INTEL_BUILD:-$here/build/intel}"
stage="$out/stage"
triple=x86_64-unknown-linux-gnu
# The mpv an RK3588 box plays with (scripts/build-mediabox-player.sh).
mpv_version=v0.41.0
mpv_sha256=ee21092a5ee427353392360929dc64645c54479aefdb5babc5cfbb5fad626209
# crate directory -> the binaries taken from it
crates=(mediabox-platform mediaboxd-rs mediaboxctl mediabox-media-worker mediabox-tv)
binaries=(mediabox-platform/mediabox-platform mediabox-platform/mediabox-display-observer
  mediaboxd-rs/mediaboxd-rs mediaboxctl/mediaboxctl
  mediabox-media-worker/mediabox-media-worker mediabox-tv/mediabox-tv)

# The tree as it is now: its commit and a digest of everything not in it.
source_state() {
  printf 'commit=%s uncommitted_files=%s source=%s\n' "$(git -C "$here" rev-parse HEAD)" \
    "$(git -C "$here" status --porcelain | wc -l)" \
    "$(cd "$here" && { git diff --binary HEAD; git ls-files -z -o --exclude-standard | LC_ALL=C sort -z | xargs -0r sha256sum; } |
      sha256sum | cut -c1-16)"
}

if [ "${1:-}" != --stage ]; then
  mkdir -p "$out"
  # Until the whole build is made, what is there is of no one tree.
  rm -f "$out/BUILD-INFO"
  built="$(source_state)"
  engine="$(mediabox_build_engine)"
  mediabox_build_image
  tag="$(cat "$here/packaging/intel/Containerfile" <(echo "$MEDIABOX_BUILD_IMAGE") | sha256sum | cut -c1-16)"
  for target in rust player; do
    "$engine" image inspect "localhost/mediabox-intel-$target:$tag" >/dev/null 2>&1 && continue
    echo "== build image mediabox-intel-$target:$tag"
    "$engine" build -q -t "localhost/mediabox-intel-$target:$tag" --target "$target" \
      --build-arg BASE_IMAGE="$MEDIABOX_BUILD_IMAGE" --build-arg DEBIAN_IMAGE="$MEDIABOX_BUILD_BASE_IMAGE" \
      -f "$here/packaging/intel/Containerfile" "$here/packaging/intel" >/dev/null
  done
  mkdir -p "$out/cargo" "$MEDIABOX_CARGO_HOME"
  for crate in "${crates[@]}"; do
    echo "== $crate ($triple)"
    "$engine" run --rm --user "$(id -u):$(id -g)" \
      -v "$here:/work" -v "$out/cargo:/out" -v "$MEDIABOX_CARGO_HOME:/cargo" \
      -e CARGO_TARGET_DIR="/out/$crate" -w "/work/rust/crates/$crate" "localhost/mediabox-intel-rust:$tag" \
      cargo build -q --locked --release --target "$triple"
  done
  echo "== player (mpv $mpv_version)"
  rm -rf "$out/player"
  mkdir -p "$out/player"
  "$engine" run --rm --user "$(id -u):$(id -g)" -e HOME=/out -e MPV="$mpv_version" -e SUM="$mpv_sha256" \
    -v "$here/packaging:/packaging:ro" -v "$out/player:/out" -w /out "localhost/mediabox-intel-player:$tag" \
    bash -euo pipefail -c '
      curl -fsSL -o mpv.tar.gz "https://github.com/mpv-player/mpv/archive/refs/tags/$MPV.tar.gz"
      echo "$SUM  mpv.tar.gz" | sha256sum -c --quiet
      mkdir mpv && tar -C mpv --strip-components=1 -xzf mpv.tar.gz && cd mpv
      cp /packaging/mpv/vo_mediabox.c video/out/
      for p in /packaging/mpv-patches/*.patch /packaging/intel/mpv-patches/*.patch; do
        patch -s -p1 --forward --no-backup-if-mismatch <"$p"
      done
      meson setup build --prefix=/opt/rk3588-mediabox/player -Dcplayer=true -Dlibmpv=false \
        -Ddrm=enabled -Dgbm=enabled -Degl-drm=enabled -Dvaapi=enabled -Dwayland=disabled -Dx11=disabled \
        -Dsdl2-audio=disabled -Dsdl2-video=disabled -Dalsa=enabled -Dpipewire=disabled \
        -Dlibarchive=enabled -Dlua=enabled -Dvulkan=disabled -Dshaderc=disabled >meson.log
      ninja -C build --quiet
      strip -o /out/mpv.bin build/mpv
      /out/mpv.bin --vo=help | grep "^  mediabox " >/dev/null
      /out/mpv.bin --hwdec=help | grep vaapi >/dev/null'
  echo "== web interface"
  MEDIABOX_UI_DIST="$out/ui" "$here/scripts/build-mediabox-ui.sh" >/dev/null
  echo "$built" >"$out/BUILD-INFO"
fi
[ -s "$out/BUILD-INFO" ] || { echo "nothing whole is built in $out; run without --stage" >&2; exit 1; }

echo "== stage"
rm -rf "$stage"
opt="$stage/root/opt/rk3588-mediabox"
etc="$stage/root/etc"
mkdir -p "$opt"/{bin,ui,assets,share/alsa,player/share} "$etc"
for entry in "${binaries[@]}"; do
  install -m 0755 "$out/cargo/${entry%/*}/$triple/release/${entry#*/}" "$opt/bin/"
done
install -D -m 0755 "$out/player/mpv.bin" "$opt/player/bin/mpv"
install -m 0644 "$out"/ui/* "$opt/ui/"
for script in bt-agent console-off display-changed display-guard display-recover \
  handback hdmi-prepare player tv-drive ui-reap wireless-up; do
  install -m 0755 "$here/packaging/mediabox-$script" "$opt/bin/mediabox-$script"
done
# The launcher is the RK3588's, with this machine's decoders in it.
patch -s "$opt/bin/mediabox-player" "$here/packaging/intel/mediabox-player.patch"
patch -s "$opt/bin/mediabox-hdmi-prepare" "$here/packaging/intel/mediabox-hdmi-prepare.patch"
# The driver of the fan's chip, as source: it is built on the box, for its kernel.
install -m 0755 "$here/packaging/intel/mediabox-fan-driver" "$opt/bin/"
install -D -m 0644 -t "$opt/share/it87" "$here"/packaging/intel/it87/*
install -m 0755 "$here/packaging/intel/mediabox-hdmi-level" "$opt/bin/"
install -m 0644 "$here/packaging/mediabox-player-input.conf" "$opt/player/share/mediabox-input.conf"
install -m 0644 "$here/packaging/mediabox-player-scripts/mediabox.lua" "$opt/player/share/"
if compgen -G "$here/assets/*.mp4" >/dev/null; then
  install -m 0644 "$here"/assets/*.mp4 "$opt/assets/"
fi

# The units an RK3588 box runs, each with its Intel drop-in where it has one.
# Not here: Kodi, the browser and live television, which the interface shows
# as not installed; the boot logo.
units=(mediabox-console-off mediabox-display-seed mediabox-display-changed
  mediabox-display-observer mediabox-media-worker mediaboxd-rs mediabox-tv-ui
  mediabox-wireless mediabox-bt-agent)
for unit in "${units[@]}"; do
  install -D -m 0644 "$here/packaging/systemd/$unit.service" "$etc/systemd/system/$unit.service"
done
install -m 0644 "$here"/packaging/systemd/intel/mediabox-{fan-driver,hdmi-level}.service "$etc/systemd/system/"
for dropin in "$here"/packaging/systemd/intel/*.service.d/*.conf; do
  dir="$(basename "$(dirname "$dropin")")"
  [ -e "$etc/systemd/system/${dir%.d}" ] || { echo "$dropin: its unit is not installed" >&2; exit 1; }
  install -D -m 0644 "$dropin" "$etc/systemd/system/$dir/$(basename "$dropin")"
done
worker="$etc/systemd/system/mediabox-media-worker.service"
[ "$(grep '^ExecStart=/' "$worker.d/10-intel.conf")" = "$(grep '^ExecStart=/' "$worker") --profile intel_n150" ] || {
  echo "the media worker's Intel drop-in no longer carries its unit's command" >&2; exit 1; }

install -D -m 0644 "$here/packaging/systemd/bluealsa.service.d/10-mediabox.conf" \
  "$etc/systemd/system/bluealsa.service.d/10-mediabox.conf"
install -D -m 0644 "$here/packaging/systemd/logind.conf.d/10-mediabox.conf" \
  "$etc/systemd/logind.conf.d/10-mediabox.conf"
for conf in 60-mediabox-unrouted 61-mediabox-volume 62-mediabox-bluetooth; do
  install -D -m 0644 "$here/config/alsa/$conf.conf" "$etc/alsa/conf.d/$conf.conf"
done
for rule in 80-mediabox-no-power-switch 81-mediabox-display-hotplug; do
  install -D -m 0644 "$here/packaging/udev/$rule.rules" "$etc/udev/rules.d/$rule.rules"
done
install -D -m 0644 "$here/packaging/udev/61-mediabox-remote-ok.hwdb" "$etc/udev/hwdb.d/61-mediabox-remote-ok.hwdb"
# Who has the wired ports: on-box.sh puts these, both at once.
install -D -m 0600 "$here/packaging/intel/network/10-dhcp-all-interfaces.yaml" "$stage/network/etc/netplan/10-dhcp-all-interfaces.yaml"
install -D -m 0644 "$here/packaging/intel/network/interfaces" "$stage/network/etc/network/interfaces"
install -m 0644 "$here/config/mediabox-applications.json" "$here/config/mediabox-library.json" "$etc/"

install -m 0644 "$here/packaging/intel/runtime-packages.txt" "$stage/"
install -m 0755 "$here/scripts/intel/on-box.sh" "$stage/"
# What was built, and the tree the scripts and units were staged from where
# that is another one.
{ cat "$out/BUILD-INFO"
  staged="$(source_state)"
  [ "$staged" = "$(cat "$out/BUILD-INFO")" ] || echo "staged_from: $staged"; } | paste -sd' ' >"$opt/BUILD-INFO"
( cd "$stage" && find root network -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum >SHA256SUMS )
echo "$stage: $(wc -l <"$stage/SHA256SUMS") files, $(du -sh "$stage" | cut -f1)"
