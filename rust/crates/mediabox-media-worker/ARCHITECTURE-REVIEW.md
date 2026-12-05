# Worker architecture corrections — review candidate

Base: 1e809655bd63a68332c1dc53dcf973539c055391.

Source changes were authored through the GitHub API. The author environment has
no Cargo/rustc and cannot clone the repository. Compilation, formatting, Clippy,
runtime tests and device measurements have NOT been run for this candidate.
Do not deploy or merge it until local independent review succeeds.

Changes:
- HTTP shutdown now invokes core shutdown, closes admission, cancels subtitle
  jobs, stops sessions and closes gateway client sockets. Runtime shutdown is
  bounded; blocking upstream operations still require independent scrutiny.
- Bounded initial budgets: 64 connections, 12 ordinary blocking requests,
  4 control requests, 8 streaming producers, 2 concurrent production probes.
  These are conservative initial limits, not RK3588 benchmark results.
- Session admission commits the subtitle context before publishing the session.
  Stop waits for an in-flight stop, source-map removal checks ownership, and
  failed records are eligible for pruning.
- Short-lived children share one runner, credential filter and bounded pipes.
  Linux waitid(WNOWAIT) avoids reaping a group leader before final group signals.
  The streaming playback child's lifecycle remains separate.
- Ordinary HTTP JSON uses serde_json compact serialization. Unsupported method
  responses retain status 501 but use plain text instead of CPython HTML.
  Legacy cache/state serializers, numerical and URL security semantics remain.
- Pure policy/ranking and provider-state integration targets are grouped.
  Special process/environment and security harnesses remain isolated.

No Python, daemon, UI, packaging or deployment changes. No new dependencies.
No algorithm/cache version changes. Broader typed-request migration, URL parser
replacement and HTTP connection pooling are not undertaken without precise
contract/security evidence and measurements. These are not claimed complete.

Review must test actual server shutdown under load, blocked upstream reads,
child group cleanup, atomic context publication, stop/recreate concurrency,
failed-record cleanup, permit lifetime and overload control. Check test
discovery, unchanged assertions and the changed wire-format contract.

## Lifecycle follow-up (candidate 02)

Base: 399f5560081351c09336046438cba55566304489. This addresses the eleven findings in the independent architecture review (FAIL). The new implementation tracks outbound DNS/connection driver tasks and provider workers, propagates cancellation through synchronous and async I/O, reserves streaming capacity before dispatch, waits for gateway handlers and subtitle jobs, and uses a shared nonblocking process runner and process-group termination before reaping. Session terminal transitions notify subtitle cleanup. Three regression scenarios cover stalled upstream shutdown, pre-open stream capacity, and an exited leader with surviving descendants.

Verification boundary: source/tree inspection only. No Rust toolchain was available in the author environment. The new tests, compilation, clippy and rustfmt have not been run. Do not deploy or merge this candidate until independent local verification. A01–A11 are implementation targets, not independently closed findings. In particular, libc/NSS resolution can be uninterruptible while it runs, and kernel waits cannot have an absolute user-space deadline. DNS ownership is tracked rather than pretending that cancelling its future cancels the libc call. On a single HTTP port, a bounded allowance for unclassified connections does not guarantee a legitimate control request can penetrate an arbitrarily saturated pre-header/accept queue. Keep-alive is intentionally disabled at this local API boundary; verify consumer compatibility. No Cargo dependency, Python, daemon, UI or deployment modifications.

## Architecture Fix-03 — follow-up to independent Fix-02 review

Base: b1576b7ceb065c6e6a44ff4b4f6bdb2de87b274c. Fix-02 was rejected: five findings CLOSED (A03, A04, A06, A07, A09), six OPEN (A01, A02, A05, A08, A10, A11). Its all-target check failed on the old JoinHandle type in tests/integration.rs. No Clippy or runtime tests ran.

