#!/usr/bin/env bash
#
# `deploy-mediabox-v3.sh --only`'s appliance half (scripts/deploy-only-install.sh),
# the stage it installs from (scripts/deploy-only-stage.sh) and the rollback it
# writes, run for real on a scratch prefix with a stub systemctl and a stub
# /proc: nothing here touches a device or a service.
#
# The stub systemctl keeps each unit's state in a file; a restart starts a
# new "process" whose /proc/<pid>/exe is a copy of the program its unit runs
# at that moment -- the inode it would run -- or, told so, a stale binary,
# or it fails. Where a scenario has unit files, daemon-reload loads them as
# systemd does: the vendor directory first, /etc over it, a link to
# /dev/null a mask; a unit that is not loaded cannot be restarted.
#
# SH picks the shell the script runs under (default sh), as the appliance
# runs it with `sh install.sh`.
set -uo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
script="${ONLY_INSTALL:-$here/scripts/deploy-only-install.sh}"
read -r -a shell <<<"${SH:-sh}"
failures=0

report() { printf 'FAIL %s\n' "$*"; failures=$((failures + 1)); }
okay()   { printf 'ok   %s\n' "$*"; }
check()  { if eval "$2"; then okay "$1"; else report "$1"; fi; }

work="$(mktemp -d "${TMPDIR:-/tmp}/mediabox-deploy-only-XXXXXX")"
trap '[ -n "${KEEP:-}" ] || { chmod -R u+w "$work" 2>/dev/null; rm -rf "$work"; }' EXIT

