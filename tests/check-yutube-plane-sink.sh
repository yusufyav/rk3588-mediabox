#!/usr/bin/env bash
# Builds YuTube's plane sink with tests/yutube-plane-sink-test.c on the
# workstation and runs it: every frame the sink does not hand to the window
# must show up as dropped in GstBaseSink's stats. Needs GStreamer 1.24+
# development files (GST_BASE_SINK_FLOW_DROPPED); without them it says SKIP.
set -uo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mods="gstreamer-1.0 gstreamer-base-1.0 gstreamer-video-1.0 gstreamer-allocators-1.0 gstreamer-app-1.0"
if ! pkg-config --atleast-version=1.24 gstreamer-base-1.0 2>/dev/null || ! pkg-config --exists $mods; then
  echo "SKIP yutube plane sink: GStreamer 1.24+ development files missing"; exit 0
fi
work="$(mktemp -d /var/tmp/yutube-plane-sink.XXXXXX)"
trap 'rm -rf "$work"' EXIT
# shellcheck disable=SC2086
if ! cc -O1 -Wall -Werror -o "$work/test" "$here/tests/yutube-plane-sink-test.c" \
     "$here/apps/yutube/gst/gstyutubeplane.c" $(pkg-config --cflags --libs $mods) 2>"$work/build.log"; then
  echo "FAIL yutube plane sink: build"; cat "$work/build.log"; exit 1
fi
if TMPDIR="$work" "$work/test"; then
  echo "ok   yutube plane sink counts every frame it does not show"
else
  echo "FAIL yutube plane sink"; exit 1
fi
