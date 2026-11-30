#!/usr/bin/env bash
# YuTube's window must fit the smallest television layout.
#
# A 2560x1440 panel is 1280x720 logical at scale 2 (packaging/mediabox-display-scale),
# and Weston ends a client whose window is wider than the full-screen size it was
# given: "xdg_surface geometry (1290 x 720) is larger than the configured fullscreen
# state (1280 x 720)", measured on the Plus with a 1440p monitor. YuTube then
# restarted in a loop and never came up.
#
# Runs the application's "tv-fit" scenario under GTK's Broadway backend (no window
# on the desktop) with the television layout, and fails when the window's minimum
# width is over the scenario's budget, signed in or out. A placeholder OAuth
# client id shows the Google account row, as on a configured box; nothing is
# signed in and nothing goes to the network for it.
#
#   tests/check-yutube-tv-fit.sh [path/to/yutube-desktop]
#
# Default binary: a host build at
#   CARGO_TARGET_DIR=/var/tmp/rk3588-mediabox/yutube-host-target \
#     cargo build --release --locked --features desktop --bin yutube-desktop
set -uo pipefail
bin="${1:-/var/tmp/rk3588-mediabox/yutube-host-target/release/yutube-desktop}"
[ -x "$bin" ] || { echo "SKIP yutube tv-fit: no binary at $bin"; exit 0; }
command -v gtk4-broadwayd >/dev/null || { echo "SKIP yutube tv-fit: gtk4-broadwayd missing"; exit 0; }

work="$(mktemp -d /var/tmp/yutube-tv-fit.XXXXXX)"
trap 'kill "$bw" 2>/dev/null; rm -rf "$work"' EXIT
display=$(( 40 + RANDOM % 50 ))
gtk4-broadwayd --address 127.0.0.1 --port $(( 18000 + display )) ":$display" >"$work/broadwayd.log" 2>&1 &
bw=$!
sleep 1

GDK_BACKEND=broadway BROADWAY_DISPLAY=":$display" GTK_A11Y=none \
  YUTUBE_TV=1 YUTUBE_STATE_DIR="$work/state" \
  YUTUBE_GOOGLE_OAUTH_CLIENT_ID=tv-fit.invalid \
  YUTUBE_DESKTOP_AUTOTEST="$work" YUTUBE_AUTOTEST_SCENARIO=tv-fit \
  timeout 60 "$bin" >"$work/app.log" 2>&1

steps="$(grep '"step":"tv-fit"' "$work/autotest.jsonl" 2>/dev/null)"
if [ -z "$steps" ]; then
  echo "FAIL yutube tv-fit: the scenario reported nothing"; tail -5 "$work/app.log"; exit 1
fi
echo "$steps"
n_ok="$(grep -c '"ok":true' <<<"$steps")"
if [ "$n_ok" = 2 ]; then
  echo "ok   yutube tv-fit (signed out and in)"
else
  echo "FAIL yutube tv-fit: minimum width over budget"; exit 1
fi
