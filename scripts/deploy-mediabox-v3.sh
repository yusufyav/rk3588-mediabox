#!/usr/bin/env bash
#
# Install the MediaBox V3 product and the control plane behind it.
#
# There are two interfaces and they are not the same thing. The television has a
# native one, cross-compiled for aarch64; a phone or a laptop on the network
# opens the WebAssembly one the daemon serves. Both are built on the developer's
# machine — the appliance carries no Rust toolchain and none is installed by
# this script.
#
# The order matters and is deliberate. Binaries and the UI land first, then the
# media worker gains its library, then the control plane is restarted — so at
# no point is a new daemon serving an old UI, or an old daemon asked for a
# command it does not have.
#
# --only <binary>[,<binary>...]: a development install of some of the
# product's own binaries and nothing else -- built, put in place by rename
# after a rollback copy, the services that run them restarted, and checked
# by sha256 on disk and in the running process. A full deploy rebuilds and
# reinstalls the whole product (four builds, packages, overlays, udev,
# units, the smoke) for a change to one binary: 1-5 minutes each time.
set -euo pipefail

only=""
case "${1:-}" in
  "") ;;
  --only) only="${2:?--only needs a list: mediaboxd-rs,mediaboxctl,mediabox-dvb,mediabox-tv,mediabox-platform,mediabox-display-observer,mediabox-media-worker}" ;;
  *) echo "usage: deploy-mediabox-v3.sh [--only <binary>[,<binary>...]]" >&2; exit 2 ;;
esac

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=env.sh
source "$here/scripts/env.sh"
# Every aarch64 binary is built in the pinned build image.
# shellcheck source=build-container.sh
source "$here/scripts/build-container.sh"
prefix="$MEDIABOX_PREFIX"
target_triple="aarch64-unknown-linux-gnu"
ui_dist="${MEDIABOX_UI_DIST:-$here/rust/crates/mediabox-ui/dist}"

sh_() { mediabox_ssh "$@"; }
cp_() { mediabox_scp "$@"; }
say() { printf '\n== %s\n' "$*"; }

# The other product's prefix, recorded before anything is installed and checked
# again at the end.
#
# MediaBox has its own media runtime now and has no business in
# /opt/rk3588-screenbridge; on a board that carries both products, a deploy that
# wrote there would replace the decoder the other one links against. This is the
# check that says it did not — not a promise in a comment, a hash of every file
# in that directory before and after.
SCREENBRIDGE_PREFIX=/opt/rk3588-screenbridge
screenbridge_manifest() {
  sh_ "test -d $SCREENBRIDGE_PREFIX || exit 0
    cd $SCREENBRIDGE_PREFIX && find . -type f -o -type l | LC_ALL=C sort | while read -r f; do
      if [ -L \"\$f\" ]; then printf 'L %s -> %s\\n' \"\$f\" \"\$(readlink \"\$f\")\";
      else printf '%s  %s\\n' \"\$(sha256sum \"\$f\" | cut -d' ' -f1)\" \"\$f\"; fi
    done"
}
screenbridge_before="$(screenbridge_manifest)"

case "$prefix" in
  "$SCREENBRIDGE_PREFIX"*)
    echo "MEDIABOX_PREFIX may not be inside $SCREENBRIDGE_PREFIX" >&2
    exit 2
    ;;
esac
case "$MEDIABOX_MEDIA_PREFIX" in
  "$SCREENBRIDGE_PREFIX"*)
    echo "MEDIABOX_MEDIA_PREFIX may not be inside $SCREENBRIDGE_PREFIX" >&2
    exit 2
    ;;
esac

say "media runtime"
# Not built here — it is built on the appliance, takes half an hour and changes
# only when its pins do. This is the check that it is there, because both
# players link against it and a deploy that quietly installed binaries with
# nothing behind them would fail on the television rather than here.
sh_ "test -e '$MEDIABOX_MEDIA_PREFIX/lib/pkgconfig/libavcodec.pc'" || {
  echo "no MediaBox media runtime at $MEDIABOX_MEDIA_PREFIX" >&2
  echo "  run scripts/build-media-runtime.sh" >&2
  exit 1
}
# The browser's decoder, which is the same MPP reached through a different door.
#
# Built on the appliance for the same reason the runtime is, and checked rather
# than installed here: without it the browser starts, looks perfectly healthy
# and decodes 4K in software, which is the failure this whole path exists to
# stop. Not fatal -- a board can be deployed and the driver built afterwards --
# but it is said plainly rather than discovered on the television.
sh_ "test -e '$MEDIABOX_PREFIX/browser-runtime/lib/libv4l/plugins/libv4l-rkmpp.so'" || {
  echo "   no browser runtime at $MEDIABOX_PREFIX/browser-runtime" >&2
  echo "   the browser will decode video in software until you run" >&2
  echo "     scripts/build-browser-runtime.sh" >&2
}
# The VA-API driver is the backend the browser no longer selects. It is still
# checked, because it is the documented way back: dropping one feature name
# from the launcher has to land on a decoder that is there.
sh_ "test -e '$MEDIABOX_MEDIA_PREFIX/lib/dri/rockchip_drv_video.so'" || {
  echo "   no VA-API driver at $MEDIABOX_MEDIA_PREFIX/lib/dri" >&2
  echo "   the fallback decode path is absent; build it with" >&2
  echo "     scripts/build-vaapi-driver.sh" >&2
}

