#!/usr/bin/env bash
#
# The archive check has to run on the image it is aimed at.
#
# A clean Armbian Minimal image carries no binutils, and the installer verifies
# the unpacked archive *before* it installs the runtime packages -- it has to,
# the package list comes out of the archive. So for a while every install on a
# fresh Orange Pi 5 Plus stopped here:
#
#   FAIL  runpath player/bin/mpv         readelf is not installed; cannot check
#   FAIL  runpath kodi/lib/kodi/kodi-gbm readelf is not installed; cannot check
#
# The fix was to read the dynamic section in the verifier itself rather than
# shell out. This test is what stops that from coming back, and it is built to
# fail if the check is ever weakened instead of fixed: the verifier is run
# against a synthetic archive on a PATH that holds no readelf at all, and it has
# to say PASS -- and then, against the same archive with one thing wrong at a
# time, it has to say FAIL for each.
#
# The binaries in the fixture are real ELF64 objects, assembled here byte by
# byte: a program header table, a PT_DYNAMIC segment and a string table, which
# is exactly the path through the file the verifier walks. A fixture made of
# empty files would pass a verifier that had quietly stopped looking.
set -uo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
verifier="$here/packaging/mediabox-product-verify"
failures=0

report() { printf 'FAIL %s\n' "$*"; failures=$((failures + 1)); }
okay()   { printf 'ok   %s\n' "$*"; }

work="$(mktemp -d "${TMPDIR:-/tmp}/mediabox-static-verify-XXXXXX")"
trap 'rm -rf "$work"' EXIT

# ---------------------------------------------------------------- a PATH with
# no readelf on it, and nothing else missing that would make the run prove
# something other than what it is meant to prove.
bin="$work/bin"
mkdir -p "$bin"
for t in sh od awk grep sed find sort uniq wc tr cat head cut readlink dirname basename printf test ls; do
  p="$(command -v "$t" 2>/dev/null)" || continue
  ln -sf "$p" "$bin/$t"
done
if PATH="$bin" command -v readelf >/dev/null 2>&1; then
  report "the sanitised PATH still has a readelf on it; this test proves nothing"
  exit 1
fi
okay "the test PATH carries no readelf"

# ------------------------------------------------------------- the fixture
#
# $1 output file, $2 the RUNPATH to bake in, $3.. extra strings to carry.
make_elf() {
  python3 - "$@" <<'PYEOF'
import struct, sys

out, runpath, *extra = sys.argv[1:]

EHSIZE, PHENTSIZE, PHNUM = 64, 56, 2
phoff = EHSIZE
dynoff = phoff + PHENTSIZE * PHNUM
DYN = [(5, None), (29, 1), (1, 0), (0, 0)]        # STRTAB, RUNPATH, NEEDED, NULL
dynsz = len(DYN) * 16
stroff = dynoff + dynsz
strtab = b"\0" + runpath.encode() + b"\0"
trailer = b"".join(s.encode() + b"\0" for s in extra)
total = stroff + len(strtab) + len(trailer)

eh = bytearray(EHSIZE)
eh[0:4] = b"\x7fELF"
eh[4] = 2                                          # ELFCLASS64
eh[5] = 1                                          # ELFDATA2LSB
eh[6] = 1                                          # EV_CURRENT
struct.pack_into("<HHI", eh, 16, 3, 183, 1)        # ET_DYN, EM_AARCH64
struct.pack_into("<QQQ", eh, 24, 0, phoff, 0)      # e_entry, e_phoff, e_shoff
struct.pack_into("<IHHHHHH", eh, 48, 0, EHSIZE, PHENTSIZE, PHNUM, 64, 0, 0)

def phdr(ptype, off, vaddr, filesz):
    return struct.pack("<IIQQQQQQ", ptype, 5, off, vaddr, vaddr, filesz, filesz, 0x1000)

# One PT_LOAD mapping the whole file at vaddr == file offset, so the string
# table's virtual address resolves back to where it actually is.
ph = phdr(1, 0, 0, total) + phdr(2, dynoff, dynoff, dynsz)

dyn = b"".join(struct.pack("<QQ", t, stroff if v is None else v) for t, v in DYN)

with open(out, "wb") as f:
    f.write(bytes(eh) + ph + dyn + strtab + trailer)
PYEOF
}

