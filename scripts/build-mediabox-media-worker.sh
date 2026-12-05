#!/usr/bin/env bash
#
# Build the media worker (rust/crates/mediabox-media-worker) for the appliance.
#
# The worker is its own Cargo workspace with its own Cargo.lock (its TLS stack
# must not be unified into the control plane's), so it is built from its own
# directory, --locked, into a target directory of its own -- in the same pinned
# build image as every other aarch64 binary (scripts/build-container.sh). The
# appliance carries no Rust toolchain; it receives this one binary, which is
# also its own subtitle engine.
#
# Warning-free or no binary (scripts/cargo-no-warnings.sh), and no binary that
# asks for a glibc newer than the appliance's 2.41.
#
# Output: build/cargo-arm64/mediabox-media-worker/aarch64-unknown-linux-gnu/release/mediabox-media-worker
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=build-container.sh
source "$here/scripts/build-container.sh"
triple="aarch64-unknown-linux-gnu"
bin="$(mediabox_cargo_target mediabox-media-worker)/$triple/release/mediabox-media-worker"

printf '\n== mediabox-media-worker (%s, release, --locked, build image)\n' "$triple"
mediabox_build_run -w /work/rust/crates/mediabox-media-worker -- "
  CARGO_TARGET_DIR=/work/build/cargo-arm64/mediabox-media-worker \\
    /work/scripts/cargo-no-warnings.sh /work/rust/crates/mediabox-media-worker \\
      build --locked --release --target $triple --bin mediabox-media-worker
  bin=/work/build/cargo-arm64/mediabox-media-worker/$triple/release/mediabox-media-worker
  max=\"\$(aarch64-linux-gnu-objdump -T \"\$bin\" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1)\"
  echo \"glibc: highest referenced \$max\"
  [ \"\${max##*.}\" -le 41 ] || { echo \"binary needs \$max but the appliance has GLIBC_2.41\" >&2; exit 1; }
"

printf '\n%-24s %s  %s\n' mediabox-media-worker "$(du -h "$bin" | cut -f1)" "$(sha256sum < "$bin" | cut -c1-64)"
