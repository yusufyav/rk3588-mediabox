#!/bin/sh
#
# The appliance's half of `deploy-mediabox-v3.sh --only` (and of the full
# deploy's media worker step): puts some of the product's binaries, and the
# units that run them, in place as one transaction with a way back.
#
#   sh install.sh <prefix> [<unit>=<binary> ...]
#
# Run from the stage the deploy made (scripts/deploy-only-stage.sh): the
# binaries beside their SHA256SUMS, and optionally units/ with unit files and
# their own SHA256SUMS. Each <unit>=<binary> names a service and the binary
# its main process is; a binary no service runs is only installed.
#
# In order, and stopping at the first thing that is not so:
#   0. one install at a time (a lock), from a stage nobody else can write:
#      owned by this user, no group or other write, no symlinks;
#   1. the manifests are shaped right before anything is hashed: each line a
#      sha256 and a plain name this product ships, no name twice, each name a
#      regular file in the stage, nothing in the stage that is not listed, and
#      every unit file the unit of a binary installed here, run by that
#      binary at <prefix>/bin, and named by a <unit>=<binary> argument,
#      each unit once; the media worker's binary, its unit file and its
#      <unit>=<binary> all three or none;
#   2. the files are the ones that were built (sha256);
#   3. a rollback is written before anything is touched: each binary and
#      unit file replaced (a unit symlink, such as a mask, as the link it
#      was), each one that did not exist, and whether each unit was running,
#      with an inventory of all of it and the lock this install holds;
#   4. each binary and unit file goes in by rename, so nothing ever runs
#      half a file, and is checked on disk; then systemd reloads the units;
#   5. each unit that was running is restarted, and the process it runs is
#      checked, by its full sha256, to be the binary just installed. A unit
#      that was not running is not started -- unless MEDIABOX_ONLY_START=1,
#      which the full deploy sets for the media worker. The rollback records
#      the intended start before the install changes anything.
# Any failure says the rollback command to run. The rollback takes the same
# lock, and checks every record against the inventory and every copy it keeps
# before it changes anything.
#
# MEDIABOX_ONLY_PROC, MEDIABOX_ONLY_SETTLE, MEDIABOX_ONLY_UNIT_DIR and
# MEDIABOX_ONLY_LOCK exist for tests/check-deploy-only.sh: where /proc is, how
# long a restarted unit is given before it is checked, where unit files go
# and the lock. Unset: /proc, 2 seconds, /etc/systemd/system and
# /run/lock/mediabox-deploy-only.lock.
set -eu

prefix=$1
shift
here=$(cd "$(dirname "$0")" && pwd)
proc=${MEDIABOX_ONLY_PROC:-/proc}
settle=${MEDIABOX_ONLY_SETTLE:-2}
unitdir=${MEDIABOX_ONLY_UNIT_DIR:-/etc/systemd/system}
lock=${MEDIABOX_ONLY_LOCK:-/run/lock/mediabox-deploy-only.lock}
start_inactive=${MEDIABOX_ONLY_START:-0}
cd "$here"

refuse() {
  echo "refused: $*" >&2
  exit 1
}

# The binaries this can install, and the unit that runs each one (none: it
# is started by another program).
unit_of() {
  case "$1" in
    mediaboxd-rs) echo mediaboxd-rs.service ;;
    mediabox-tv) echo mediabox-tv-ui.service ;;
    mediabox-display-observer) echo mediabox-display-observer.service ;;
    mediabox-media-worker) echo mediabox-media-worker.service ;;
    mediaboxctl | mediabox-dvb | mediabox-platform) echo - ;;
    *) return 1 ;;
  esac
}

# 0. One at a time, from a stage that is ours alone.
mkdir -p "$(dirname "$lock")"
exec 9>"$lock"
flock -n 9 || refuse "another install is running ($lock)"
me=$(id -u)
private() {
  [ ! -L "$1" ] || refuse "$1 is a symbolic link"
  set -- "$1" "$(stat -c '%u %a' "$1")"
  [ "${2%% *}" = "$me" ] || refuse "$1 is not owned by uid $me"
  case "${2#* }" in
    *[2367]? | *[2367]) refuse "$1 is writable by group or others (${2#* })" ;;
  esac
}
private "$here"
[ ! -e units ] || private units