# $1 output file, $2.. the libraries it needs: an executable as a linker
# makes one, with what the verifier walks for the media worker -- PT_INTERP,
# an executable PT_LOAD holding the entry point, PT_DYNAMIC with DT_NEEDED,
# DT_STRTAB and DT_STRSZ, and a string table that starts and ends with NUL.
make_worker_elf() {
  python3 - "$@" <<'PYEOF'
import struct, sys

out, *needed = sys.argv[1:]
interp = b"/lib/ld-linux-aarch64.so.1\0"
strtab = b"\0" + b"".join(n.encode() + b"\0" for n in needed)
phnum = 3
phoff = 64
interp_off = phoff + 56 * phnum
code_off = interp_off + len(interp)
code_off += -code_off % 16
dyn_off = code_off + 16
tags = [(1, 1 + sum(len(n) + 1 for n in needed[:i])) for i in range(len(needed))]
tags += [(5, None), (10, len(strtab)), (0, 0)]
str_off = dyn_off + 16 * len(tags)
total = str_off + len(strtab)

eh = bytearray(64)
eh[0:4] = b"\x7fELF"
eh[4], eh[5], eh[6] = 2, 1, 1
struct.pack_into("<HHI", eh, 16, 3, 183, 1)            # ET_DYN (PIE), EM_AARCH64
struct.pack_into("<QQQ", eh, 24, code_off, phoff, 0)   # e_entry, e_phoff, e_shoff
struct.pack_into("<IHHHHHH", eh, 48, 0, 64, 56, phnum, 64, 0, 0)

def phdr(ptype, flags, off, size):
    return struct.pack("<IIQQQQQQ", ptype, flags, off, off, off, size, size, 8)

ph = phdr(3, 4, interp_off, len(interp)) + phdr(1, 5, 0, total) + phdr(2, 6, dyn_off, 16 * len(tags))
dyn = b"".join(struct.pack("<QQ", t, str_off if v is None else v) for t, v in tags)
with open(out, "wb") as f:
    f.write(bytes(eh) + ph + interp + bytes(code_off - interp_off - len(interp)) + bytes(16) + dyn + strtab)
PYEOF
}
WORKER_LIBS="libgcc_s.so.1 libm.so.6 libc.so.6"
# The worker's records in elf-closure.txt, as the capture writes them.
worker_closure() {
  for l in $WORKER_LIBS; do
    printf '/opt/rk3588-mediabox/bin/mediabox-media-worker\t%s\t/lib/aarch64-linux-gnu/%s\tOS_RUNTIME\n' "$l" "$l"
  done
}

RP=/opt/rk3588-mediabox/media-runtime/lib
KODI_PREFIX=/opt/rk3588-mediabox/kodi/share/kodi

