# Blocker v0.2.4 Remediation Report

**Repository:** https://github.com/ekaksh-12/blocker-gui
**Previous release:** v0.2.3 (commit 87a448f)
**Report date:** 2026-12-05

This report describes the changes in v0.2.4 and separates what is verified in
this repository from what still depends on external infrastructure. It replaces
the earlier draft that mixed planned work with implemented work.

---

## Verification status

| Check | Status |
| --- | --- |
| `cargo fmt --all -- --check` | Passes |
| `cargo clippy --locked --all-targets --features test-overrides -- -D warnings` | Passes, no warnings |
| `cargo test --locked --features test-overrides` | 57 tests pass (28 unit, 7 domain, 22 lifecycle) |
| `cargo check --locked --all-targets --features test-overrides` | Passes on Linux; CI runs it on Linux, Windows and macOS |
| Desktop `cargo check --locked` | Runs in CI on Linux, Windows and macOS; not runnable in the audit sandbox because `pkg-config`/WebKitGTK are absent there |
| Version consistency | `Cargo.toml`, `desktop/Cargo.toml`, `tauri.conf.json`, `PKGBUILD` and both lockfiles all declare 0.2.4 |
| Release installers | Built by the tag-triggered release workflow on Linux, Windows and macOS |

Tests never touch the real system hosts file: they redirect
`BLOCKER_HOSTS_PATH` and `BLOCKER_STATE_DIR`, and those overrides only exist in
debug builds with the `test-overrides` feature.

---

## Phase 1 — Watcher test termination

- The lifecycle watcher test now uses a `std::sync::mpsc` channel and
  `recv_timeout`, so a watcher that fails to exit fails the test deterministically
  instead of hanging the suite.
- The in-process watcher has a `WatcherControl` stop flag and an optional hard
  runtime bound (`wait_unlock_controlled`). The test always terminates.
- Watchers write a session-specific readiness marker
  (`/etc/blocker/watcher.ready`) when they reach the polling loop and remove it on
  exit.

## Phase 2 — Transactional session replacement

- `arm_block_with_deadline` now writes a durable transaction journal before
  touching anything and records the previous hosts bytes, previous session state
  and previous domain preferences.
- Stages are explicit: `Prepared`, `HostsWritten`, `StateCommitted`,
  `AwaitingWatcher`. A failure before `StateCommitted` restores the previous
  files. A crash after `StateCommitted` keeps the new session and records that
  its watcher must be restarted.
- Callers commit with `finalize_transaction` only after the watcher confirms
  readiness. The CLI, elevated helper and desktop resume path use this.
- `rollback_transaction_for_session` restores the previous session when a
  replacement fails; `rollback_if_session_matches` cannot clear a newer session.
- Reading the previous hosts file now distinguishes "absent" from "unreadable":
  an unreadable file aborts before anything is written instead of risking a
  destructive fallback.

## Phase 3 — Hosts-file integrity

- One authoritative parser (`parse_managed`) is used for detection, removal and
  validation. It rejects nested, unbalanced and duplicate sections, including two
  consecutive balanced sections, and reports the line number.
- `is_blocked` never reports "unblocked" when markers are damaged.
- Repair is explicit, locked, preview-first and fingerprint-checked between the
  preview and confirmation.
- Every repair writes a unique, verified copy of the damaged file to
  `/etc/blocker/repair-backups/` before modifying anything.
- `blocker restore [file]` can restore the latest or a named pre-repair backup;
  paths outside the backup directory are refused.
- Hosts replacement remains atomic (unique `create_new` temp file, `ReplaceFileW`
  on Windows, `rename` elsewhere), preserves permissions and Unix owner/group,
  and preserves CRLF vs LF.

## Phase 4 — Domain validation

- `normalize_domain` is the single pipeline: trim, reject control characters and
  whitespace, parse a scheme, strip userinfo/path/query/fragment, validate the
  port, strip `www.`, run IDNA2008 (`idna::domain_to_ascii`) and validate every
  label (length, characters, hyphen boundaries, IP literals, numeric TLD).
- Unicode names are converted after host extraction, so `https://例え.jp/news`
  becomes `xn--r8jz45g.jp` rather than being rejected before IDNA runs.
- `canonicalize_domains` rejects invalid entries instead of silently dropping
  them: dropping one changes the meaning of a whitelist.
- The GUI, CLI, elevated helper and recovery paths all use the same function.

## Phase 5 — Frontend integration