# 1. The manifests' shape. Prints the names, one per line.
names_of() { # <manifest> <kind: binary|unit>
  [ -f "$1" ] && [ ! -L "$1" ] || refuse "$1 is not a regular file"
  private "$1"
  dir=$(dirname "$1")
  seen=" "
  while IFS= read -r line || [ -n "$line" ]; do
    sum=${line%%  *}
    name=${line#*  }
    [ "$sum" != "$line" ] && [ ${#sum} -eq 64 ] || refuse "$1: not '<sha256>  <name>': $line"
    case "$sum" in *[!0-9a-f]*) refuse "$1: not a sha256: $sum" ;; esac
    case "$name" in
      "" | . | .. | -* | */* | *[!A-Za-z0-9._-]*) refuse "$1: not a plain name: $name" ;;
    esac
    case "$2" in
      binary) unit_of "$name" >/dev/null || refuse "$1: $name is not one of the product's binaries" ;;
      unit) case "$name" in *.service) ;; *) refuse "$1: $name is not a service unit" ;; esac ;;
    esac
    case "$seen" in *" $name "*) refuse "$1: $name is listed twice" ;; esac
    seen="$seen$name "
    [ -f "$dir/$name" ] && [ ! -L "$dir/$name" ] || refuse "$dir/$name is not a regular file"
    private "$dir/$name"
    echo "$name"
  done <"$1"
  [ "$seen" != " " ] || refuse "$1 lists nothing"
}
names=$(names_of SHA256SUMS binary)
unitfiles=""
[ ! -e units ] || unitfiles=$(names_of units/SHA256SUMS unit)
# Nothing in the stage that is not listed.
for f in * units/*; do
  case "$f" in
    "*" | "units/*" | install.sh | SHA256SUMS | units | units/SHA256SUMS) continue ;;
  esac
  case "
$names
$(printf '%s\n' $unitfiles | sed 's|^|units/|')
" in
    *"
$f
"*) ;;
    *) refuse "$f is in the stage but in no manifest" ;;
  esac
done
# Each argument a binary of this stage and its own unit, each unit once.
for pair in "$@"; do
  unit=${pair%%=*}
  bin=${pair#*=}
  printf '%s\n' $names | grep -qx -- "$bin" || refuse "$pair: $bin is not in this stage"
  [ "$(unit_of "$bin")" = "$unit" ] || refuse "$pair: $bin is not run by $unit"
  [ "$(printf '%s\n' "$@" | grep -c "^$unit=" || true)" = 1 ] || refuse "$unit is named twice"
done
# Each unit file the unit of a binary here, named by an argument, running it.
for u in $unitfiles; do
  case " $* " in *" $u="*) ;; *) refuse "units/$u is named by no <unit>=<binary>" ;; esac
  bin=""
  for pair in "$@"; do [ "${pair%%=*}" = "$u" ] && bin=${pair#*=}; done
  exec_start=$(sed -n 's/^ExecStart=\([^ ]*\).*/\1/p' "units/$u")
  [ "$exec_start" = "$prefix/bin/$bin" ] ||
    refuse "units/$u runs '$exec_start', not $prefix/bin/$bin"
done
# The media worker is installed with its unit and its service, or not at all:
# its unit is what says the service runs this binary and not the Python one.
w=mediabox-media-worker
with="$(printf '%s\n' $names | grep -cx $w || true)$(printf '%s\n' $unitfiles | grep -cx $w.service || true)$(printf '%s\n' "$@" | grep -cx "$w.service=$w" || true)"
[ "$with" = 111 ] || [ "$with" = 000 ] ||
  refuse "the media worker comes with its unit and its service or not at all (binary, unit, service: $with)"

# 2. What was built.
sha256sum -c --quiet SHA256SUMS
[ -z "$unitfiles" ] || (cd units && sha256sum -c --quiet SHA256SUMS)

# 3. The way back, before anything is touched. A second install within the
# same second gets a directory of its own, never the first one's.
mkdir -p "$prefix/rollback"
R=$prefix/rollback/only-$(date -u +%Y%m%dT%H%M%SZ)
n=0
while [ -e "$R" ]; do
  n=$((n + 1))
  R=$prefix/rollback/only-$(date -u +%Y%m%dT%H%M%SZ).$n
done
mkdir -p "$R/bin"
printf '%s\n' "$prefix" >"$R/prefix"
printf '%s\n' "$lock" >"$R/lock"
# The inventory binds every recovery record and saved object. The same
# scanner writes it here and verifies it under the lock before rollback.
inventory_code=$(cat <<'INVENTORY_CODE'
recovery_objects() (
  for path in "$1"/* "$1"/.[!.]* "$1"/..?*; do
    [ -e "$path" ] || [ -L "$path" ] || continue
    [ "$path" != ./inventory ] || continue
    case "${path##*/}" in *[!A-Za-z0-9._-]*) return 1 ;; esac
    metadata=$(stat -c '%a %u %g' -- "$path") || return 1
    if [ -L "$path" ]; then
      # Keep trailing newlines in the target by appending a sentinel.
      target=$(readlink -n -- "$path" && printf '.') || return 1
      digest=$(printf '%s' "${target%.}" | sha256sum) || return 1
      kind=link
    elif [ -f "$path" ]; then
      digest=$(sha256sum <"$path") || return 1
      kind=file
    else
      case "$path" in ./bin | ./systemd) [ -d "$path" ] || return 1 ;; *) return 1 ;; esac
      printf 'dir %s %s\n' "$path" "$metadata"
      recovery_objects "$path" || return 1
      continue
    fi
    printf '%s %s %s %s\n' "$kind" "$path" "$metadata" "${digest%% *}"
  done
)
recovery_inventory() (
  export LC_ALL=C
  recovery_objects .
)
INVENTORY_CODE
)
: >"$R/SHA256SUMS"
: >"$R/absent"
: >"$R/units"
: >"$R/started"
for b in $names; do
  if [ -L "$prefix/bin/$b" ]; then
    cp -a "$prefix/bin/$b" "$R/bin/$b"
  elif [ -e "$prefix/bin/$b" ]; then
    cp -a "$prefix/bin/$b" "$R/bin/$b"
    (cd "$R" && sha256sum "bin/$b") >>"$R/SHA256SUMS"
  else
    printf '%s\n' "$b" >>"$R/absent"
  fi