# A whole unpacked archive, as the installer hands one to the verifier.
build_archive() {
  root="$1"; mpv_rp="$2"; kodi_rp="$3"; recorded="$4"
  rm -rf "$root"
  P="$root/rootfs/opt/rk3588-mediabox"
  M="$root/meta"
  mkdir -p "$P"/{bin,player/bin,player/share,media-runtime/lib,media-runtime/lib/dri,mali-g24p0-root} \
           "$P"/{mali-g24p0-runtime/lib,node/bin,stremio-server,media,ui} \
           "$P"/kodi/lib/kodi "$P"/kodi/share/kodi/system/settings "$M" \
           "$root"/rootfs/var/lib/mediabox-dvb/firmware \
           "$root"/rootfs/etc/systemd/system "$root"/rootfs/etc/mediabox \
           "$root"/rootfs/etc/udev/rules.d "$root"/rootfs/etc/systemd/logind.conf.d \
           "$root"/rootfs/etc/alsa/conf.d

  for b in mediaboxd-rs mediaboxctl mediabox-platform mediabox-tv mediabox-player mediabox-dvb \
           mediabox-browser-verify; do
    : >"$P/bin/$b"; chmod 755 "$P/bin/$b"
  done
  # The browser's VA-API driver. A file rather than an ELF: the verifier asks
  # whether it was installed, and the questions about what it links are asked
  # on the appliance by mediabox-browser-verify, where there is an MPP to link.
  : >"$P/media-runtime/lib/dri/rockchip_drv_video.so"
  : >"$P/node/bin/node"; chmod 755 "$P/node/bin/node"
  : >"$P/stremio-server/server.js"
  : >"$root/rootfs/var/lib/mediabox-dvb/firmware/libdvb_usb_phy.so"
  : >"$root/rootfs/var/lib/mediabox-dvb/firmware/dvb-usb-it9303-01.fw"
  : >"$P/kodi/share/kodi/system/settings/settings.xml"

  make_elf "$P/player/bin/mpv" "$mpv_rp"
  # The media worker: an AArch64 executable, as the build makes it, since the
  # verifier walks it -- an empty file proves nothing here.
  # shellcheck disable=SC2086
  make_worker_elf "$P/bin/mediabox-media-worker" $WORKER_LIBS
  chmod 755 "$P/bin/mediabox-media-worker"
  make_elf "$P/kodi/lib/kodi/kodi-gbm" "$kodi_rp" "$KODI_PREFIX"
  chmod 755 "$P/player/bin/mpv" "$P/kodi/lib/kodi/kodi-gbm"

  # The Mali chain, including the absolute last hop that only resolves when the
  # verifier resolves links against the archive root rather than against /.
  : >"$P/mali-g24p0-root/libmali.so"
  ln -sf /opt/rk3588-mediabox/mali-g24p0-root/libmali.so "$P/mali-g24p0-runtime/lib/libmali.so.1.9.0"
  ln -sf libmali.so.1.9.0 "$P/mali-g24p0-runtime/lib/libmali.so.1"
  for l in libEGL.so.1 libGLESv2.so.2 libgbm.so.1 libmali-hook.so.1; do
    ln -sf libmali.so.1 "$P/mali-g24p0-runtime/lib/$l"
  done

  printf 'mpv-vo-mediabox\tpresent\nmpv-hwdec-rkmpp\tpresent\n' >"$M/capability-baseline.txt"
  # The header as the capture writes it (create-mediabox-release.sh).
  { printf '# binary<TAB>soname<TAB>resolved<TAB>class\n'
    printf '/opt/rk3588-mediabox/player/bin/mpv\tlibc.so.6\t/lib/aarch64-linux-gnu/libc.so.6\tOS_RUNTIME\n'
    worker_closure
  } >"$M/elf-closure.txt"
  if [ -n "$recorded" ]; then
    { printf '# binary<TAB>runpath\n'
      printf 'player/bin/mpv\t%s\n' "$recorded"
      printf 'kodi/lib/kodi/kodi-gbm\t%s\n' "$recorded"
    } >"$M/runpath.tsv"
  fi

  for u in mediaboxd-rs mediabox-tv-ui mediabox-media-worker stremio-server \
           mediabox-console-off mediabox-display-changed mediabox-display-seed \
           mediabox-display-observer mediabox-browser kodi; do
    : >"$root/rootfs/etc/systemd/system/$u.service"
  done
  printf '[Service]\nExecStart=/opt/rk3588-mediabox/bin/mediabox-media-worker --port 8790\n' \
    >"$root/rootfs/etc/systemd/system/mediabox-media-worker.service"
  for f in etc/mediaboxd.toml etc/mediabox-library.json etc/mediabox-applications.json \
           etc/mediabox-media-worker.env etc/mediabox/sway-browser.conf \
           etc/udev/rules.d/80-mediabox-no-power-switch.rules \
           etc/udev/rules.d/81-mediabox-display-hotplug.rules \
           etc/alsa/conf.d/60-mediabox-unrouted.conf \
           etc/systemd/logind.conf.d/10-mediabox.conf; do
    : >"$root/rootfs/$f"
  done
}

