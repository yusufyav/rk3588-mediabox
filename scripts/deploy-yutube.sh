#!/usr/bin/env bash
#
# Install MediaBox YuTube on the appliance, and nothing else of the product.
#
#   scripts/deploy-yutube.sh          build (scripts/build-yutube.sh) if there
#                                     is no tarball, then install
#   scripts/deploy-yutube.sh --built  install build/yutube as it is
#   scripts/deploy-yutube.sh --from-deploy
#                                     as deploy-mediabox-v3.sh's step: build if
#                                     needed, install, and leave mediaboxd-rs to
#                                     that script, which restarts it in order
#
# Puts /opt/rk3588-mediabox/yutube in place by rename (the previous tree is
# kept as yutube.previous until the next install), the launcher and the
# unit, and the application table, then restarts mediaboxd-rs so the home
# screen offers YuTube. The unit is not enabled: mediaboxd-rs starts it.
# deploy-mediabox-v3.sh runs this as its YuTube step.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=env.sh
source "$here/scripts/env.sh"
prefix="$MEDIABOX_PREFIX"
sh_() { mediabox_ssh "$@"; }
cp_() { mediabox_scp "$@"; }
say() { printf '\n== %s\n' "$*"; }

mode="${1:-}"
tarball="$here/build/yutube/mediabox-yutube-aarch64.tar.xz"
if [ "$mode" != --built ] || [ ! -e "$tarball" ]; then
  "$here/scripts/build-yutube.sh"
fi
( cd "${tarball%/*}" && sha256sum -c --quiet "${tarball##*/}.sha256" )

if [ "$(sh_ "systemctl is-active mediabox-yutube.service" 2>/dev/null || true)" = active ]; then
  echo "YuTube is on the television; not replacing it under the viewer" >&2
  exit 1
fi

say "YuTube tree -> $prefix/yutube"
cp_ "$tarball" "$MEDIABOX_TARGET:/var/tmp/mediabox-yutube.tar.xz"
sum="$(cut -c1-64 "$tarball.sha256")"
sh_ "set -e
  echo '$sum  /var/tmp/mediabox-yutube.tar.xz' | sha256sum -c --quiet
  rm -rf $prefix/yutube.new && mkdir -p $prefix/yutube.new
  tar -C $prefix/yutube.new -xJf /var/tmp/mediabox-yutube.tar.xz --strip-components=4 ./opt/rk3588-mediabox/yutube
  rm -f /var/tmp/mediabox-yutube.tar.xz
  rm -rf $prefix/yutube.previous
  if [ -d $prefix/yutube ]; then mv $prefix/yutube $prefix/yutube.previous; fi
  mv $prefix/yutube.new $prefix/yutube"

say "launcher, unit, application table"
cp_ "$here/packaging/mediabox-yutube" "$here/packaging/mediabox-handback" "$MEDIABOX_TARGET:/var/tmp/"
cp_ "$here/packaging/systemd/mediabox-yutube.service" "$MEDIABOX_TARGET:/etc/systemd/system/"
cp_ "$here/config/mediabox-applications.json" "$MEDIABOX_TARGET:/var/tmp/mediabox-applications.json"
sh_ "set -e
  install -m 0755 /var/tmp/mediabox-yutube $prefix/bin/mediabox-yutube
  install -m 0755 /var/tmp/mediabox-handback $prefix/bin/mediabox-handback
  install -m 0644 /var/tmp/mediabox-applications.json /etc/mediabox-applications.json
  rm -f /var/tmp/mediabox-yutube /var/tmp/mediabox-handback /var/tmp/mediabox-applications.json
  systemctl daemon-reload"
[ "$mode" = --from-deploy ] && exit 0
sh_ "systemctl restart mediaboxd-rs.service"

say "check"
sh_ "set -e
  test -x $prefix/yutube/bin/yutube-desktop
  test -x $prefix/yutube/runtime/usr/bin/weston
  systemctl cat mediabox-yutube.service >/dev/null
  q='{\"command\":\"applications\"}'
  for i in \$(seq 40); do
    curl -fsS -m 2 -X POST -H 'Content-Type: application/json' --data \"\$q\" http://127.0.0.1:8787/v1/control 2>/dev/null \\
      | grep -o '\"id\":\"yutube\",\"installed\":true[^}]*' && exit 0
    sleep 0.5
  done
  echo 'the control plane does not list YuTube as installed' >&2; exit 1"