# Which service runs each binary, restarted after it is in place. The
# receiver is started for each channel: the next one runs the new binary.
service_of() {
  case "$1" in
    mediaboxd-rs) echo mediaboxd-rs.service ;;
    mediabox-tv) echo mediabox-tv-ui.service ;;
    mediabox-display-observer) echo mediabox-display-observer.service ;;
    mediabox-media-worker) echo mediabox-media-worker.service ;;
    mediaboxctl | mediabox-dvb | mediabox-platform) echo "" ;;
    *) echo "--only: $1 is not one of the product's binaries" >&2; return 1 ;;
  esac
}

# only_install <start:0|1> <name>=<built path>...: the binaries (and the
# media worker's unit) as one transaction on the appliance -- staged here
# (scripts/deploy-only-stage.sh), copied into a directory of their own there,
# and installed by scripts/deploy-only-install.sh: manifests checked, a
# rollback first, rename, sums on disk, each restarted service's process by
# its full sha256 (tests/check-deploy-only.sh). With 1, a unit that was not
# running is started (the full deploy's worker), and its rollback stops it.
only_install() {
  local start="$1" spec name service stage remote units=()
  shift
  stage="$(mktemp -d)"
  "$here/scripts/deploy-only-stage.sh" "$stage" "$@" || { rm -rf "$stage"; return 1; }
  for spec in "$@"; do
    name=${spec%%=*}
    service="$(service_of "$name")" || { rm -rf "$stage"; return 2; }
    [ -n "$service" ] && units+=("$service=$name")
  done
  cat "$stage/SHA256SUMS"
  remote="$(sh_ "mktemp -d /var/tmp/mediabox-only.XXXXXX")" || { rm -rf "$stage"; return 1; }
  cp_ -r "$stage"/* "$MEDIABOX_TARGET:$remote/" || { rm -rf "$stage"; sh_ "rm -rf '$remote'"; return 1; }
  rm -rf "$stage"
  sh_ "MEDIABOX_ONLY_START=$start sh '$remote/install.sh' '$prefix' ${units[*]:-}; s=\$?; rm -rf '$remote'; exit \$s"
}

if [ -n "$only" ]; then
  names=(${only//,/ })
  specs=()
  for name in "${names[@]}"; do
    service_of "$name" >/dev/null || exit 2
    if [ "$name" = mediabox-tv ]; then
      say "mediabox-tv (native, $target_triple)"
      # The development profile: a change to the interface is minutes
      # shorter to the television (Cargo.toml, [profile.device]).
      tv_profile="${MEDIABOX_TV_PROFILE:-device}"
      MEDIABOX_TV_PROFILE="$tv_profile" "$here/scripts/build-mediabox-tv.sh"
      specs+=("$name=$(mediabox_cargo_target mediabox-tv)/$target_triple/$tv_profile/mediabox-tv")
    elif [ "$name" = mediabox-media-worker ]; then
      # Its own workspace and lockfile (scripts/build-mediabox-media-worker.sh);
      # its unit goes with it (scripts/deploy-only-stage.sh).
      "$here/scripts/build-mediabox-media-worker.sh"
      specs+=("$name=$(mediabox_cargo_target mediabox-media-worker)/$target_triple/release/mediabox-media-worker")
    else
      say "$name (cross-compile, $target_triple, build image)"
      mediabox_build_run -w /work/rust -- \
        "CARGO_TARGET_DIR=/work/build/cargo-arm64/rust cargo build -q --release --target $target_triple --bin $name"
      specs+=("$name=$(mediabox_cargo_target rust)/$target_triple/release/$name")
    fi
  done
  say "only: ${names[*]} -> $prefix/bin"
  only_install 0 "${specs[@]}"
  exit 0
fi

say "control plane (cross-compile, $target_triple, build image)"
mediabox_build_run -w /work/rust -- \
  "CARGO_TARGET_DIR=/work/build/cargo-arm64/rust cargo build -q --release --target $target_triple"
bin="$(mediabox_cargo_target rust)/$target_triple/release"

say "media worker (cross-compile, $target_triple, build image)"
"$here/scripts/build-mediabox-media-worker.sh"
worker_bin="$(mediabox_cargo_target mediabox-media-worker)/$target_triple/release/mediabox-media-worker"
[ -x "$worker_bin" ] || { echo "the media worker did not build" >&2; exit 1; }

say "television interface (native, $target_triple)"
# Cross-compiled in the build image, as the control plane (build-container.sh).
"$here/scripts/build-mediabox-tv.sh"
tv_bin="$(mediabox_cargo_target mediabox-tv)/$target_triple/release/mediabox-tv"
[ -x "$tv_bin" ] || { echo "the television interface did not build" >&2; exit 1; }

say "product UI (wasm32)"
# Still built and still shipped: this is the surface a phone or a laptop on the
# network opens, and the television having its own interface does not take that
# away.
"$here/scripts/build-mediabox-ui.sh"
[ -f "$ui_dist/index.html" ] && [ -f "$ui_dist/mediabox_ui_bg.wasm" ] \
  || { echo "UI bundle is incomplete at $ui_dist" >&2; exit 1; }

say "typefaces"
# The native shell reads the system's fonts. It needs the product's typeface and
# an emoji face, and nothing else: there is no compositor under it and no
# browser engine in it.
sh_ "fc-list | grep -qi emoji && fc-list | grep -qi inter" || {
  echo "installing an emoji font and the product's typeface"
  sh_ "DEBIAN_FRONTEND=noninteractive apt-get update -qq && \
       DEBIAN_FRONTEND=noninteractive apt-get install -y -qq fonts-noto-color-emoji fonts-inter"
}

say "binaries -> $prefix/bin"
sh_ "mkdir -p $prefix/bin $prefix/ui $prefix/assets"
cp_ "$bin/mediaboxd-rs" "$bin/mediaboxctl" "$bin/mediabox-platform" \
    "$bin/mediabox-display-observer" "$bin/mediabox-dvb" "$tv_bin" "$MEDIABOX_TARGET:/var/tmp/"
# The media worker is not among them: it and its unit go in as one
# transaction with a rollback, at "units" below.
sh_ "install -m 0755 /var/tmp/mediaboxd-rs /var/tmp/mediaboxctl /var/tmp/mediabox-platform \
       /var/tmp/mediabox-display-observer /var/tmp/mediabox-dvb /var/tmp/mediabox-tv $prefix/bin/ && \
     rm -f /var/tmp/mediaboxd-rs /var/tmp/mediaboxctl /var/tmp/mediabox-platform \
       /var/tmp/mediabox-display-observer /var/tmp/mediabox-dvb /var/tmp/mediabox-tv && \
     ln -sfn $prefix/bin/mediaboxctl /usr/local/bin/mediaboxctl"
# The satellite receiver's firmware and the recording live tests play are the
# owner's files, put here by hand (docs/platform/dvb.md); never shipped.
sh_ "install -d -m 0700 /var/lib/mediabox-dvb /var/lib/mediabox-dvb/firmware"

say "display observer"
# The display's hardware state, which the control plane takes from nothing
# else; see the unit for why it is ordered against nothing. Restarting it never
# touches the television.
cp_ "$here/packaging/systemd/mediabox-display-observer.service" "$MEDIABOX_TARGET:/etc/systemd/system/"
sh_ "systemctl daemon-reload && systemctl enable mediabox-display-observer.service >/dev/null && \
     systemctl restart mediabox-display-observer.service"

say "media core (Python reference) -> $prefix"
# Not what the unit runs any more ($prefix/bin/mediabox-media-worker is); kept
# as the reference the worker was checked against and the way back to it.
tar -C "$here" -cf - media | sh_ "rm -rf $prefix/media && tar -C $prefix -xf -"

say "reference clips -> $prefix/assets"
# Test material, not product: generated by scripts/make-test-assets.sh and not
# kept in the repository. A workstation that has never generated them is a
# workstation that can still deploy the appliance.
if compgen -G "$here/assets/*.mp4" > /dev/null; then
  cp_ "$here"/assets/*.mp4 "$MEDIABOX_TARGET:$prefix/assets/"
else
  echo "   none here; run scripts/make-test-assets.sh to refresh them"
fi

say "product UI -> $prefix/ui"
tar -C "$ui_dist" -cf - . | sh_ "rm -rf $prefix/ui && mkdir -p $prefix/ui && tar -C $prefix/ui -xf -"

say "television shell"
# The shell is one binary on the bare display controller. There is no
# compositor under it, no browser engine in it and no launcher script in front
# of it: the unit runs $prefix/bin/mediabox-tv, and the interface works its own
# scale out from the mode the panel reports.
#
# mediabox-display-scale stays because the browser application still uses it.
cp_ "$here/packaging/mediabox-kiosk-smoke" \
    "$here/packaging/mediabox-hdmi-prepare" "$here/packaging/mediabox-display-scale" \
    "$here/packaging/mediabox-console-off" "$here/packaging/mediabox-boot-logo" \
    "$here"/packaging/boot-logo/*.xrgb.gz \
    "$here/packaging/mediabox-tv-drive" \
    "$here/packaging/mediabox-wireless-up" "$here/packaging/mediabox-bt-agent" \
    "$here/packaging/mediabox-product-verify" "$here/packaging/mediabox-playback-smoke" \
    "$MEDIABOX_TARGET:/var/tmp/"
cp_ "$here/packaging/systemd/mediabox-console-off.service" \
    "$here/packaging/systemd/mediabox-boot-logo.service" \
    "$here/packaging/systemd/mediabox-wireless.service" \
    "$here/packaging/systemd/mediabox-bt-agent.service" \
    "$MEDIABOX_TARGET:/etc/systemd/system/"
sh_ "set -e
  mkdir -p /etc/mediabox
  install -m 0755 /var/tmp/mediabox-kiosk-smoke $prefix/bin/mediabox-kiosk-smoke
  install -m 0755 /var/tmp/mediabox-hdmi-prepare $prefix/bin/mediabox-hdmi-prepare
  install -m 0755 /var/tmp/mediabox-display-scale $prefix/bin/mediabox-display-scale
  install -m 0755 /var/tmp/mediabox-console-off $prefix/bin/mediabox-console-off
  install -m 0755 /var/tmp/mediabox-boot-logo $prefix/bin/mediabox-boot-logo
  install -d $prefix/share/boot-logo
  install -m 0644 /var/tmp/boot-logo-*.xrgb.gz /var/tmp/wordmark-*.xrgb.gz $prefix/share/boot-logo/
  rm -f /var/tmp/boot-logo-*.xrgb.gz /var/tmp/wordmark-*.xrgb.gz
  install -m 0755 /var/tmp/mediabox-tv-drive $prefix/bin/mediabox-tv-drive
  install -m 0755 /var/tmp/mediabox-wireless-up $prefix/bin/mediabox-wireless-up
  install -m 0755 /var/tmp/mediabox-bt-agent $prefix/bin/mediabox-bt-agent
  # The product's own checks, so an upgraded board is checked by the checks
  # of the product it now runs, as a fresh install is.
  install -m 0755 /var/tmp/mediabox-product-verify $prefix/bin/mediabox-product-verify
  install -m 0755 /var/tmp/mediabox-playback-smoke $prefix/bin/mediabox-playback-smoke
  rm -f /var/tmp/mediabox-product-verify /var/tmp/mediabox-playback-smoke
  rm -f /var/tmp/mediabox-kiosk-smoke /var/tmp/mediabox-hdmi-prepare \
        /var/tmp/mediabox-display-scale /var/tmp/mediabox-console-off /var/tmp/mediabox-boot-logo \
        /var/tmp/mediabox-tv-drive /var/tmp/mediabox-wireless-up \
        /var/tmp/mediabox-bt-agent
  # The radios, in an order this hardware survives; see the script.
  systemctl mask systemd-rfkill.service systemd-rfkill.socket >/dev/null 2>&1 || true
  systemctl enable mediabox-wireless.service >/dev/null 2>&1 || true
  systemctl enable --now mediabox-bt-agent.service >/dev/null 2>&1 || true
  systemctl daemon-reload
  systemctl enable --now mediabox-console-off.service >/dev/null
  # The switch-on's logo at the sink's own mode; enabled, not started: it is
  # for the next boot, never for a running interface.
  systemctl enable mediabox-boot-logo.service >/dev/null"

# What the compositor-based shell left behind. Removed rather than left in
# place: a launcher script that still exists is a launcher script somebody will
# run, and it would start sway on top of a television that already has a shell.
say "removing the compositor-based shell"
sh_ "rm -f $prefix/bin/mediabox-tv-native $prefix/bin/mediabox-kiosk-browser \
           $prefix/bin/mediabox-display-watch $prefix/bin/mediabox-display-settle \
           /etc/mediabox/sway-kiosk.conf"

# The television remote is not a power button.
#
# The HDMI block registers a CEC remote-control input device and udev tags it
# `power-switch`; systemd-logind watches every tagged device and its defaults
# are HandlePowerKey=poweroff and HandleRebootKey=reboot. A code from the
# television's own remote therefore reached init, and the appliance restarted
# with no application involved. The rule takes the tag off, the drop-in makes
# logind ignore those keys anyway, and ctrl-alt-del.target — which is an alias
# of reboot.target, reached by a SIGINT to PID 1 from the console keyboard — is
# masked. Restarting is a request to mediaboxd-rs now, confirmed twice.
# The image's hosts line names NSS modules it does not have; glibc reports a
# failed lookup through them as EBUSY (packaging/mediabox-nss-hosts).
say "name lookup -> only the NSS modules this board has"
# Run from the connection's input: no file of it waits in a shared directory.
sh_ "sh -s" <"$here/packaging/mediabox-nss-hosts"

# Armbian's login banner asks a third party for the public address at every
# SSH login (packaging/mediabox-motd-no-wan).
say "login banner -> no public-address lookup"
sh_ "sh -s" <"$here/packaging/mediabox-motd-no-wan"

say "power keys -> the appliance, not systemd-logind"
cp_ "$here/packaging/udev/80-mediabox-no-power-switch.rules" \
    "$here/packaging/udev/81-mediabox-display-hotplug.rules" \
    "$here/packaging/mediabox-display-changed" "$MEDIABOX_TARGET:/var/tmp/"
cp_ "$here/packaging/systemd/mediabox-display-changed.service" \
    "$here/packaging/systemd/mediabox-display-seed.service" "$MEDIABOX_TARGET:/etc/systemd/system/"
cp_ "$here/packaging/systemd/logind.conf.d/10-mediabox.conf" "$MEDIABOX_TARGET:/var/tmp/logind-mediabox.conf"
cp_ "$here/packaging/systemd/system.conf.d/10-mediabox-realtime.conf" "$MEDIABOX_TARGET:/var/tmp/system-mediabox-realtime.conf"
sh_ "set -e
  install -m 0644 /var/tmp/80-mediabox-no-power-switch.rules \
    /etc/udev/rules.d/80-mediabox-no-power-switch.rules
  install -m 0644 /var/tmp/81-mediabox-display-hotplug.rules \
    /etc/udev/rules.d/81-mediabox-display-hotplug.rules
  install -m 0755 /var/tmp/mediabox-display-changed $prefix/bin/mediabox-display-changed
  rm -f /var/tmp/81-mediabox-display-hotplug.rules /var/tmp/mediabox-display-changed
  mkdir -p /etc/systemd/logind.conf.d
  install -m 0644 /var/tmp/logind-mediabox.conf /etc/systemd/logind.conf.d/10-mediabox.conf
  # The display loop's SCHED_FIFO (packaging/systemd/system.conf.d): no cpu
  # controller. Read by systemd at its next start; a running one keeps the
  # controller it turned on until the box restarts.
  mkdir -p /etc/systemd/system.conf.d
  install -m 0644 /var/tmp/system-mediabox-realtime.conf /etc/systemd/system.conf.d/10-mediabox-realtime.conf
  rm -f /var/tmp/system-mediabox-realtime.conf
  rm -f /var/tmp/80-mediabox-no-power-switch.rules /var/tmp/logind-mediabox.conf
  systemctl mask ctrl-alt-del.target >/dev/null 2>&1 || true
  udevadm control --reload-rules
  udevadm trigger --subsystem-match=input --action=change
  systemctl daemon-reload
  systemctl enable mediabox-display-seed.service >/dev/null
  # A HUP reloads logind.conf but keeps file descriptors for input devices it
  # watched before the udev retag. Restart only when logind still holds an
  # input that no longer carries power-switch, so the watched-button set is
  # rebuilt from the current tags; otherwise kiosk-smoke correctly reports
  # event0/1. A board that is already right keeps its logind and its sessions.
  logind_pid=\$(systemctl show systemd-logind.service -p MainPID --value)
  stale=
  for fd in /proc/\${logind_pid:-0}/fd/*; do
    node=\$(readlink \"\$fd\" 2>/dev/null) || continue
    case \"\$node\" in /dev/input/event*) ;; *) continue ;; esac
    if ! udevadm info -q property \"\$node\" | grep -q '^CURRENT_TAGS=.*:power-switch:'; then
      stale=\"\$stale \$node\"
    fi
  done
  if [ -n \"\$stale\" ]; then
    echo \"logind holds untagged inputs:\$stale; restarting it\"
    systemctl restart systemd-logind.service
  else
    systemctl kill -s HUP systemd-logind.service
  fi"

# A remote's Ok, the HID usage "Menu Pick", as KEY_OK for every reader: Kodi
# has no meaning for the KEY_SELECT the kernel names it by default. See the
# file. Applied to the devices already connected, not only to the next one.
say "remote Ok -> KEY_OK"
cp_ "$here/packaging/udev/61-mediabox-remote-ok.hwdb" "$MEDIABOX_TARGET:/var/tmp/"
sh_ "set -e
  mkdir -p /etc/udev/hwdb.d
  install -m 0644 /var/tmp/61-mediabox-remote-ok.hwdb /etc/udev/hwdb.d/61-mediabox-remote-ok.hwdb
  rm -f /var/tmp/61-mediabox-remote-ok.hwdb
  systemd-hwdb update
  # udevd keeps the database it opened; without a reload the trigger applies
  # the old one.
  udevadm control --reload
  udevadm trigger --subsystem-match=input --action=change"

say "television browser application"
# The browser is an application of the box in its own right: its own unit, its
# own compositor config, its own profile. The exit script is what gives the
# display back, and the address file is where this interface leaves a chosen
# address for it to open.
# sway and Chromium are the browser application's, and only the browser
# application's. The television's own shell has neither.
# kbd is in the list for chvt: the unit brings its own virtual terminal
# forward, and neither sway nor chromium pulls that package in.
sh_ "command -v sway >/dev/null && command -v chromium >/dev/null && command -v chvt >/dev/null" || {
  echo "installing sway, chromium and kbd for the browser application"
  sh_ "DEBIAN_FRONTEND=noninteractive apt-get update -qq && \
       DEBIAN_FRONTEND=noninteractive apt-get install -y -qq sway chromium kbd"
}
cp_ "$here/packaging/mediabox-browser" "$here/packaging/mediabox-handback" \
    "$here/packaging/mediabox-browser-verify" "$MEDIABOX_TARGET:/var/tmp/"
cp_ "$here/config/sway-browser.conf" "$MEDIABOX_TARGET:/var/tmp/"
tar -C "$here/packaging" -cf - browser-remote | sh_ "rm -rf $prefix/browser-remote && tar -C $prefix -xf -"
sh_ "set -e
  mkdir -p /etc/mediabox /var/lib/mediabox-browser
  install -m 0755 /var/tmp/mediabox-browser $prefix/bin/mediabox-browser
  install -m 0755 /var/tmp/mediabox-handback $prefix/bin/mediabox-handback
  install -m 0755 /var/tmp/mediabox-browser-verify $prefix/bin/mediabox-browser-verify
  install -m 0644 /var/tmp/sway-browser.conf /etc/mediabox/sway-browser.conf
  rm -f /var/tmp/mediabox-browser /var/tmp/mediabox-handback \
        /var/tmp/mediabox-browser-verify /var/tmp/sway-browser.conf"

say "the player MediaBox owns"
# The player itself is built on the appliance by scripts/build-mediabox-player.sh:
# it links against the Rockchip ffmpeg that lives there and cannot be
# cross-compiled here. This step installs the launcher that gives it the right
# library path and points it at the interface's own compositor, so a film opens
# inside the application instead of taking the television away from it.
cp_ "$here/packaging/mediabox-player" "$MEDIABOX_TARGET:/var/tmp/"
cp_ "$here/packaging/mediabox-player-input.conf" "$MEDIABOX_TARGET:/var/tmp/"
cp_ "$here/packaging/mediabox-player-scripts/mediabox.lua" "$MEDIABOX_TARGET:/var/tmp/"
sh_ "set -e
  mkdir -p $prefix/player/share
  install -m 0755 /var/tmp/mediabox-player $prefix/bin/mediabox-player
  install -m 0644 /var/tmp/mediabox-player-input.conf $prefix/player/share/mediabox-input.conf
  install -m 0644 /var/tmp/mediabox.lua $prefix/player/share/mediabox.lua
  rm -f /var/tmp/mediabox-player /var/tmp/mediabox-player-input.conf /var/tmp/mediabox.lua"

# Live television's player is built and installed by
# scripts/build-mediabox-live.sh --install: its GStreamer 1.26 runtime with
# mppvideodec in the runtime's own plugin directory, and the binary. The launcher above starts it for
# every live channel and has nothing else to start, so its absence is said
# here rather than found on the television.
sh_ "test -x $prefix/bin/mediabox-live && test -e $prefix/gstreamer-1.26/lib/gstreamer-1.0/libgstrockchipmpp.so && test -x $prefix/gstreamer-1.26/bin/gst-inspect-1.0" || {
  echo "   no mediabox-live at $prefix/bin: live television will not start until you run" >&2
  echo "     scripts/build-mediabox-live.sh --install" >&2
}

say "templates that are filled in from the board"
# Two files that used to be one board's answer written down. The ALSA card
# config has to be named after the sound card of the output this box is on, and
# Kodi's profile has to name the PCM that config defines; on a board with two
# HDMI sockets neither is the same in both. mediabox-hdmi-prepare renders them
# before anything draws, from mediabox-platform's answer.
cp_ "$here/config/alsa/mediabox-hdmi.conf.in" "$here/config/alsa/60-mediabox-unrouted.conf" \
    "$here/config/alsa/61-mediabox-volume.conf" "$here/config/alsa/62-mediabox-bluetooth.conf" \
    "$here/packaging/systemd/bluealsa.service.d/10-mediabox.conf" \
    "$MEDIABOX_TARGET:/var/tmp/"
cp_ "$here/config/kodi/guisettings-appliance.xml" "$MEDIABOX_TARGET:/var/tmp/"
sh_ "set -e
  mkdir -p $prefix/share/alsa /var/tmp/kodi-home/.kodi/userdata
  install -m 0644 /var/tmp/mediabox-hdmi.conf.in $prefix/share/alsa/mediabox-hdmi.conf.in
  install -D -m 0644 /var/tmp/60-mediabox-unrouted.conf /etc/alsa/conf.d/60-mediabox-unrouted.conf
  install -D -m 0644 /var/tmp/61-mediabox-volume.conf /etc/alsa/conf.d/61-mediabox-volume.conf
  install -D -m 0644 /var/tmp/62-mediabox-bluetooth.conf /etc/alsa/conf.d/62-mediabox-bluetooth.conf
  # Bluetooth headphones (docs/bluetooth.md): bluez-alsa, a2dp-source only --
  # this product's build when scripts/build-bluez-alsa.sh has left it in the
  # prefix, Debian's (with a warning) when it has not.
  if ls $prefix/packages/bluez-alsa/bluez-alsa-utils_*.deb >/dev/null 2>&1; then
    case \"\$(dpkg-query -W -f='\${Version}' bluez-alsa-utils 2>/dev/null)\" in
      *+mediabox*) ;;
      *) DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends --allow-downgrades \
           $prefix/packages/bluez-alsa/bluez-alsa-utils_*.deb \
           $prefix/packages/bluez-alsa/libasound2-plugin-bluez_*.deb >/dev/null ;;
    esac
    apt-mark hold bluez-alsa-utils libasound2-plugin-bluez >/dev/null
  else
    command -v bluealsa >/dev/null 2>&1 || DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \
      --no-install-recommends bluez-alsa-utils libasound2-plugin-bluez >/dev/null
    echo 'WARNING: Debian bluez-alsa in use; run scripts/build-bluez-alsa.sh' >&2
  fi
  install -D -m 0644 /var/tmp/10-mediabox.conf /etc/systemd/system/bluealsa.service.d/10-mediabox.conf
  systemctl daemon-reload
  systemctl disable --now bluealsa-aplay.service >/dev/null 2>&1 || true
  systemctl enable bluealsa.service >/dev/null 2>&1 || true
  systemctl restart bluealsa.service
  rm -f /var/tmp/60-mediabox-unrouted.conf /var/tmp/61-mediabox-volume.conf \
        /var/tmp/62-mediabox-bluetooth.conf /var/tmp/10-mediabox.conf
  test -f /var/tmp/kodi-home/.kodi/userdata/guisettings.xml \
    || install -m 0644 /var/tmp/guisettings-appliance.xml /var/tmp/kodi-home/.kodi/userdata/guisettings.xml
  rm -f /var/tmp/mediabox-hdmi.conf.in /var/tmp/guisettings-appliance.xml"

say "application table -> /etc/mediabox-applications.json"
cp_ "$here/config/mediabox-applications.json" "$MEDIABOX_TARGET:/etc/mediabox-applications.json"

say "Kodi keymap -> Back hands the display back"
cp_ "$here/packaging/mediabox-kodi-keymap.xml" "$here/packaging/mediabox-kodi-bluetooth-keymap.xml" "$MEDIABOX_TARGET:/var/tmp/"
cp_ "$here/packaging/mediabox-display-guard" "$MEDIABOX_TARGET:/var/tmp/"
sh_ "install -m 0755 /var/tmp/mediabox-display-guard $prefix/bin/mediabox-display-guard && \
     rm -f /var/tmp/mediabox-display-guard"

# The half of the handback that must not run inside kodi.service's stop.
cp_ "$here/packaging/mediabox-display-recover" "$MEDIABOX_TARGET:/var/tmp/"
sh_ "install -m 0755 /var/tmp/mediabox-display-recover $prefix/bin/mediabox-display-recover && \
     rm -f /var/tmp/mediabox-display-recover"

cp_ "$here/packaging/mediabox-ui-reap" "$MEDIABOX_TARGET:/var/tmp/"
sh_ "install -m 0755 /var/tmp/mediabox-ui-reap $prefix/bin/mediabox-ui-reap && \
     rm -f /var/tmp/mediabox-ui-reap"
sh_ "set -e
  mkdir -p /var/tmp/kodi-home/.kodi/userdata/keymaps
  install -m 0644 /var/tmp/mediabox-kodi-keymap.xml \
    /var/tmp/kodi-home/.kodi/userdata/keymaps/mediabox.xml
  install -D -m 0644 /var/tmp/mediabox-kodi-keymap.xml $prefix/share/kodi/mediabox-keymap.xml
  install -D -m 0644 /var/tmp/mediabox-kodi-bluetooth-keymap.xml $prefix/share/kodi/mediabox-bluetooth-keymap.xml
  rm -f /var/tmp/mediabox-kodi-bluetooth-keymap.xml
  rm -f /var/tmp/mediabox-kodi-keymap.xml"

say "library manifest -> /etc/mediabox-library.json"
cp_ "$here/config/mediabox-library.json" "$MEDIABOX_TARGET:/etc/mediabox-library.json"

say "fan overlays -> /boot"
# The curve's entry in user_overlays, and on an Orange Pi 5 Plus the board's
# 50 Hz carrier correction; see packaging/mediabox-fan-setup. Before the units,
# so the daemon restarted below finds /boot/overlay-user there to be written.
# Whatever else user_overlays carries -- the HDMI crossbar -- is kept.
cp_ "$here/packaging/mediabox-fan-setup" \
    "$here/packaging/overlays/mediabox-fan-opi5plus-50hz.dtbo" "$MEDIABOX_TARGET:/var/tmp/"
sh_ "set -e
  install -m 0755 /var/tmp/mediabox-fan-setup $prefix/bin/mediabox-fan-setup
  install -D -m 0644 /var/tmp/mediabox-fan-opi5plus-50hz.dtbo \
    $prefix/share/overlays/mediabox-fan-opi5plus-50hz.dtbo
  rm -f /var/tmp/mediabox-fan-setup /var/tmp/mediabox-fan-opi5plus-50hz.dtbo
  $prefix/bin/mediabox-fan-setup"

say "infrared receiver -> /boot, keymap -> /etc/rc_keymaps"
# On an Orange Pi 5 Plus, the board's receiver on rc-core instead of the vendor
# pwm decoder, and the remote's measured keymap for it alone; see
# packaging/mediabox-ir-setup. A board that is not a Plus is left alone.
cp_ "$here/packaging/mediabox-ir-setup" \
    "$here/packaging/overlays/mediabox-ir-opi5plus.dtbo" \
    "$here/packaging/rc/mediabox-remote.toml" \
    "$here/packaging/udev/82-mediabox-ir.rules" "$MEDIABOX_TARGET:/var/tmp/"
sh_ "set -e
  install -m 0755 /var/tmp/mediabox-ir-setup $prefix/bin/mediabox-ir-setup
  install -D -m 0644 /var/tmp/mediabox-ir-opi5plus.dtbo $prefix/share/overlays/mediabox-ir-opi5plus.dtbo
  install -D -m 0644 /var/tmp/mediabox-remote.toml $prefix/share/rc/mediabox-remote.toml
  install -m 0644 /var/tmp/82-mediabox-ir.rules /etc/udev/rules.d/82-mediabox-ir.rules
  rm -f /var/tmp/mediabox-ir-setup /var/tmp/mediabox-ir-opi5plus.dtbo /var/tmp/mediabox-remote.toml \
        /var/tmp/82-mediabox-ir.rules
  command -v ir-keytable >/dev/null || {
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq ir-keytable >/dev/null
  }
  $prefix/bin/mediabox-ir-setup
  udevadm control --reload
  for rc in /sys/class/rc/rc*; do
    [ \"\$(basename \"\$(readlink -f \$rc/device/driver)\")\" = gpio_ir_recv ] || continue
    ir-keytable -c -w /etc/rc_keymaps/mediabox-remote.toml -s \"\$(basename \$rc)\" >/dev/null
  done"

say "units"
cp_ "$here/packaging/systemd/mediaboxd-rs.service" \
    "$here/packaging/systemd/mediabox-tv-ui.service" \
    "$here/packaging/systemd/mediabox-browser.service" \
    "$here/packaging/systemd/kodi.service" \
    "$MEDIABOX_TARGET:/etc/systemd/system/"

# The TV UI unit is installed but never enabled: which process owns the display
# is mediaboxd-rs's decision at runtime, not systemd's at boot.
sh_ "set -e
  systemctl daemon-reload
  systemctl disable mediabox-tv-ui.service >/dev/null 2>&1 || true"
# The media worker and its unit: one transaction, started if it was not
# running, its process checked by sha256, a rollback written first.
only_install 1 "mediabox-media-worker=$worker_bin"
sh_ "set -e
  systemctl restart mediaboxd-rs.service
  systemctl enable mediaboxd-rs.service mediabox-media-worker.service >/dev/null"

# The unit reporting "running" says nothing about what is on the television.
# This puts the interface up and checks that it is genuinely there; a failure
# here fails the deploy.
#
# And then it puts the board's role back exactly as it found it. Installing
# this product must not decide that a board belongs to it: a Plus that has been
# a rk3588-screenbridge appliance stays one until somebody says otherwise, with
# `mediaboxctl display-owner set mediabox`. The smoke needs the display for
# twelve seconds, so it borrows it and gives it back -- including the absence of
# the preference file, which is itself the answer "nobody has chosen yet".
say "television"
sh_ "set -e
  owner_file=/var/lib/mediabox/display-owner
  if [ -f \"\$owner_file\" ]; then before=\"\$(cat \"\$owner_file\")\"; else before=absent; fi
  $prefix/bin/mediaboxctl surface switch ui >/dev/null
  smoke=0; $prefix/bin/mediabox-kiosk-smoke || smoke=\$?
  case \"\$before\" in
    mediabox) : ;;
    absent)
      $prefix/bin/mediaboxctl surface switch idle >/dev/null || true
      rm -f \"\$owner_file\"
      echo '   display owner left unchosen; this board is not claimed by MediaBox'
      ;;
    *)
      $prefix/bin/mediaboxctl display-owner set screenbridge >/dev/null || true
      echo \"   display owner put back to \$before\"
      ;;
  esac
  exit \$smoke"

say "the other product's prefix is untouched"
# The whole point of MediaBox owning its own media runtime. A difference here
# means this deploy wrote into rk3588-screenbridge's directory, which on a board
# carrying both products is a decoder swapped under the other one.
screenbridge_after="$(screenbridge_manifest)"
if [ "$screenbridge_before" = "$screenbridge_after" ]; then
  echo "   $SCREENBRIDGE_PREFIX unchanged ($(printf '%s' "$screenbridge_before" | grep -c . ) entries)"
else
  echo "   $SCREENBRIDGE_PREFIX CHANGED during this deploy:" >&2
  diff <(printf '%s\n' "$screenbridge_before") <(printf '%s\n' "$screenbridge_after") >&2 || true
  exit 1
fi

say "platform"
sh_ "$prefix/bin/mediabox-platform inspect" || true

say "state"
sh_ "systemctl is-active mediaboxd-rs mediabox-media-worker stremio-server; \
     echo '--- library ---'; library=\"\$($prefix/bin/mediaboxctl media library --json)\"; \
     printf '%.400s\n' \"\$library\"; \
     echo '--- ui ---'; curl -sS -o /dev/null -w 'loopback %{http_code}\n' http://127.0.0.1:8787/
     curl -sS -o /dev/null -w 'lan      %{http_code}\n' http://127.0.0.1:8788/"