run_verify() {
  env -i PATH="$bin" \
    MEDIABOX_VERIFY_ROOT="$1/rootfs" MEDIABOX_VERIFY_META="$1/meta" \
    MEDIABOX_VERIFY_STATIC_ONLY=1 "$bin/sh" "$verifier" 2>&1
}

# ------------------------------------------------- 1. the regression itself
echo "-- a sound archive verifies with no readelf anywhere on PATH"
build_archive "$work/good" "$RP" "$RP" "$RP"
out="$(run_verify "$work/good")"; rc=$?
if [ "$rc" -eq 0 ] && [[ "$out" == *"product verify PASS"* ]]; then
  okay "static verify passes without readelf"
else
  report "static verify did not pass without readelf (exit $rc):"
  printf '%s\n' "$out" | sed -n '/FAIL/p' | sed 's/^/     /'
fi
if [[ "$out" == *"readelf is not installed"* ]]; then
  report "the verifier still reports readelf as missing"
else
  okay "no readelf complaint in the output"
fi
if [[ "$out" == *"PASS  runpath player/bin/mpv"* && "$out" == *"PASS  runpath kodi/lib/kodi/kodi-gbm"* ]]; then
  okay "both runpaths were read out of the binaries"
else
  report "the runpath lines did not pass:"
  printf '%s\n' "$out" | grep -i runpath | sed 's/^/     /'
fi

# ------------------------------------------------ 2. and it still fails closed
fails_with() {
  label="$1"; expect="$2"; shift 2
  out="$("$@")"
  if [[ "$out" == *"$expect"* && "$out" == *"product verify FAIL"* ]]; then
    okay "$label"
  else
    report "$label -- expected a FAIL naming '$expect'"
    printf '%s\n' "$out" | grep -iE 'runpath|verify (PASS|FAIL)' | sed 's/^/     /'
  fi
}

echo "-- a wrong runpath is still a failure"
build_archive "$work/wrong" /usr/lib /usr/lib /usr/lib
fails_with "mpv pointing outside the media runtime" \
  "expected the MediaBox media runtime" run_verify "$work/wrong"

echo "-- the other product's prefix is still a failure"
build_archive "$work/bridge" "$RP" "$RP:/opt/rk3588-screenbridge/lib" ""
fails_with "kodi linked against ScreenBridge" \
  "FAIL  screenbridge runpath kodi/lib/kodi/kodi-gbm" run_verify "$work/bridge"

echo "-- a binary with no runpath at all is still a failure"
build_archive "$work/none" "" "" ""
fails_with "a binary carrying no runpath" "got 'none'" run_verify "$work/none"

echo "-- a binary whose dynamic section cannot be read is still a failure"
build_archive "$work/junk" "$RP" "$RP" "$RP"
printf 'this is not an ELF file at all\n' >"$work/junk/rootfs/opt/rk3588-mediabox/player/bin/mpv"
fails_with "an unreadable binary" "could not be read" run_verify "$work/junk"

echo "-- an archive that disagrees with its own capture is still a failure"
build_archive "$work/drift" "$RP" "$RP" /opt/rk3588-mediabox/media-runtime/lib:/somewhere/else
fails_with "recorded runpath differing from the binary" \
  "the capture recorded" run_verify "$work/drift"