done
if [ -n "$unitfiles" ]; then
  mkdir -p "$R/systemd"
  printf '%s\n' "$unitdir" >"$R/systemd/dir"
  : >"$R/systemd/SHA256SUMS"
  : >"$R/systemd/absent"
  for u in $unitfiles; do
    if [ -L "$unitdir/$u" ]; then
      cp -a "$unitdir/$u" "$R/systemd/$u"
    elif [ -e "$unitdir/$u" ]; then
      cp -a "$unitdir/$u" "$R/systemd/$u"
      (cd "$R/systemd" && sha256sum "$u") >>"$R/systemd/SHA256SUMS"
    else
      printf '%s\n' "$u" >>"$R/systemd/absent"
    fi
  done
fi
for pair in "$@"; do
  unit=${pair%%=*}
  if systemctl is-active --quiet "$unit"; then
    state=active
  else
    state=inactive
    # Record which units this transaction can bring up before changing
    # anything, so even an interrupted start can be rolled back to inactive.
    if [ "$start_inactive" = 1 ] && [ "$unit" != mediabox-tv-ui.service ]; then
      printf '%s\n' "$unit" >>"$R/started"
    fi
  fi
  printf '%s %s %s\n' "$unit" "$state" "${pair#*=}" >>"$R/units"
done
{
  printf '#!/bin/sh\n%s\n' "$inventory_code"
  cat <<'ROLLBACK'
# Puts back what one deploy-only install replaced, after checking every copy
# it keeps -- a damaged copy changes nothing at all. Binaries and unit files
# go back by rename, including symlinks such as unit masks. A unit the
# install may have started is stopped before its files change. What was added
# is removed and systemd reloads the units. Then a unit that was
# running before is restarted, unless its unit is gone or masked now; a unit
# that was stopped before and was started since by something else is
# restarted so it runs what was put back; any other stays as it is.
set -eu
cd "$(dirname "$0")"
prefix=$(cat prefix 2>/dev/null || true)
bad() { echo "rollback refused, nothing changed: $*" >&2; exit 1; }

# One install or rollback at a time: the installer's lock, held from here
# until this ends.
[ -f lock ] && [ -s lock ] || bad "no lock recorded"
lock=$(cat lock)
case "$lock" in /*) ;; *) bad "the lock is not an absolute path: $lock" ;; esac
# The lock lives in /run/lock, a tmpfs: after a reboot it is gone and is
# made again. Opened for append, so no file the record names is truncated.
[ -d "${lock%/*}" ] || bad "the lock's directory is missing: ${lock%/*}"
[ ! -e "$lock" ] || [ -f "$lock" ] || bad "the lock is not a file: $lock"
exec 9>>"$lock"
flock -n 9 || bad "another install or rollback is running ($lock)"

# Validate all recovery data before changing the installed files or services.
[ -f inventory ] && [ ! -L inventory ] || bad "no inventory"
actual=$(recovery_inventory) || bad "cannot inventory the saved objects"
expected=$(sha256sum <inventory) || bad "cannot read the inventory"
[ "$(printf '%s\n' "$actual" | sha256sum)" = "$expected" ] || bad "the recovery data differs from the inventory"

# Units this install could have started are stopped before their files change.
while read -r unit; do
  if systemctl is-active --quiet "$unit"; then
    systemctl stop "$unit"
    echo "$unit stopped: the install had started it"
  fi
done <started

restore_objects() (
  for object in "$1"/*; do
    [ -e "$object" ] || [ -L "$object" ] || continue
    name=${object##*/}
    case "$1/$name" in systemd/dir | systemd/SHA256SUMS | systemd/absent) continue ;; esac
    temporary="$2/.$name.rollback"
    rm -f -- "$temporary"
    cp -a -- "$object" "$temporary"
    mv -fT -- "$temporary" "$2/$name"
  done
)
restore_objects bin "$prefix/bin"
while read -r b; do
  rm -f "$prefix/bin/$b"
