# Rust Media Worker Migration Handoff

## Status

WP-02, WP-03 and WP-04 implementation and acceptance fixes are present in
this crate. WP-04's final context-capacity issue is closed: a live session is
reused atomically without consuming a new subtitle context, while creation of
a distinct 33rd session is rejected with `429 SUBTITLE_CONTEXT_BUSY`.

The worker remains an independent crate with its own `Cargo.lock`. No root
workspace or root lockfile change is required.

## Acceptance evidence

- Earlier package evidence and independent reviews are stored outside Git in
  the migration log directory on the source workstation; raw logs are not part
  of this handoff.
- The final targeted run passed `tests/api.rs` (44), `tests/session.rs` (46),
  and `tests/subtitles.rs` (44).
- The final regression covers 32 live sessions/contexts, cross-owner reuse,
  reconnect after release, preserved subtitle context/candidates/cache/sync
  job, concurrent reuse/create, and rejection of a distinct 33rd session.
- `cargo fmt --all -- --check` and locked all-target Clippy with warnings denied
  passed at handoff.

## Continue on another workstation

Fetch and check out the migration branch recorded in the accompanying result
report, then work from this directory. Keep the crate lockfile locked for
reproducible checks:

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --all -- --check
```

## Remaining work and risks

- WP-05, WP-06 and WP-07 have not been started; use their approved work-package
  specifications rather than inferring scope from this file.
- ARM64/product builds, hardware execution, deployment and systemd integration
  were deliberately not performed in WP-04-FIX-02 and remain integration risk.
- The final change was validated on the host test environment only. Preserve
  the established source-policy, process-credential and local-path boundaries
  when integrating the worker.