- The desktop `block_status` command returns one authoritative snapshot: active
  state, remaining seconds, wall-clock deadline, mode, actual domains, session
  id, armed-at time and the watcher's last recovery error.
- The GUI uses that snapshot instead of `load_domains()` for the running block,
  and can distinguish a stale hosts block from an active session.
- `block_satisfies` exposes strict reuse to the UI; `blockFor` calls it instead of
  comparing a guessed duration. Reuse requires the same mode, the same canonical
  domain set, a real hosts block and enough remaining time.
- Scheduled windows pass their absolute wall-clock end to `apply_block`, which
  forwards it to the privileged helper; a late authorization prompt cannot
  extend the window.
- A failed or cancelled elevation does not start the Pomodoro timer, and only
  one block request may be in flight at a time.
- Corrupt `state.json` is quarantined instead of silently reset, and settings are
  written through a unique temp file plus rename.

## Phase 6 — Recovery and HTTP server

- On launch the desktop reconciles leftover state: an expired/corrupt block is
  cleaned up, an active block gets its watcher restarted. The hosts file and the
  deadline are the durable recovery record.
- `pending_block()` classifies missing, active, expired, corrupt, unreadable and
  unsupported-version state; corrupted state is retried and reported by the
  watcher rather than silently disarming.
- The focus-page server is bounded to 32 concurrent connections with a request
  size limit, read/write timeouts, and a 503 response when saturated.
- If port 80 is still owned by the previous watcher during a replacement, the
  new server retries binding instead of giving up, and it stops when its session
  is no longer current.
- Server certificate generation was removed; only plain HTTP on port 80 is
  served, which matches what a hosts file can actually redirect.

## Phase 7 — CI, release and packaging

- CI now runs formatting, clippy with `-D warnings`, a version-consistency job,
  core checks/tests with `--locked` on Linux, Windows and macOS, and desktop
  `cargo check --locked` on Linux, Windows and macOS.
- The release workflow retains the tag/version check and publishes AppImage, deb,
  rpm, dmg, msi/NSIS and `SHA256SUMS`.
- `PKGBUILD` no longer fetches an unverified GitHub archive with a self-
  referential checksum. It uses a git source pinned to `v$pkgver` (the only
  workable option for a PKGBUILD that lives inside the archive), with `git` in
  `makedepends`.
- Version bumped to 0.2.4 in all version-bearing files and both lockfiles.

## Phase 8 — Documentation

- `README.md` now describes the session record, transactional rollback, watcher
  readiness commit, pre-repair backups and the `restore` command.
- The allow-list approximation and HTTPS focus-page limitation remain documented,
  as do DoH/resolver bypass caveats.
- This report replaces the earlier draft's unsupported "verified" claims.

---

## Remaining limitations (not silently fixed)

| Item | Status | Notes |
| --- | --- | --- |
| Windows code signing / macOS notarization | Not implemented | Requires certificates and Apple/Windows accounts; release artifacts are unsigned |
| OS-level persistent recovery service | Not implemented | systemd/launchd/Task Scheduler integration is not shipped; the block persists across reboot and is reconciled on the next app launch |
| Installer uninstall hooks for active sessions | Not implemented | `blocker kill` and the documented manual restore remain the escape hatch |
| DST edge cases in recurring-window calculation | Partially addressed | Absolute deadlines prevent auth-delay extension; the UI's recurring window math still uses local wall-clock minutes |
| Real-machine privileged end-to-end test | Not automated | Tests use sandboxed paths; CI does not run elevated operations against a real hosts file |
| Clean Arch Linux `makepkg` run | Not automated | PKGBUILD is updated but not exercised in a clean Arch container in CI |

---

## Migration from v0.2.3

1. Legacy `unlock_at`, `session_id` and `mode` files are migrated into
   `session.json` on first privileged operation; the legacy files are removed
   only after the new state is durable.
2. An active block survives the upgrade: the hosts file and deadline remain, and
   the desktop reconciles the watcher on launch.
3. The old format is still readable by the migration path, so rolling back to
   v0.2.3 does not strand state.
4. `blocker kill` remains the passphrase-free emergency exit.

---

## Verification commands

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --features test-overrides -- -D warnings
cargo test --locked --features test-overrides
cargo build --release --locked
cargo build --release --locked --manifest-path desktop/src-tauri/Cargo.toml
```

The desktop build needs the Tauri prerequisites (WebKitGTK 4.1 and GTK 3 on
Linux, WebView2 on Windows, Xcode command-line tools on macOS).