done <absent
if [ -d systemd ]; then
  unitdir=$(cat systemd/dir)
  restore_objects systemd "$unitdir"
  while read -r u; do
    rm -f "$unitdir/$u"
  done <systemd/absent
  systemctl daemon-reload
fi

while read -r unit before bin; do
  grep -qxF "$unit" started && continue
  load=$(systemctl show -p LoadState --value "$unit" 2>/dev/null || echo not-found)
  if [ "$load" != loaded ]; then
    echo "$unit not restarted: its unit is $load now"
  elif [ "$before" = active ] || systemctl is-active --quiet "$unit"; then
    systemctl restart "$unit"
    echo "$unit restarted"
  else
    echo "$unit left stopped, as it was before the install"
  fi
done <units
ROLLBACK
} >"$R/rollback.sh"
chmod 0755 "$R/rollback.sh"
(cd "$R" && sh -ec "$inventory_code
recovery_inventory") >"$R/inventory"

fail() {
  echo "$*" >&2
  echo "rollback: sh $R/rollback.sh" >&2
  exit 1
}

# 4. In place, by rename, and checked on disk.
for b in $names; do
  install -m 0755 "$b" "$prefix/bin/.$b.new" || fail "$b could not be copied into $prefix/bin"
  mv -fT "$prefix/bin/.$b.new" "$prefix/bin/$b" || fail "$b could not be put in place"
done
for u in $unitfiles; do
  install -m 0644 "units/$u" "$unitdir/.$u.new" || fail "$u could not be copied into $unitdir"
  mv -fT "$unitdir/.$u.new" "$unitdir/$u" || fail "$u could not be put in place"
done
(cd "$prefix/bin" && sha256sum -c --quiet "$here/SHA256SUMS") ||
  fail "the installed binaries differ from the ones built"
if [ -n "$unitfiles" ]; then
  (cd "$unitdir" && sha256sum -c --quiet "$here/units/SHA256SUMS") ||
    fail "the installed unit files differ from the ones shipped"
  systemctl daemon-reload || fail "systemd did not reload the unit files"
fi

# 5. The services, and what they run.
restarted=""
for pair in "$@"; do
  unit=${pair%%=*}
  if ! grep -qxF "$unit active ${pair#*=}" "$R/units" && ! grep -qxF "$unit" "$R/started"; then
    echo "$unit is not running; not started"
    continue
  fi
  systemctl restart "$unit" || fail "$unit did not restart"
  restarted="$restarted $pair"
done
[ -z "$restarted" ] || sleep "$settle"
for pair in $restarted; do
  unit=${pair%%=*}
  bin=${pair#*=}
  systemctl is-active --quiet "$unit" || fail "$unit is not active"
  pid=$(systemctl show -p MainPID --value "$unit")
  [ -n "$pid" ] && [ "$pid" != 0 ] || fail "$unit has no main process"
  want=$(awk -v b="$bin" '$2 == b {print $1}' "$here/SHA256SUMS")
  have=$(sha256sum "$proc/$pid/exe" | cut -d' ' -f1) || fail "$unit's process $pid cannot be read"
  [ -n "$want" ] && [ "$have" = "$want" ] ||
    fail "$unit (pid $pid) runs $have, not the installed $bin $want"
  echo "$unit active, pid $pid, running $bin $have"
done
echo "rollback: sh $R/rollback.sh"