stubs="$work/stubs"
mkdir -p "$stubs"
cat >"$stubs/systemctl" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"$STATE/systemctl.log"
case "$1" in
  is-active)
    [ "$2" = --quiet ] && shift
    [ "$(cat "$STATE/$2.state" 2>/dev/null)" = active ]
    ;;
  restart)
    unit=$2
    [ -e "$STATE/$unit.fail" ] && exit 1
    if [ -d "$STATE/loaded" ] && [ ! -f "$STATE/loaded/$unit" ]; then
      echo "Unit $unit not found or masked." >&2
      exit 5
    fi
    pid=$(($(cat "$STATE/pidseq" 2>/dev/null || echo 100) + 1))
    echo "$pid" >"$STATE/pidseq"
    echo active >"$STATE/$unit.state"
    echo "$pid" >"$STATE/$unit.pid"
    mkdir -p "$PROC/$pid"
    if [ -e "$STATE/$unit.stale" ]; then
      cp "$STATE/$unit.stale" "$PROC/$pid/exe"
    elif [ -f "$STATE/loaded/$unit" ]; then
      cp "$(sed -n 's/^ExecStart=\([^ ]*\).*/\1/p' "$STATE/loaded/$unit")" "$PROC/$pid/exe"
    else
      cp "$(cat "$STATE/$unit.exec")" "$PROC/$pid/exe"
    fi
    ;;
  stop)
    echo inactive >"$STATE/$2.state"
    ;;
  daemon-reload)
    [ -e "$STATE/daemon-reload.fail" ] && exit 1
    # Something else run while this install or rollback holds the lock.
    if [ -e "$STATE/on-reload" ]; then
      mv "$STATE/on-reload" "$STATE/on-reload.ran"
      sh "$STATE/on-reload.ran"
    fi
    rm -rf "$STATE/loaded"
    mkdir -p "$STATE/loaded"
    for f in "$VENDORDIR"/* "$UNITDIR"/*; do
      [ -e "$f" ] || [ -L "$f" ] || continue
      n=$(basename "$f")
      rm -f "$STATE/loaded/$n" "$STATE/loaded/$n.masked"
      if [ -L "$f" ] && [ "$(readlink "$f")" = /dev/null ]; then
        : >"$STATE/loaded/$n.masked"
      else
        cp "$f" "$STATE/loaded/$n"
      fi
    done
    ;;
  show)
    # show -p <property> --value <unit>
    case "$3" in
      MainPID) cat "$STATE/$5.pid" 2>/dev/null || echo 0 ;;
      LoadState)
        if [ -e "$STATE/loaded/$5.masked" ]; then echo masked
        elif [ -f "$STATE/loaded/$5" ]; then echo loaded
        elif [ ! -d "$STATE/loaded" ] && [ -e "$STATE/$5.exec" ]; then echo loaded
        else echo not-found; fi ;;
      *) exit 2 ;;
    esac
    ;;
  *) exit 2 ;;
esac
EOF
# `install` that writes something else, when told to: the copy on disk is
# not what was built.
cat >"$stubs/install" <<'EOF'
#!/bin/sh
if [ -e "$STATE/install.corrupt" ]; then
  for last; do :; done
  echo corrupt >"$last"
  exit 0
fi
exec /usr/bin/env -u STATE "$REAL_INSTALL" "$@"
EOF
chmod +x "$stubs/systemctl" "$stubs/install"
export REAL_INSTALL
REAL_INSTALL="$(command -v install)"

# A fresh appliance: <prefix>/bin with `old` binaries, units whose state and
# ExecStart are given, and a private stage of `new` binaries with their sums.
#   scenario <name> "<bin>..." "<installed-before>..." "<unit>=<bin>:<state>..."
scenario() {
  W="$work/$1"
  export STATE="$W/state" PROC="$W/proc" UNITDIR="$W/units" VENDORDIR="$W/vendor"
  prefix="$W/prefix"
  stage="$W/stage"
  mkdir -p "$STATE" "$PROC" "$prefix/bin" "$UNITDIR" "$VENDORDIR"
  mkdir -m 0700 "$stage"
  for b in $2; do
    printf 'new %s\n' "$b" >"$stage/$b"
  done
  for b in $3; do
    printf 'old %s\n' "$b" >"$prefix/bin/$b"
    chmod 0755 "$prefix/bin/$b"
  done
  units=()
  for spec in $4; do
    pair=${spec%%:*}
    unit=${pair%%=*}
    echo "${spec##*:}" >"$STATE/$unit.state"
    echo "$prefix/bin/${pair#*=}" >"$STATE/$unit.exec"
    units+=("$pair")
  done
  [ -z "$2" ] || (cd "$stage" && sha256sum $2 >SHA256SUMS)
  cp "$script" "$stage/install.sh"
}
# The worker's unit in the stage, running <prefix>/bin/mediabox-media-worker.
stage_unit() {
  mkdir -m 0700 -p "$stage/units"
  printf '[Service]\nExecStart=%s --port 8790\n' "$prefix/bin/mediabox-media-worker" >"$stage/units/mediabox-media-worker.service"
  (cd "$stage/units" && sha256sum mediabox-media-worker.service >SHA256SUMS)
}
# The interpreter the worker's unit ran before, in <dir>.
python_unit() {
  printf 'python3\n' >"$W/python3"
  printf '[Service]\nExecStart=%s -m media.server --port 8790\n' "$W/python3" >"$1/mediabox-media-worker.service"
  cp "$1/mediabox-media-worker.service" "$W/python.unit"
}

run_install() {
  PATH="$stubs:$PATH" MEDIABOX_ONLY_PROC="$PROC" MEDIABOX_ONLY_SETTLE=0 MEDIABOX_ONLY_UNIT_DIR="$UNITDIR" \
    MEDIABOX_ONLY_LOCK="$W/lock" "${shell[@]}" "$stage/install.sh" "$prefix" "${units[@]}" >"$W/out" 2>"$W/err"
}
rollback_dir() { ls -d "$prefix"/rollback/only-* 2>/dev/null | head -1; }
run_rollback() {
  PATH="$stubs:$PATH" "${shell[@]}" "$(rollback_dir)/rollback.sh" >"$W/rb.out" 2>"$W/rb.err"
}
sha() { sha256sum "$1" | cut -d' ' -f1; }
restarts() { { cat "$STATE/systemctl.log" 2>/dev/null || true; } | grep -cx "restart $1" || true; }
running() { sha "$PROC/$(cat "$STATE/$1.pid")/exe"; }
reload() { PATH="$stubs:$PATH" systemctl daemon-reload; }
nothing_done() { # <bin> <old content or "absent">
  [ -z "$(rollback_dir)" ] && [ "$(restarts mediabox-media-worker.service)" = 0 ] &&
    if [ "$2" = absent ]; then [ ! -e "$prefix/bin/$1" ]; else [ "$(cat "$prefix/bin/$1")" = "$2" ]; fi
}

echo "-- an update of binaries that are there, their services running"
scenario update "mediabox-tv mediaboxd-rs" "mediabox-tv mediaboxd-rs" \
  "mediabox-tv-ui.service=mediabox-tv:active mediaboxd-rs.service=mediaboxd-rs:active"
run_install
status=$?
check "the install succeeds" '[ $status = 0 ]'
check "the new binaries are in place" \
  '[ "$(cat "$prefix/bin/mediabox-tv")" = "new mediabox-tv" ] && [ "$(cat "$prefix/bin/mediaboxd-rs")" = "new mediaboxd-rs" ]'
check "no .new file is left" '! ls -A "$prefix/bin" | grep -q "^\."'
R=$(rollback_dir)
check "the rollback keeps the binaries it replaced" \
  '[ "$(cat "$R/bin/mediabox-tv")" = "old mediabox-tv" ] && [ ! -s "$R/absent" ]'
check "the rollback records each unit as it was" \
  'grep -qx "mediabox-tv-ui.service active mediabox-tv" "$R/units" && grep -qx "mediaboxd-rs.service active mediaboxd-rs" "$R/units"'
check "each running unit is restarted once" \
  '[ "$(restarts mediabox-tv-ui.service)" = 1 ] && [ "$(restarts mediaboxd-rs.service)" = 1 ]'
check "each process is checked by its full sha256" \
  'grep -q "mediabox-tv-ui.service active, pid [0-9]*, running mediabox-tv $(sha "$stage/mediabox-tv")$" "$W/out"'
check "the rollback command is said" 'grep -qx "rollback: sh $R/rollback.sh" "$W/out"'
run_rollback
status=$?
check "the rollback succeeds" '[ $status = 0 ]'
check "the rollback puts the old binaries back" \
  '[ "$(cat "$prefix/bin/mediabox-tv")" = "old mediabox-tv" ] && [ "$(cat "$prefix/bin/mediaboxd-rs")" = "old mediaboxd-rs" ]'
check "the rollback replaces by rename and leaves nothing behind" '! ls -A "$prefix/bin" | grep -q "^\."'
check "the rollback restarts the units that were running" \
  '[ "$(restarts mediabox-tv-ui.service)" = 2 ] && [ "$(restarts mediaboxd-rs.service)" = 2 ]'

echo "-- a first install of a binary that was not there, its service stopped"
scenario first "mediabox-dvb mediabox-display-observer" "" \
  "mediabox-display-observer.service=mediabox-display-observer:inactive"
run_install
status=$?
check "the install succeeds" '[ $status = 0 ]'
R=$(rollback_dir)
check "nothing to keep is no error, and both are noted as new" \
  '[ ! -s "$R/SHA256SUMS" ] && grep -qx mediabox-dvb "$R/absent" && grep -qx mediabox-display-observer "$R/absent"'
check "the new binaries are in place" '[ "$(cat "$prefix/bin/mediabox-dvb")" = "new mediabox-dvb" ]'
check "a service that was stopped is not started" \
  '[ "$(restarts mediabox-display-observer.service)" = 0 ] && grep -q "mediabox-display-observer.service is not running; not started" "$W/out"'
run_rollback
status=$?
check "the rollback of a first install succeeds" '[ $status = 0 ]'
check "the rollback removes what the install added" \
  '[ ! -e "$prefix/bin/mediabox-dvb" ] && [ ! -e "$prefix/bin/mediabox-display-observer" ]'
check "and starts nothing" \
  '[ "$(cat "$STATE/mediabox-display-observer.service.state")" = inactive ] && [ "$(restarts mediabox-display-observer.service)" = 0 ]'

echo "-- the interface not running: not started, by the install or its rollback"
scenario idle "mediabox-tv" "mediabox-tv" "mediabox-tv-ui.service=mediabox-tv:inactive"
run_install
status=$?
check "the install succeeds" '[ $status = 0 ]'
check "the interface is not started" \
  '[ "$(restarts mediabox-tv-ui.service)" = 0 ] && [ "$(cat "$STATE/mediabox-tv-ui.service.state")" = inactive ]'
check "it is said" 'grep -q "mediabox-tv-ui.service is not running; not started" "$W/out"'
check "the rollback records it stopped" 'grep -qx "mediabox-tv-ui.service inactive mediabox-tv" "$(rollback_dir)/units"'
run_rollback
status=$?
check "the rollback succeeds" '[ $status = 0 ]'
check "the rollback does not start it either" \
  '[ "$(restarts mediabox-tv-ui.service)" = 0 ] && [ "$(cat "$STATE/mediabox-tv-ui.service.state")" = inactive ]'
check "and says so" 'grep -q "mediabox-tv-ui.service left stopped" "$W/rb.out"'

echo "-- a stopped service started by something else since is restarted onto what was put back"
scenario stopped "mediaboxd-rs" "mediaboxd-rs" "mediaboxd-rs.service=mediaboxd-rs:inactive"
run_install
check "the install does not start it" '[ "$(restarts mediaboxd-rs.service)" = 0 ]'
echo active >"$STATE/mediaboxd-rs.service.state"
run_rollback
check "the rollback restarts it, now running the old binary" \
  '[ "$(restarts mediaboxd-rs.service)" = 1 ] && [ "$(running mediaboxd-rs.service)" = "$(sha "$prefix/bin/mediaboxd-rs")" ] && [ "$(cat "$prefix/bin/mediaboxd-rs")" = "old mediaboxd-rs" ]'

echo "-- a restart that fails"
scenario restart-fails "mediaboxd-rs" "mediaboxd-rs" "mediaboxd-rs.service=mediaboxd-rs:active"
touch "$STATE/mediaboxd-rs.service.fail"
run_install
status=$?
R=$(rollback_dir)
check "the install fails" '[ $status != 0 ]'
check "it says which unit, and the rollback command" \
  'grep -q "mediaboxd-rs.service did not restart" "$W/err" && grep -qx "rollback: sh $R/rollback.sh" "$W/err"'
rm "$STATE/mediaboxd-rs.service.fail"
echo failed >"$STATE/mediaboxd-rs.service.state"
run_rollback
check "the rollback restores the binary and restarts the unit that was running" \
  '[ "$(cat "$prefix/bin/mediaboxd-rs")" = "old mediaboxd-rs" ] && [ "$(cat "$STATE/mediaboxd-rs.service.state")" = active ]'

echo "-- a process that does not run what was installed"
scenario stale "mediabox-tv" "mediabox-tv" "mediabox-tv-ui.service=mediabox-tv:active"
printf 'old mediabox-tv\n' >"$STATE/mediabox-tv-ui.service.stale"
run_install
status=$?
check "the install fails" '[ $status != 0 ]'
check "it names the unit and both sums, and the rollback command" \
  'grep -q "mediabox-tv-ui.service (pid [0-9]*) runs $(printf "old mediabox-tv\n" | sha256sum | cut -d" " -f1), not the installed mediabox-tv $(sha "$stage/mediabox-tv")" "$W/err" && grep -q "^rollback: sh " "$W/err"'

echo "-- a copy on disk that is not what was built"
scenario corrupt "mediabox-tv" "mediabox-tv" "mediabox-tv-ui.service=mediabox-tv:active"
touch "$STATE/install.corrupt"
run_install
status=$?
rm "$STATE/install.corrupt"
check "the install fails" '[ $status != 0 ]'
check "before any restart" '[ "$(restarts mediabox-tv-ui.service)" = 0 ]'
check "with the rollback command" \
  'grep -q "differ from the ones built" "$W/err" && grep -q "^rollback: sh " "$W/err"'

echo "-- binaries that are not the ones built"
scenario unbuilt "mediabox-tv" "mediabox-tv" "mediabox-tv-ui.service=mediabox-tv:active"
printf 'tampered\n' >"$stage/mediabox-tv"
run_install
status=$?
check "nothing is done at all" \
  '[ $status != 0 ] && [ -z "$(rollback_dir)" ] && [ "$(cat "$prefix/bin/mediabox-tv")" = "old mediabox-tv" ] && [ "$(restarts mediabox-tv-ui.service)" = 0 ]'

echo "-- two installs in the same second keep two rollbacks"
scenario twice "mediaboxd-rs" "mediaboxd-rs" "mediaboxd-rs.service=mediaboxd-rs:active"
run_install
run_install
check "each has its own" '[ "$(ls -d "$prefix"/rollback/only-* | wc -l)" = 2 ]'

echo "-- a binary that comes with its unit: the media worker, from Python"
scenario unit "mediabox-media-worker" "" "mediabox-media-worker.service=mediabox-media-worker:active"
python_unit "$UNITDIR"
reload
old_unit="$(sha "$UNITDIR/mediabox-media-worker.service")"
stage_unit
run_install
status=$?
R=$(rollback_dir)
check "the install succeeds" '[ $status = 0 ]'
check "the unit file is the shipped one, put in by rename" \
  '[ "$(sha "$UNITDIR/mediabox-media-worker.service")" = "$(sha "$stage/units/mediabox-media-worker.service")" ] && ! ls -A "$UNITDIR" | grep -q "^\."'
check "systemd reloads the units before the restart" \
  'grep -nx -e daemon-reload -e "restart mediabox-media-worker.service" "$STATE/systemctl.log" | tail -2 | cut -d: -f2 | paste -sd" " | grep -qx "daemon-reload restart mediabox-media-worker.service"'
check "the process runs the new binary, not the interpreter" \
  'grep -q "mediabox-media-worker.service active, pid [0-9]*, running mediabox-media-worker $(sha "$stage/mediabox-media-worker")$" "$W/out"'
check "the rollback keeps the unit it replaced" \
  '[ "$(sha "$R/systemd/mediabox-media-worker.service")" = "$old_unit" ] && [ ! -s "$R/systemd/absent" ]'
run_rollback
status=$?
check "the rollback succeeds" '[ $status = 0 ]'
check "the rollback puts the old unit back and removes the binary" \
  '[ "$(sha "$UNITDIR/mediabox-media-worker.service")" = "$old_unit" ] && [ ! -e "$prefix/bin/mediabox-media-worker" ]'
check "and the restarted unit runs the interpreter again" \
  '[ "$(running mediabox-media-worker.service)" = "$(sha "$W/python3")" ]'

echo "-- a damaged copy in the rollback changes nothing at all"
for damaged in unit binary; do
  scenario "damaged-$damaged" "mediabox-media-worker" "mediabox-media-worker" \
    "mediabox-media-worker.service=mediabox-media-worker:active"
  python_unit "$UNITDIR"
  reload
  stage_unit
  run_install
  R=$(rollback_dir)
  case $damaged in
    unit) echo tampered >>"$R/systemd/mediabox-media-worker.service" ;;
    binary) echo tampered >>"$R/bin/mediabox-media-worker" ;;
  esac
  before_bin="$(sha "$prefix/bin/mediabox-media-worker")"
  before_unit="$(sha "$UNITDIR/mediabox-media-worker.service")"
  run_rollback
  status=$?
  check "a damaged $damaged copy: refused, binary and unit untouched, nothing restarted" \
    '[ $status != 0 ] && grep -q "nothing changed" "$W/rb.err" && [ "$(sha "$prefix/bin/mediabox-media-worker")" = "$before_bin" ] && [ "$(sha "$UNITDIR/mediabox-media-worker.service")" = "$before_unit" ] && [ "$(restarts mediabox-media-worker.service)" = 1 ]'
done

echo "-- a masked unit stays masked, and is not started"
scenario masked "mediabox-media-worker" "" "mediabox-media-worker.service=mediabox-media-worker:inactive"
ln -s /dev/null "$UNITDIR/mediabox-media-worker.service"
reload
stage_unit
run_install
status=$?
R=$(rollback_dir)
check "the install succeeds and does not start it" \
  '[ $status = 0 ] && [ "$(restarts mediabox-media-worker.service)" = 0 ]'
check "the rollback saves the mask as a link" '[ "$(readlink "$R/systemd/mediabox-media-worker.service")" = /dev/null ]'
run_rollback
status=$?
check "the rollback puts the mask back as a link and starts nothing" \
  '[ $status = 0 ] && [ "$(readlink "$UNITDIR/mediabox-media-worker.service")" = /dev/null ] && [ "$(restarts mediabox-media-worker.service)" = 0 ] && grep -q "its unit is masked now" "$W/rb.out"'

scenario bad-mask "mediabox-media-worker" "" "mediabox-media-worker.service=mediabox-media-worker:inactive"
ln -s /dev/null "$UNITDIR/mediabox-media-worker.service"
reload
stage_unit
run_install
R=$(rollback_dir)
ln -sfn /dev/zero "$R/systemd/mediabox-media-worker.service"
before="$(sha "$prefix/bin/mediabox-media-worker") $(sha "$UNITDIR/mediabox-media-worker.service") $(wc -l <"$STATE/systemctl.log")"
run_rollback
status=$?
after="$(sha "$prefix/bin/mediabox-media-worker") $(sha "$UNITDIR/mediabox-media-worker.service") $(wc -l <"$STATE/systemctl.log")"
check "a changed saved mask target is refused before touching files or services" \
  '[ $status != 0 ] && grep -q "nothing changed" "$W/rb.err" && [ "$before" = "$after" ] && [ "$(cat "$STATE/mediabox-media-worker.service.state")" = inactive ]'

scenario binary-link "mediaboxctl" "" ""
printf 'previous control client\n' >"$prefix/old-client"
ln -s ../old-client "$prefix/bin/mediaboxctl"
run_install
status=$?
check "the installer replaces an existing binary symlink with the staged file" \
  '[ $status = 0 ] && [ ! -L "$prefix/bin/mediaboxctl" ] && [ "$(sha "$prefix/bin/mediaboxctl")" = "$(sha "$stage/mediaboxctl")" ]'
run_rollback
status=$?
check "rollback restores the binary symlink and its original relative target" \
  '[ $status = 0 ] && [ "$(readlink "$prefix/bin/mediaboxctl")" = ../old-client ] && [ "$(sha "$prefix/bin/mediaboxctl")" = "$(sha "$prefix/old-client")" ]'

echo "-- a vendor unit under /etc's: the rollback goes back to the vendor's"
scenario vendor "mediabox-media-worker" "" "mediabox-media-worker.service=mediabox-media-worker:active"
python_unit "$VENDORDIR"
reload
stage_unit
run_install
status=$?
check "the install puts an /etc unit over the vendor's and runs the new binary" \
  '[ $status = 0 ] && [ "$(running mediabox-media-worker.service)" = "$(sha "$stage/mediabox-media-worker")" ] && grep -qx mediabox-media-worker.service "$(rollback_dir)/systemd/absent"'
run_rollback
status=$?
check "the rollback removes the /etc unit and runs the vendor's again" \
  '[ $status = 0 ] && [ ! -e "$UNITDIR/mediabox-media-worker.service" ] && [ -e "$VENDORDIR/mediabox-media-worker.service" ] && [ "$(running mediabox-media-worker.service)" = "$(sha "$W/python3")" ]'

echo "-- a unit the install added and started (the full deploy): stopped, removed, not restarted"
scenario fresh "mediabox-media-worker" "" "mediabox-media-worker.service=mediabox-media-worker:inactive"
reload
stage_unit
MEDIABOX_ONLY_START=1 run_install
status=$?
R=$(rollback_dir)
check "the install starts it and checks what it runs" \
  '[ $status = 0 ] && [ "$(running mediabox-media-worker.service)" = "$(sha "$stage/mediabox-media-worker")" ] && grep -qx mediabox-media-worker.service "$R/started"'
run_rollback
status=$?
check "the rollback stops it, removes binary and unit, and does not restart it" \
  '[ $status = 0 ] && [ "$(cat "$STATE/mediabox-media-worker.service.state")" = inactive ] && [ ! -e "$UNITDIR/mediabox-media-worker.service" ] && [ ! -e "$prefix/bin/mediabox-media-worker" ] && [ "$(restarts mediabox-media-worker.service)" = 1 ] && grep -q "stopped: the install had started it" "$W/rb.out"'

scenario lost-start "mediabox-media-worker" "" "mediabox-media-worker.service=mediabox-media-worker:inactive"
reload
stage_unit
MEDIABOX_ONLY_START=1 run_install
R=$(rollback_dir)
: >"$R/started"
before="$(sha "$prefix/bin/mediabox-media-worker") $(sha "$UNITDIR/mediabox-media-worker.service") $(wc -l <"$STATE/systemctl.log")"
run_rollback
status=$?
after="$(sha "$prefix/bin/mediabox-media-worker") $(sha "$UNITDIR/mediabox-media-worker.service") $(wc -l <"$STATE/systemctl.log")"
check "a missing start record is refused before touching files or the active service" \
  '[ $status != 0 ] && grep -q "nothing changed" "$W/rb.err" && [ "$before" = "$after" ] && [ "$(cat "$STATE/mediabox-media-worker.service.state")" = active ]'

echo "-- a unit that cannot be written, and a reload that fails: the rollback recovers"
if [ "$(id -u)" = 0 ]; then
  okay "unit write failure: skipped as root (a read-only directory does not stop root)"
else
  scenario unwritable "mediabox-media-worker" "" "mediabox-media-worker.service=mediabox-media-worker:active"
  python_unit "$UNITDIR"
  reload
  old_unit="$(sha "$UNITDIR/mediabox-media-worker.service")"
  stage_unit
  chmod 0555 "$UNITDIR"
  run_install
  status=$?
  chmod 0755 "$UNITDIR"
  check "a unit that cannot be written fails the install with the rollback command" \
    '[ $status != 0 ] && grep -q "could not be copied into" "$W/err" && grep -q "^rollback: sh " "$W/err"'
  run_rollback
  status=$?
  check "and the rollback leaves the old unit, removes the binary, runs the interpreter" \
    '[ $status = 0 ] && [ "$(sha "$UNITDIR/mediabox-media-worker.service")" = "$old_unit" ] && [ ! -e "$prefix/bin/mediabox-media-worker" ] && [ "$(running mediabox-media-worker.service)" = "$(sha "$W/python3")" ]'
fi
scenario reload-fails "mediabox-media-worker" "" "mediabox-media-worker.service=mediabox-media-worker:active"
python_unit "$UNITDIR"
reload
stage_unit
touch "$STATE/daemon-reload.fail"
run_install
status=$?
rm "$STATE/daemon-reload.fail"
check "a reload that fails stops the install before any restart" \
  '[ $status != 0 ] && grep -q "did not reload" "$W/err" && [ "$(restarts mediabox-media-worker.service)" = 0 ]'
run_rollback
status=$?
check "and the rollback reloads the old unit and runs the interpreter" \
  '[ $status = 0 ] && [ "$(running mediabox-media-worker.service)" = "$(sha "$W/python3")" ]'

echo "-- manifests and stages that are not what a deploy makes: nothing is done"
worker_pair="mediabox-media-worker.service=mediabox-media-worker:active"
attack() { # <name> <setup...>: a worker stage with one thing wrong
  scenario "attack-$1" "mediabox-media-worker" "" "$worker_pair"
  python_unit "$UNITDIR"
  reload
  stage_unit
  shift
  eval "$@"
  run_install
  status=$?
}
attack traversal 'printf "x\n" >"$W/evil"; (cd "$stage" && sha256sum ../evil >>SHA256SUMS)'
check "a name with a path in it" '[ $status != 0 ] && grep -q "not a plain name" "$W/err" && nothing_done mediabox-media-worker absent && [ ! -e "$prefix/evil" ]'
attack unknown 'printf "x\n" >"$stage/evil"; (cd "$stage" && sha256sum evil >>SHA256SUMS)'
check "a name that is not one of the product's binaries" '[ $status != 0 ] && grep -q "not one of the product" "$W/err" && nothing_done mediabox-media-worker absent'
attack duplicate '(cd "$stage" && sha256sum mediabox-media-worker >>SHA256SUMS)'
check "a name listed twice" '[ $status != 0 ] && grep -q "listed twice" "$W/err" && nothing_done mediabox-media-worker absent'
attack symlink 'printf "new mediabox-media-worker\n" >"$W/elsewhere"; rm "$stage/mediabox-media-worker"; ln -s "$W/elsewhere" "$stage/mediabox-media-worker"'
check "a staged file that is a symbolic link" '[ $status != 0 ] && grep -q "not a regular file" "$W/err" && nothing_done mediabox-media-worker absent'
attack unlisted 'printf "x\n" >"$stage/extra"'
check "a file in the stage no manifest lists" '[ $status != 0 ] && grep -q "in no manifest" "$W/err" && nothing_done mediabox-media-worker absent'
attack execstart 'sed -i "s|^ExecStart=[^ ]*|ExecStart=/bin/sh|" "$stage/units/mediabox-media-worker.service"; (cd "$stage/units" && sha256sum mediabox-media-worker.service >SHA256SUMS)'
check "a unit that runs another program" '[ $status != 0 ] && grep -q "runs ./bin/sh." "$W/err" && nothing_done mediabox-media-worker absent'
attack unnamed 'units=()'
check "a unit no argument names" '[ $status != 0 ] && grep -q "named by no" "$W/err" && nothing_done mediabox-media-worker absent'
attack pairing 'units=("mediaboxd-rs.service=mediabox-media-worker")'
check "a binary paired with another binary's unit" '[ $status != 0 ] && grep -q "is not run by" "$W/err" && nothing_done mediabox-media-worker absent'
attack writable 'chmod 0777 "$stage"'
check "a stage others can write" '[ $status != 0 ] && grep -q "writable by group or others" "$W/err" && nothing_done mediabox-media-worker absent'
attack unitsum 'echo tampered >>"$stage/units/mediabox-media-worker.service"'
check "a unit that is not the one shipped" '[ $status != 0 ] && nothing_done mediabox-media-worker absent && grep -qx "ExecStart=$W/python3 -m media.server --port 8790" "$UNITDIR/mediabox-media-worker.service"'
attack locked 'exec 8>"$W/lock"; flock -n 8'
exec 8>&-
check "a second install while one runs" '[ $status != 0 ] && grep -q "another install is running" "$W/err" && nothing_done mediabox-media-worker absent'

echo "-- a worker stage without all three of binary, unit and service: nothing is done"
attack nounits 'rm -rf "$stage/units"'
check "the worker binary without units/" '[ $status != 0 ] && grep -q "comes with its unit" "$W/err" && nothing_done mediabox-media-worker absent && [ "$(sha "$UNITDIR/mediabox-media-worker.service")" = "$(sha "$W/python.unit")" ]'
attack nounitsum 'rm "$stage/units/SHA256SUMS" "$stage/units/mediabox-media-worker.service"'
check "the worker binary, units/ without a unit manifest" '[ $status != 0 ] && nothing_done mediabox-media-worker absent && [ "$(sha "$UNITDIR/mediabox-media-worker.service")" = "$(sha "$W/python.unit")" ]'
attack nounitsnoarg 'rm -rf "$stage/units"; units=()'
check "the worker binary alone, no unit and no service" '[ $status != 0 ] && grep -q "comes with its unit" "$W/err" && nothing_done mediabox-media-worker absent'
attack nobinary 'printf "new mediaboxctl\n" >"$stage/mediaboxctl"; rm "$stage/mediabox-media-worker"; (cd "$stage" && sha256sum mediaboxctl >SHA256SUMS); units=()'
check "the worker unit without its binary" '[ $status != 0 ] && grep -q "units/mediabox-media-worker.service" "$W/err" && [ -z "$(rollback_dir)" ] && [ ! -e "$prefix/bin/mediaboxctl" ] && [ "$(sha "$UNITDIR/mediabox-media-worker.service")" = "$(sha "$W/python.unit")" ]'
attack twicepair 'units=("mediabox-media-worker.service=mediabox-media-worker" "mediabox-media-worker.service=mediabox-media-worker")'
check "the worker's service named twice" '[ $status != 0 ] && grep -q "named twice" "$W/err" && nothing_done mediabox-media-worker absent'
attack wrongpair 'units=("mediabox-media-worker.service=mediaboxd-rs")'
check "the worker's service paired with another binary" '[ $status != 0 ] && nothing_done mediabox-media-worker absent'

echo "-- a rollback whose records are not all there: refused before anything changes"
# The worker over a worker, with mediaboxctl beside it: both kept, the unit kept.
damage() { # <name> <setup...>
  scenario "records-$1" "mediabox-media-worker mediaboxctl" "mediabox-media-worker mediaboxctl" \
    "mediabox-media-worker.service=mediabox-media-worker:active"
  python_unit "$UNITDIR"
  reload
  stage_unit
  run_install
  R=$(rollback_dir)
  shift
  eval "$@"
  before="$(sha "$prefix/bin/mediabox-media-worker") $(sha "$prefix/bin/mediaboxctl") $(sha "$UNITDIR/mediabox-media-worker.service") $(wc -l <"$STATE/systemctl.log")"
  run_rollback
  status=$?
  after="$(sha "$prefix/bin/mediabox-media-worker") $(sha "$prefix/bin/mediaboxctl") $(sha "$UNITDIR/mediabox-media-worker.service") $(wc -l <"$STATE/systemctl.log")"
}
unchanged() { [ $status != 0 ] && grep -q "nothing changed" "$W/rb.err" && [ "$before" = "$after" ] && ! ls -A "$prefix/bin" "$UNITDIR" | grep -q "^\."; }
damage binsums ': >"$R/SHA256SUMS"'
check "the binary manifest emptied" 'unchanged'
damage unitsums ': >"$R/systemd/SHA256SUMS"'
check "the unit manifest emptied" 'unchanged'
damage binline 'sed -i "/mediaboxctl/d" "$R/SHA256SUMS"'
check "one binary's line gone" 'unchanged'
damage binextra 'cp "$R/bin/mediaboxctl" "$R/bin/mediabox-dvb"; (cd "$R" && sha256sum bin/mediabox-dvb >>SHA256SUMS)'
check "a binary the install never kept" 'unchanged'
damage bindup '(cd "$R" && sha256sum bin/mediaboxctl >>SHA256SUMS)'
check "a binary kept twice" 'unchanged'
damage binabsent 'printf "mediaboxctl\n" >>"$R/absent"'
check "a kept binary also said absent" 'unchanged'
damage binfile 'rm "$R/bin/mediaboxctl"; sed -i "/mediaboxctl/d" "$R/SHA256SUMS"; printf "mediaboxctl\n" >>"$R/absent"'
check "a kept binary rewritten as absent everywhere but the inventory" 'unchanged'
damage noinventory 'rm "$R/inventory"'
check "the inventory gone" 'unchanged'
damage cutinventory 'sed -i "\$d" "$R/inventory"'
check "the inventory cut short" 'unchanged'
damage emptyinventory ': >"$R/inventory"'
check "the inventory emptied" 'unchanged'
damage units ': >"$R/units"'
check "the services' record emptied" 'unchanged'
damage started 'printf "mediabox-media-worker.service\n" >>"$R/started"'
check "a unit recorded as started that was running before" 'unchanged'
damage nolock 'rm "$R/lock"'
check "no lock recorded" 'unchanged'

echo "-- a rollback after a reboot: the lock lived in a tmpfs and is gone"
scenario rebooted "mediabox-media-worker" "mediabox-media-worker" "mediabox-media-worker.service=mediabox-media-worker:active"
python_unit "$UNITDIR"
reload
stage_unit
run_install
rm -f "$W/lock"
run_rollback
status=$?
check "the rollback takes a fresh lock and puts the old binary and unit back" \
  '[ $status = 0 ] && [ "$(cat "$prefix/bin/mediabox-media-worker")" = "old mediabox-media-worker" ] && [ "$(sha "$UNITDIR/mediabox-media-worker.service")" = "$(sha "$W/python.unit")" ]'

echo "-- installs and rollbacks take the same lock"
scenario lockrace "mediabox-media-worker" "mediabox-media-worker" "mediabox-media-worker.service=mediabox-media-worker:active"
python_unit "$UNITDIR"
reload
stage_unit
run_install
R1=$(rollback_dir)
# A second install, and the first one's rollback run while it holds the lock.
cat >"$STATE/on-reload" <<HOOK
PATH="$stubs:\$PATH" sh "$R1/rollback.sh" >"$W/race-rb.out" 2>"$W/race-rb.err"
echo \$? >"$W/race-rb.status"
HOOK
run_install
status=$?
check "the install that holds the lock succeeds" '[ $status = 0 ]'
check "a rollback run meanwhile is refused and changes nothing" \
  '[ "$(cat "$W/race-rb.status")" != 0 ] && grep -q "nothing changed" "$W/race-rb.err" && grep -q "another install or rollback" "$W/race-rb.err" && [ ! -s "$W/race-rb.out" ] && [ "$(cat "$prefix/bin/mediabox-media-worker")" = "new mediabox-media-worker" ]'
# A rollback, and an install run while it holds the lock.
cat >"$STATE/on-reload" <<HOOK
PATH="$stubs:\$PATH" MEDIABOX_ONLY_PROC="$PROC" MEDIABOX_ONLY_SETTLE=0 MEDIABOX_ONLY_UNIT_DIR="$UNITDIR" \
  MEDIABOX_ONLY_LOCK="$W/lock" sh "$stage/install.sh" "$prefix" mediabox-media-worker.service=mediabox-media-worker >"$W/race-in.out" 2>"$W/race-in.err"
echo \$? >"$W/race-in.status"
HOOK
rollbacks_before=$(ls -d "$prefix"/rollback/only-* | wc -l)
PATH="$stubs:$PATH" "${shell[@]}" "$R1/rollback.sh" >"$W/rb.out" 2>"$W/rb.err"
status=$?
check "the rollback that holds the lock succeeds" '[ $status = 0 ] && [ "$(cat "$prefix/bin/mediabox-media-worker")" = "old mediabox-media-worker" ]'
check "an install run meanwhile is refused and changes nothing" \
  '[ "$(cat "$W/race-in.status")" != 0 ] && grep -q "another install is running" "$W/race-in.err" && [ "$(ls -d "$prefix"/rollback/only-* | wc -l)" = "$rollbacks_before" ] && [ "$(sha "$UNITDIR/mediabox-media-worker.service")" = "$(sha "$W/python.unit")" ]'

echo "-- the stage a deploy makes (scripts/deploy-only-stage.sh), installed and rolled back"
scenario staged "" "" "mediabox-media-worker.service=mediabox-media-worker:inactive"
rm -rf "$stage"; mkdir "$stage"
printf 'built worker\n' >"$W/built-worker"
"$here/scripts/deploy-only-stage.sh" "$stage" "mediabox-media-worker=$W/built-worker" >"$W/stage.out" 2>&1
status=$?
check "the stage is made" '[ $status = 0 ]'
check "private: the stage and units/ are 0700" \
  '[ "$(stat -c %a "$stage")" = 700 ] && [ "$(stat -c %a "$stage/units")" = 700 ]'
check "it carries the built binary, the repository's unit and install.sh" \
  '[ "$(sha "$stage/mediabox-media-worker")" = "$(sha "$W/built-worker")" ] && cmp -s "$stage/units/mediabox-media-worker.service" "$here/packaging/systemd/mediabox-media-worker.service" && cmp -s "$stage/install.sh" "$script"'
check "and its manifests verify" \
  '(cd "$stage" && sha256sum -c --quiet SHA256SUMS) && (cd "$stage/units" && sha256sum -c --quiet SHA256SUMS)'
"$here/scripts/deploy-only-stage.sh" "$stage" "mediabox-media-worker=$W/built-worker" >/dev/null 2>&1
check "a stage that is not empty is refused" '[ $? != 0 ]'
"$here/scripts/deploy-only-stage.sh" "$W/fresh-$$" "evil=$W/built-worker" >/dev/null 2>&1
check "a name that is not the product's is refused" '[ $? != 0 ]'
# The repository's unit runs /opt/rk3588-mediabox/bin/...; here the prefix is
# a scratch directory, so the copy installed is pointed at it.
sed -i "s|/opt/rk3588-mediabox/bin/mediabox-media-worker|$prefix/bin/mediabox-media-worker|" "$stage/units/mediabox-media-worker.service"
(cd "$stage/units" && sha256sum mediabox-media-worker.service >SHA256SUMS)
reload
MEDIABOX_ONLY_START=1 run_install
status=$?
check "installed, started as the full deploy starts it, running the built binary" \
  '[ $status = 0 ] && [ "$(running mediabox-media-worker.service)" = "$(sha "$W/built-worker")" ]'
run_rollback
status=$?
check "and rolled back to nothing" \
  '[ $status = 0 ] && [ ! -e "$prefix/bin/mediabox-media-worker" ] && [ ! -e "$UNITDIR/mediabox-media-worker.service" ] && [ "$(cat "$STATE/mediabox-media-worker.service.state")" = inactive ]'

echo "-- the full deploy installs the worker only through that transaction"
deploy="$here/scripts/deploy-mediabox-v3.sh"
check "it calls only_install for the worker, starting it" \
  'grep -q "^only_install 1 \"mediabox-media-worker=\$worker_bin\"$" "$deploy"'
check "no other line of it puts the worker binary or its unit in place" \
  '! grep -vE "^\s*#" "$deploy" | grep -E "mediabox-media-worker(\.service)?" | grep -qE "install -m|cp_ |/etc/systemd/system/mediabox-media-worker|/var/tmp/mediabox-media-worker"'
check "--only goes through the same function" 'grep -q "^  only_install 0 \"\${specs\[@\]}\"$" "$deploy"'

if [ "$failures" -gt 0 ]; then
  echo "$failures check(s) failed"
  exit 1
fi