echo "-- the media worker is an AArch64 ELF its unit runs, with its libraries resolved"
out="$(run_verify "$work/good")"
for line in "PASS  media worker is AArch64" "PASS  media worker unit runs it" "PASS  media worker libraries"; do
  [[ "$out" == *"$line"* ]] && okay "a sound archive: $line" || report "a sound archive lacks: $line"
done
W=rootfs/opt/rk3588-mediabox/bin/mediabox-media-worker
# A fresh archive <dir> whose worker is changed by a Python statement on its
# bytes `b`, with u(fmt, at)/p(fmt, at, value) for little-endian fields,
# ph(type) for a program header and tag(t) for a dynamic entry.
worker_patch() {
  build_archive "$1" "$RP" "$RP" "$RP"
  python3 - "$1/$W" "$2" <<'PYEOF'
import struct, sys
path, change = sys.argv[1:]
b = bytearray(open(path, "rb").read())
u = lambda fmt, at: struct.unpack_from(fmt, b, at)[0]
p = lambda fmt, at, v: struct.pack_into(fmt, b, at, v)
ph = lambda kind: next(64 + 56 * i for i in range(3) if u("<I", 64 + 56 * i) == kind)
tag = lambda t: next(u("<Q", ph(2) + 8) + 16 * i for i in range(16) if u("<Q", u("<Q", ph(2) + 8) + 16 * i) == t)
exec(change)
open(path, "wb").write(b)
PYEOF
}
worker_patch "$work/worker-empty" 'b[:] = b""'
fails_with "an empty worker file" "FAIL  media worker is AArch64" run_verify "$work/worker-empty"
worker_patch "$work/worker-20" 'del b[20:]'
fails_with "a worker cut to 20 bytes" "FAIL  media worker is AArch64" run_verify "$work/worker-20"
worker_patch "$work/worker-x86" 'p("<H", 18, 62)'
fails_with "an x86-64 worker" "FAIL  media worker is AArch64" run_verify "$work/worker-x86"
worker_patch "$work/worker-rel" 'p("<H", 16, 1)'
fails_with "a relocatable object, not an executable" "is not an executable or a PIE" run_verify "$work/worker-rel"
worker_patch "$work/worker-phoff" 'p("<Q", 32, len(b) + 4096)'
fails_with "a program header table past the end of the file" "program header table" run_verify "$work/worker-phoff"
worker_patch "$work/worker-segment" 'p("<Q", ph(1) + 32, len(b) + 4096); p("<Q", ph(1) + 40, len(b) + 4096)'
fails_with "a PT_LOAD past the end of the file" "is outside the file" run_verify "$work/worker-segment"
worker_patch "$work/worker-noexec" 'p("<I", ph(1) + 4, 4)'
fails_with "no executable PT_LOAD" "entry point" run_verify "$work/worker-noexec"
worker_patch "$work/worker-entry" 'p("<Q", 24, len(b) + 4096)'
fails_with "an entry point outside every PT_LOAD" "entry point" run_verify "$work/worker-entry"
worker_patch "$work/worker-rounded-entry" '
base = 2**53
p("<Q", 24, base)
p("<Q", ph(1) + 16, base + 1)
p("<Q", ph(2) + 16, base + u("<Q", ph(2) + 8))
p("<Q", tag(5) + 8, base + u("<Q", tag(5) + 8))
'
fails_with "an entry point rounded into a segment from one byte below it" \
  "entry point outside the supported integer range" run_verify "$work/worker-rounded-entry"
relocate_load='
base = 4096
p("<Q", 24, base + u("<Q", 24))
p("<Q", ph(1) + 16, base)
p("<Q", ph(2) + 16, base + u("<Q", ph(2) + 8))
p("<Q", ph(3) + 16, base + u("<Q", ph(3) + 8))
p("<Q", tag(5) + 8, base + u("<Q", tag(5) + 8))
'
worker_patch "$work/worker-memory-overflow" "$relocate_load"'p("<Q", ph(1) + 40, 2**64 - 1)'
fails_with "a PT_LOAD whose virtual memory end overflows uint64" \
  "virtual memory range outside the supported integer range" run_verify "$work/worker-memory-overflow"