This follow-up updates that harness and checks both join and server results. LocalSearch refresh and synchronous core dispatch are tracked; relay validation runs in tracked resolver threads rather than block_in_place; active gateway grants expire and close downstream sockets. Pending HTTP headers have a bounded, evictable pool of 16 independent of the 60 ordinary and four control connections. Rejected/unclassified connections can be evicted without dispatching work. This protects operational control access from idle pre-header and ordinary saturation, not from arbitrary connection floods or saturation of the control pool itself. Session creation prepares grants outside the table lock. Per-session transition ownership releases the table during child startup/termination, reaper skips transitions, process identity is checked on reader cleanup, and a reused/claimed session is not ended by its original creator's cancellation. Context admission is closed while the session is Stopping, before terminal publication. Stream drop cancels before closing its channel; actual nonblocking reads retain their first-byte deadline. Group-signal failures are no longer ignored by the shared helper.

Regression coverage added or strengthened for worker-root refresh/task ownership, grant expiry/revoke with live upstream sockets, header overload and control access during stream saturation, original creator versus reuse, unrelated status during rewind, context callback ordering, and real downstream first-byte receipt before shutdown.

Validation boundary: source and tree inspection only. No Cargo/rustc/rustfmt in the author environment; direct repository access and toolchain download unavailable. The known integration type mismatch is addressed, but compilation, Clippy, rustfmt and regression execution remain unverified. A11 remains OPEN until actual rustfmt verification. Formatting edits made by hand are not a substitute for that gate. No candidate is accepted for WP-05 on this evidence alone. DNS/NSS and uninterruptible kernel waits retain their documented platform limits; do not claim a hard shutdown deadline. No new dependencies, daemon/UI/Python/deploy changes.

## Architecture Fix-04 — follow-up to independent Fix-03 review

Base: 7c14042a2af017a3a0306fa91ca78226f45e29d5. Fix-03 passed locked all-target check, Clippy and 623 libtest cases plus the startup harness. A02/A10 closed in addition to A03/A04/A06/A07/A09. Four findings remained OPEN (A01/A05/A08/A11); playback cleanup errors also required honest terminal and API reporting.

All 64 rustfmt hunks from the actual Fix-03 review output were applied exactly to its 17 Rust files before functional changes. Functional edits are restricted to api.rs, server.rs, proxy/session.rs and two integration test files. Public inspect_url (and hence plan's probe) now uses the worker cancellation root and task guard. Complete heads AND bodies are required before classification; incomplete requests share the existing evictable 16-slot pool, so slow control POST bodies cannot occupy control or stream slots. Stream admission remains before actual dispatch. Session start returns its process generation; cancellation before reader registration resets only that generation if no other reader owns it. Cleanup errors propagate to failed session state, stop HTTP 500, repeated stop and non-success server shutdown; setup failures no longer discard cleanup errors. This reports unverifiable termination rather than claiming that an unsuccessful kill was successful.

Regression tests cover direct synchronous probe shutdown during real child TERM cleanup, 16 incomplete control POST bodies with actual ready status/stop, cancellation injected at process publication before attach registers a reader, and injected cleanup error publication/repeated stop. The last is a terminal-state error injection, not a real kernel killpg EPERM test. No dependencies, product packaging, daemon/UI or Python changes. The prior formatter's physical line delta in src is +113, tests +37; the subsequent functional edits add a net +143 production lines and +238 test lines (including inline tests), before new rustfmt verification. These counts are source comparisons, not proof of quality.

Validation boundary: the exact prior rustfmt output was applied; new edits have not been run through rustfmt. Cargo/rustc/rustfmt are unavailable in this author environment. No new build or tests executed here. Independent local validation of this commit is required; WP-05 remains blocked. Operational control isolation is not an absolute availability guarantee under arbitrary connection floods or saturation by fully admitted control operations. NSS/kernel blocking and real failed-signal cleanup remain platform limits.