worker_patch "$work/worker-memory-limit" "$relocate_load"'p("<Q", ph(1) + 40, 2**53 - 1)'
fails_with "a PT_LOAD whose fields fit but whose virtual memory end does not" \
  "virtual memory range outside the supported integer range" run_verify "$work/worker-memory-limit"
worker_patch "$work/worker-interp" 'p("<I", ph(3), 4)'
fails_with "libraries needed, no PT_INTERP" "no PT_INTERP" run_verify "$work/worker-interp"
worker_patch "$work/worker-nonull" 'p("<Q", tag(0), 0x6ffffff0)'
fails_with "a dynamic array without DT_NULL" "DT_NULL" run_verify "$work/worker-nonull"
worker_patch "$work/worker-strsz" 'p("<Q", tag(10) + 8, len(b) * 2)'
fails_with "a dynamic string table past the end of the file" "dynamic string table" run_verify "$work/worker-strsz"
worker_patch "$work/worker-strnul" 'b[-1] = 0x41'
fails_with "a dynamic string table not ended by NUL" "dynamic string table" run_verify "$work/worker-strnul"
worker_patch "$work/worker-needed" 'p("<Q", tag(1) + 8, u("<Q", tag(10) + 8) + 7)'
fails_with "a DT_NEEDED outside the string table" "DT_NEEDED" run_verify "$work/worker-needed"
build_archive "$work/worker-unit" "$RP" "$RP" "$RP"
printf '[Service]\nExecStart=/usr/bin/python3 -m media.server\n' \
  >"$work/worker-unit/rootfs/etc/systemd/system/mediabox-media-worker.service"
fails_with "a unit that runs something else" "FAIL  media worker unit runs it" run_verify "$work/worker-unit"

closure=meta/elf-closure.txt
build_archive "$work/worker-header-only" "$RP" "$RP" "$RP"
printf '# binary<TAB>soname<TAB>resolved<TAB>class\n' >"$work/worker-header-only/$closure"
fails_with "a closure with only its header" "libc.so.6 has no record" run_verify "$work/worker-header-only"
build_archive "$work/worker-no-records" "$RP" "$RP" "$RP"
sed -i '/mediabox-media-worker/d' "$work/worker-no-records/$closure"
fails_with "a closure with no record of the worker" "libgcc_s.so.1 has no record" run_verify "$work/worker-no-records"
build_archive "$work/worker-one-missing" "$RP" "$RP" "$RP"
sed -i '/mediabox-media-worker\tlibm.so.6/d' "$work/worker-one-missing/$closure"
fails_with "one DT_NEEDED without a record" "libm.so.6 has no record" run_verify "$work/worker-one-missing"
build_archive "$work/worker-other-binary" "$RP" "$RP" "$RP"
sed -i 's|^/opt/rk3588-mediabox/bin/mediabox-media-worker\t|/opt/rk3588-mediabox/bin/mediaboxd-rs\t|' "$work/worker-other-binary/$closure"
fails_with "another binary's records for the worker's" "has no record" run_verify "$work/worker-other-binary"
build_archive "$work/worker-path-suffix" "$RP" "$RP" "$RP"
sed -i 's|^/opt/rk3588-mediabox/bin/mediabox-media-worker\t|/x/opt/rk3588-mediabox/bin/mediabox-media-worker\t|' "$work/worker-path-suffix/$closure"
fails_with "records of a binary whose path only ends like the worker's" "has no record" run_verify "$work/worker-path-suffix"
build_archive "$work/worker-libs" "$RP" "$RP" "$RP"
printf '/opt/rk3588-mediabox/bin/mediabox-media-worker\tlibmissing.so.1\t-\tINVALID\n' \
  >>"$work/worker-libs/$closure"
fails_with "a worker with a library the capture could not resolve" "libmissing.so.1 unresolved" run_verify "$work/worker-libs"
build_archive "$work/worker-invalid" "$RP" "$RP" "$RP"
sed -i 's|^\(/opt/rk3588-mediabox/bin/mediabox-media-worker\tlibc.so.6\t\).*|\1-\tINVALID|' "$work/worker-invalid/$closure"
fails_with "a DT_NEEDED the capture could not resolve" "libc.so.6 unresolved" run_verify "$work/worker-invalid"
build_archive "$work/worker-twice" "$RP" "$RP" "$RP"
worker_closure | head -1 >>"$work/worker-twice/$closure"
fails_with "a DT_NEEDED recorded twice" "recorded 2 times" run_verify "$work/worker-twice"
build_archive "$work/worker-renamed" "$RP" "$RP" "$RP"
sed -i 's|\tlibm.so.6\t/lib/aarch64-linux-gnu/libm.so.6\t|\tlibm.so.6\t/lib/aarch64-linux-gnu/libc.so.6\t|' "$work/worker-renamed/$closure"
fails_with "a DT_NEEDED resolved to a file of another name" "another name" run_verify "$work/worker-renamed"
build_archive "$work/worker-bridge" "$RP" "$RP" "$RP"
sed -i 's|^\(/opt/rk3588-mediabox/bin/mediabox-media-worker\tlibm.so.6\t\).*|\1/opt/rk3588-screenbridge/lib/libm.so.6\tSCREENBRIDGE|' "$work/worker-bridge/$closure"
fails_with "a DT_NEEDED resolved under the other product" "resolved as SCREENBRIDGE" run_verify "$work/worker-bridge"

# The artifact the build makes, when this tree has one: the verifier reads
# what it needs out of it, and the capture's records for it have to cover
# exactly that. With no built worker this is said, not passed.
real="${MEDIABOX_WORKER_ARTIFACT:-$here/build/cargo-arm64/mediabox-media-worker/aarch64-unknown-linux-gnu/release/mediabox-media-worker}"
if [ -f "$real" ]; then
  build_archive "$work/worker-real" "$RP" "$RP" "$RP"
  cp "$real" "$work/worker-real/$W"
  out="$(run_verify "$work/worker-real")"
  needs="$(printf '%s\n' "$out" | sed -n 's/.*PASS  media worker is AArch64 .*needs: //p')"
  if [[ "$out" == *"PASS  media worker libraries"* && "$out" == *"product verify PASS"* ]]; then
    okay "the built worker $(sha256sum "$real" | cut -c1-12) and its records verify; it needs: $needs"
  else
    report "the built worker did not verify"
    printf '%s\n' "$out" | grep -E "worker|FAIL" | sed 's/^/     /'
  fi
  sed -i '/mediabox-media-worker\tlibgcc_s.so.1/d' "$work/worker-real/$closure"
  fails_with "the built worker with one record gone" "libgcc_s.so.1 has no record" run_verify "$work/worker-real"
else
  echo "     not run: no built worker at $real (MEDIABOX_WORKER_ARTIFACT)"
fi

echo "-- an archive without DVB firmware is still a failure"
build_archive "$work/no-dvb-firmware" "$RP" "$RP" "$RP"
rm "$work/no-dvb-firmware/rootfs/var/lib/mediabox-dvb/firmware/libdvb_usb_phy.so"
fails_with "missing DVB firmware" "DVB demodulator firmware" run_verify "$work/no-dvb-firmware"

echo
if [ "$failures" -eq 0 ]; then
  echo "STATIC_VERIFY_WITHOUT_READELF=PASS"
else
  echo "STATIC_VERIFY_WITHOUT_READELF=FAIL ($failures check(s) failed)"
fi
exit $((failures > 0))
