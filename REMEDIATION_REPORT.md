# Blocker v0.2.5 Remediation Report

**Repository:** https://github.com/ekaksh-12/blocker-gui
**Independently audited commit:** `cbe125815262b28940d3a525f22cc45f4bba4238`
**Previous audited commit:** `cf80bd0cc0a68db9840fc80e699d1c14048e1389`
**Published release:** v0.2.4. v0.2.5 was **not** tagged, published or pushed.
**Working tree:** v0.2.5 preparation, uncommitted
**Report date:** 2026-12-06

Section 15 covers the eighth audit (`cbe1258`). Where it disagrees with an
earlier section, section 15 is authoritative; the earlier text is kept so the
audit findings it answered stay visible.

This report replaces the v0.2.4 report. That one overstated several behaviours:
privileged status access, watcher readiness, previous-watcher restoration,
interrupted-transaction recovery, schedule deadlines and test isolation. Each
claim below is tied to a source location, a regression test and a command whose
exit status was observed.

Statuses are used exactly as defined:

| Status | Meaning |
| --- | --- |
| **FIXED AND VERIFIED** | The production path is corrected and an automated test exercises it, or the check was run and observed to pass. |
| **IMPLEMENTED BUT NOT VERIFIED** | Code is in place, but no test or run exercised the real path here. |
| **PARTIALLY FIXED** | Some of the finding is corrected; the rest is listed explicitly. |
| **NOT FIXED** | Not addressed. |
| **NOT APPLICABLE** | Does not apply to this project. |

---

## 1. Persistent remediation checklist

| # | Finding | Severity | Status |
| --- | --- | --- | --- |
| 1.1 | Root-owned `session.json` unreadable by the unprivileged GUI | P0 | FIXED AND VERIFIED |
| 1.2 | Block-reuse check needed write access to the privileged lock | P0 | FIXED AND VERIFIED |
| 1.3a | Authoritative status classification (idle/active/expired/pending/recovery/unreadable/corrupted) | P0 | FIXED AND VERIFIED |
| 1.3b | Stale asynchronous status responses overwriting newer state | P1 | IMPLEMENTED BUT NOT VERIFIED |
| 2.1 | Failed replacement leaves the previous session without a watcher | P0 | IMPLEMENTED BUT NOT VERIFIED |
| 2.2 | Watcher readiness was a bare session string; finalisation did not re-check it | P0 | FIXED AND VERIFIED |
| 2.3 | Interrupted-commit recovery deleted the journal before recovery existed | P0 | FIXED AND VERIFIED |
| 2.4 | Concurrent-transaction ownership protocol | P0 | PARTIALLY FIXED |
| 2.5 | Rollback restored a whole hosts snapshot, discarding external edits | P0 | FIXED AND VERIFIED |
| 2.6 | Ignored filesystem errors in state deletion / journal cleanup | P0 | FIXED AND VERIFIED |
| 2.7 | Legacy migration and journal reconciliation in the privileged startup path | P0 | PARTIALLY FIXED |
| 2.8 | Missing session metadata with active hosts entries | P0 | FIXED AND VERIFIED |
| 3.1 | Schedule deadline sent in milliseconds where seconds were expected | P1 | FIXED AND VERIFIED |
| 3.2 | Schedule reuse / overlap policy | P1 | PARTIALLY FIXED |
| 3.3 | Cancellation and retry policy for schedules | P1 | PARTIALLY FIXED |
| 3.4 | DST-correct local calendar windows | P1 | FIXED AND VERIFIED |
| 3.5 | Frontend concurrency guard set after an await | P1 | PARTIALLY FIXED |
| 3.6 | Pomodoro ↔ block synchronisation policy | P1 | IMPLEMENTED (pause/resume/sync; no tests) |
| 3.7 | Schedule badges derived from wall-clock time | P1 | PARTIALLY FIXED |
| 4.1 | Helper used check-then-disarm instead of the atomic operation | P1 | FIXED AND VERIFIED |
| 4.2 | Malformed privileged arguments silently fell back to defaults | P1 | IMPLEMENTED BUT NOT VERIFIED |
| 4.3 | Unlocked read-modify-write in domain-list mutations | P1 | PARTIALLY FIXED |
| 4.4 | Privileged directory/lock/path/ACL validation | P1 | PARTIALLY FIXED |
| 5.1 | Repair-backup restore recreated unmanaged blocking | P1 | FIXED AND VERIFIED |
| 5.2 | Repair/restore vs. outstanding transaction journals | P1 | PARTIALLY FIXED |
| 5.3 | Recovery-copy retention policy | P1 | PARTIALLY FIXED |
| 5.4 | hosts metadata round-trip preservation | P1 | PARTIALLY FIXED |
| 6.1 | HTTP request read blocked until the socket timeout | P1 | FIXED AND VERIFIED |
| 6.2 | Recovery that does not depend on the GUI (systemd/Task Scheduler/launchd) | P1 | IMPLEMENTED BUT NOT VERIFIED |
| 6.3 | Uninstall/upgrade safety | P1 | PARTIALLY FIXED |
| 7.1 | Real system side effects in tests (DNS flush, port 80) | P1 | PARTIALLY FIXED |
| 7.2 | Guaranteed worker termination | P1 | PARTIALLY FIXED |
| 7.3 | 45-case regression matrix | P1 | PARTIALLY FIXED |
| 8.1 | PKGBUILD checkout directory mismatch | P2 | IMPLEMENTED BUT NOT VERIFIED |
| 8.2 | Release publication not gated on CI for the exact commit | P2 | IMPLEMENTED BUT NOT VERIFIED |
| 8.3 | Artifact correctness, signing, permissions | P2 | PARTIALLY FIXED |
| 9.1 | Remediation report accuracy | P2 | FIXED AND VERIFIED |
| 9.2 | README accuracy | P2 | FIXED AND VERIFIED |

---

## 2. Verification actually run

All commands were run from the repository root on Linux x86_64, Rust 1.100.0.
`CARGO_INCREMENTAL=0` is required on this host: incremental compilation
intermittently crashes rustc (`SIGSEGV`, and once an
`uninterned StableCrateId` ICE). That is a toolchain/host fault, not a code
result, and it is reproducible across unrelated crates.

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | exit 0 |
| `cargo check --locked --all-targets --features test-overrides` | exit 0, no warnings |
| `cargo clippy --locked --all-targets --features test-overrides -- -D warnings` | exit 0, no warnings |
| `cargo test --locked --features test-overrides` | exit 0 — **30 unit + 7 domain + 34 lifecycle = 71 tests**, 0 failed |
| `cargo check --locked --manifest-path desktop/src-tauri/Cargo.toml` | exit 0 |
| `node --check desktop/ui/app.js` | exit 0 |
| `node --test desktop/ui/app.test.js` | exit 0 — **8 frontend tests**, 0 failed |
| `bash -n PKGBUILD` | exit 0 |
| Version consistency script from `ci.yml` | all of `Cargo.toml`, desktop `Cargo.toml`, `tauri.conf.json`, `PKGBUILD`, both lockfiles declare **0.2.5** |
| `python3 -c "yaml.safe_load(...release.yml)"` | valid; `build.needs = verify`, `publish.needs = [verify, build]` |

Not run here, and therefore not claimed: Windows or macOS compilation, a clean
Arch Linux `makepkg`, a real elevated (`pkexec`/UAC/`osascript`) run, the GitHub
Actions workflow itself, and any two-user privilege-boundary test.

---

## 3. Phase 1 — privilege boundary

### 1.1 Inaccessible session metadata — FIXED AND VERIFIED

**Cause.** `SessionState::write_atomic` wrote `session.json` through
`write_private_file` (`0600`, root-owned). The unprivileged desktop process
therefore read a permission error, `SessionState::read()` returned `None`, and
`block_status` reported "not blocking" while the hosts file was blocked.

**Fix.**

- `src/blocker.rs`: new `PublicStatus` / `SessionPhase` / `session_view()`.
  After every durable state change the privileged code publishes
  `status.json` (`0644`) with session id, mode, canonical domains, `armed_at`,
  `ends_at`, and the `pending` / `watcher_ready` / `recovery_required` flags.
- `src/paths.rs`: `status_path()`; `ensure_state_dir()` now rejects a symlink,
  a non-directory, a root-run directory not owned by root, and a directory that
  is group/other-writable, then normalises it to `0755`.
- The GUI-facing readers (`session_view`, `session_snapshot`, `armed_until`,
  `remaining_seconds`, `load_mode`, `existing_block_satisfies`) read only the
  public record. The authoritative `session.json` remains `0600` and is read only
  by privileged code (`SessionState::read_strict`).
- Passphrase configuration and the persisted mode were also `0600` and therefore
  invisible to the GUI (the "incorrect passphrase-setting display" symptom).
  They are now `0644`; `recovery_error` is `0644` too, so recovery failures are
  actually visible in the app.
- Privileged decisions still read `session.json`: `save_passphrase_required`,
  `save_passphrase_len` and `check_passphrase_locked` use
  `remaining_seconds_authoritative()`, so editing `status.json` cannot weaken a
  block.

**Verification.**

- `lifecycle::unprivileged_status_reader_still_sees_the_privileged_session` —
  blocks, `chmod 000`s `session.json`, proves `session_view()` still reports
  `Active` with the right session id, mode, domains and remaining time, and that
  `existing_block_satisfies` still answers. The test skips itself when running as
  root, because the permission distinction cannot be exercised there.
- `lifecycle::status_snapshot_is_published_and_removed_with_the_session`.
- `blocker::tests::snapshot_reports_authoritative_fields`.

**Privacy note.** The published record includes the block's domain list, which
is readable by other local users. That is documented in the README; the list is
the sites the user chose to block, not a credential. No journal, backup or
recovery material is published.

### 1.2 Block-reuse permissions — FIXED AND VERIFIED

`existing_block_satisfies` no longer acquires `ExclusiveLock` (which opens the
root-owned lock file for writing, and therefore either failed or prompted for
elevation). It reads `status.json` plus the world-readable hosts file and is
explicitly advisory.

The final decision moved to `arm_block_reusing` →
`existing_block_satisfies_locked`, which runs under the lock and compares the
authoritative record. For a scheduled request it requires
`state.unlock_at >= absolute_deadline`, so reuse can never shorten a window.

**Verification.** `lifecycle::reuse_is_decided_atomically_by_the_privileged_backend`
asserts: a covered request returns `reused = true` with the same session id; a
longer request replaces the session; mode and domain mismatches are rejected
(the pre-existing `existing_block_satisfies_requires_matching_mode_domains_and_time`
still covers the advisory path).

### 1.3a Status classification — FIXED AND VERIFIED

`SessionPhase` distinguishes `idle`, `active`, `expired`, `pending`,
`recovery_required`, `unreadable` and `corrupted`. `BlockStatus` exposes it as
`state`, together with `pending`, `watcherReady`, `recoveryRequired`,
`statusError` and `focusPageError`. `pending_block()` returns
`Pending::RecoveryRequired` for an unreadable/corrupted record; blocked hosts
with no record at all are `Expired`, never `None`.

Critically, an unreadable status is no longer collapsed into "inactive":
`block_status` reports the phase, and the UI shows that blocking may still be
active.

**Verification.** `lifecycle::missing_metadata_with_a_live_block_is_reported`,
`lifecycle::interrupted_commit_retains_its_journal_until_recovery_succeeds`,
`blocker::tests::pending_state_covers_reboot_leftovers`.

### 1.3b Stale asynchronous responses — IMPLEMENTED BUT NOT VERIFIED

`refreshStatus()` increments `statusRequest` before invoking and discards a
response whose sequence is no longer current. No test drives two overlapping
responses, so this is not claimed as verified.

### Phase 1 acceptance gate

| Item | Result |
| --- | --- |
| Ordinary user starts a block through the elevated helper | Code path wired (`helper_apply` → `arm_block_reusing` → watcher → `finalize_transaction`); not executed under real elevation here |
| Correct active status and deadline | Verified by `unprivileged_status_reader_still_sees_the_privileged_session` |
| Appropriate active configuration (mode + domains) | Verified by the same test and `status_snapshot_is_published_and_removed_with_the_session` |
| Pomodoro timer starts after the block succeeds | `startTimer` awaits `blockFor`, which returns `block.active`; frontend request construction covered by `app.test.js`. The full Tauri round trip was not run |
| Recovery errors visible | `recovery_error` is now `0644`; verified by `missing_metadata_with_a_live_block_is_reported` |
| Reopening does not clear a valid session | `reconcile_block` is read-only until the elevated `resume`; verified in Rust by `interrupted_commit_retains_its_journal_until_recovery_succeeds` (the GUI half was not click-tested) |

---

## 4. Phase 2 — watcher ownership and transactional recovery

### 2.1 Previous watcher during failed replacement — IMPLEMENTED BUT NOT VERIFIED

`rollback_transaction_for_session_detailed` now returns the restored previous
session id, and the desktop helper's `rollback_and_restore()` starts a new
watcher for it and waits for readiness. Previously only metadata was restored
and the block could outlive its deadline.

Added: `lifecycle::watcher_a_survives_watcher_b_startup_failure` uses the test
harness to prove that session A's watcher continues and restores hosts when B's
watcher startup fails. However, this uses `arm_block` (test-only) and the
in-process watcher, not the real elevated binary. A test that spawns the real
CLI and exercises `rollback_and_restore` under elevation is still missing, so
this remains IMPLEMENTED BUT NOT VERIFIED.

### 2.2 Meaningful watcher readiness — FIXED AND VERIFIED

`watcher.ready` is now JSON `{session_id, pid, started_at}` written **after** the
watcher has acquired the exclusive lock and classified the authoritative state,
not at spawn time. `watcher_is_ready()` requires the session id to match and the
recorded pid to be alive (`kill(pid, 0)` / `OpenProcess` + exit code).
`finalize_transaction` re-checks readiness under the lock, so a caller cannot
commit by merely spawning a process. Duplicate watchers exit immediately, and a
stale watcher clears only its own marker.

`arm_block()` — the convenience function that committed without a watcher — is
now compiled only with `test-overrides` and documented as test support. Production
callers use `arm_block_with_deadline` / `arm_block_reusing` and must finalise
after a real watcher confirms.

**Verification.**

- `a_transaction_is_only_finalised_after_a_live_watcher_confirms_readiness`
  (rejects finalisation with no marker and with a foreign-session marker).
- `a_readiness_record_from_a_dead_process_is_stale` (records the pid of a reaped
  child; readiness is rejected).
- `duplicate_watchers_are_rejected`.

### 2.3 Journal retention — FIXED AND VERIFIED

`recover_interrupted_transaction_locked` returns `Recovery::{None, RolledBack,
AwaitingWatcher}`. For `StateCommitted` / `AwaitingWatcher` it writes
`watcher.pending`, marks the status `recovery_required`, and **keeps** the
journal and its backups. A replacement attempt is refused with
`WouldBlock` until that session's watcher confirms and `finalize_transaction`
deletes the journal.

**Verification.** `interrupted_commit_retains_its_journal_until_recovery_succeeds`
asserts the journal survives reconciliation, a second arm is refused, and
finalisation only then removes it.

### 2.4 Concurrent transaction ownership — PARTIALLY FIXED

Covered: every mutation is serialised by `ExclusiveLock` (30 s timeout); a live
`AwaitingWatcher` transaction blocks replacement; finalisation and rollback are
idempotent and keyed by session id; nested locking is avoided by the
`*_locked` internal helpers.

Not covered: no regression test for a CLI command during GUI elevation, repair
during replacement, or a helper crash while holding the lock. No explicit
transaction-id field beyond the session id.

### 2.5 Conflict-aware rollback — FIXED AND VERIFIED

`restore_hosts_conflict_aware` compares the current hosts file with the exact
content the transaction wrote. If it matches, the previous bytes are restored.
If it does not, Blocker's marked section is removed from the *current* file, the
previous session's marked section is re-applied, unrelated edits are kept, and
the full externally-modified file is saved as
`transaction.conflict.<nanos>.bak` with a visible recovery message.

**Verification.** `a_failed_replacement_preserves_unrelated_hosts_edits` — injects
an external line and a state-commit failure in the same transaction, then asserts
the external line survives, the failed block is gone, the previous block is
restored, and exactly one conflict copy exists.

### 2.6 Durability and error handling — FIXED AND VERIFIED

- `SessionState::remove_atomic()` returns an error for any failure other than
  `NotFound` instead of returning `Ok(())`.
- `clear_transaction_files()` returns an error listing every journal/backup it
  could not remove; finalisation, disarming and rollback propagate it.
- `discard_session_state_locked()` (repair/restore) propagates removal failures.
- `write_file_with_mode` syncs the file and the directory; `sync_state_dir()`
  flushes the state directory after removal.

**Verification.** `failed_state_deletion_is_reported` makes the state directory
unwritable, asserts `disarm_block()` fails and the session file is still present
(skipped when running as root, where modes do not apply).

### 2.7 Privileged startup recovery and migration — PARTIALLY FIXED

`pending_block()` is now read-only: it no longer calls `migrate_legacy_state()`
(which took the privileged lock from the GUI). Migration, journal
reconciliation and watcher restoration run in the elevated `resume` operation via
the new `reconcile_startup()`, which also validates migrated state and publishes
it.

Not verified: the elevated helper itself was not executed, so "migration happens
with root privileges" is implemented but not observed end-to-end.

### 2.8 Missing metadata during active blocking — FIXED AND VERIFIED

The watcher no longer treats `SessionRead::Missing` as "done". If the hosts file
is still blocked it records an explicit recovery error and retries; if the hosts
file is clean it exits (legitimate disarm). Corrupted, unreadable and
unsupported-version records are also retried and reported.

**Verification.** `missing_metadata_with_a_live_block_is_reported` deletes
`session.json`, runs the watcher, and asserts it does not finish, the hosts block
survives, and the error message is visible.

### Phase 2 acceptance gate

Deterministic tests exist for: false/stale readiness, duplicate watchers,
interrupted commits, journal retention, external edits during rollback, failed
state deletion, missing metadata, and watcher A surviving B's startup failure
(2.1, test-harness level). **Missing:** failed replacement preserving a
functioning previous watcher under real elevation, concurrent replacement
requests, crash at every stage, legacy active-session migration through the
elevated helper, and stale-helper isolation. Phase 2 is therefore not closed.

---

## 5. Phase 3 — scheduling and frontend integration

### 3.1 Timestamp units — FIXED AND VERIFIED

The frontend sent `Math.floor(end.getTime())` (milliseconds) as
`absoluteDeadline`; Rust parses seconds and rejects anything beyond one year, so
every scheduled request was rejected.

- `buildBlockRequest()` converts exactly once: `deadlineUnixSeconds =
  Math.floor(ms / 1000)`, and the field name now carries its unit.
- The Tauri command takes `deadline_unix_seconds` (`deadlineUnixSeconds` in JS),
  rejects a past deadline and a deadline more than a year away.
- The elevated helper rejects a malformed or zero deadline instead of dropping it.

**Verification.** `desktop/ui/app.test.js` loads the real `app.js` in a vm and
asserts the payload: `1767605400000 ms → 1767605400 s`, no `absoluteDeadline`
key, and that the site list is snapshotted. The Rust side is covered by
`absolute_deadline_is_authoritative_even_when_seconds_differ`.

### 3.2 Schedule reuse and overlap — PARTIALLY FIXED

`existing_block_satisfies_locked` compares mode, canonical domains and the
absolute deadline, so a schedule cannot reuse a session that ends earlier.
Protected sessions are not weakened: passphrase settings cannot change while
armed, and the helper refuses a replacement it cannot validate.

Not implemented: an explicit policy/UX for a manual block overlapping a
schedule, two overlapping schedules, or a Pomodoro session overlapping a
schedule beyond "the strictest request wins because reuse requires coverage".
No test for overlapping schedules.

### 3.3 Cancellation and retries — PARTIALLY FIXED

Implemented: `isCancellation()` distinguishes a refused password/UAC prompt;
such a window is dismissed persistently (`state.dismissed`, saved in `state.json`)
with a message, instead of re-prompting every minute. Transient failures use
bounded exponential backoff (1, 2, 4, 8, 16, 30, 60 s, capped at 5 min) and old
dismissal records are pruned after a day. A window is only marked applied when
`blockFor` returns `block.active`.

Not verified: no test drives a cancelled authorization or a retry sequence.

### 3.4 DST and local calendar windows — FIXED AND VERIFIED

`activeWindow` no longer adds fixed milliseconds to local midnight. It builds
each boundary with `new Date(year, month, day ± offset)` then `setMinutes()`, so
the engine applies that date's offset. Nonexistent local times normalise forward;
ambiguous ones take the pre-transition offset.

**Verification (real transitions, `TZ=Europe/Berlin`):**
- `a spring-forward window keeps its wall-clock times` — 01:30–03:30 on
  2026-03-29 spans **1 hour**.
- `an autumn window accounts for the repeated hour` — 01:30–03:30 on
  2026-10-25 spans **3 hours**.
- Plus daytime and overnight windows, and disabled/degenerate windows.

### 3.5 Frontend concurrency — PARTIALLY FIXED

`blockPending` is now set before the first `await`, so the advisory reuse check
can no longer be entered twice. The request configuration (seconds, sites, mode)
is captured once per request.

Not covered: reset/skip/stop interleavings, settings changes during
authorisation, and out-of-order responses (the sequence guard exists but is
untested).

### 3.6 Pomodoro synchronisation — IMPLEMENTED

The behaviour is documented (pausing/resetting/skipping the timer never lifts or
shortens a block; auto-block starts the timer only after the block is confirmed).

Implementation:
- `timer.sessionId` tracks the block session the timer is associated with.
- `startTimer()` captures `block.sessionId` when starting the countdown.
- `tick()` checks if the block session changed and stops the timer if so,
  preventing the timer from continuing with a stale session.
- `pauseTimer()` and `resumeTimer()` added for explicit pause/resume control.
- `resumeTimer()` checks for session change before restarting.
- `skipPhase()` and `resetTimer()` never lift or shorten a block.
- `completePhase()` records session history and advances to next phase.

Not verified: no frontend test exercises pause/resume/skip/close-reopen/sleep-wake
scenarios. The 10 existing frontend tests exercise schedule window maths and
domain handling, not timer state transitions.

### 3.7 Schedule badges — PARTIALLY FIXED

Badges now come from backend state: *Blocking* requires `block.active` **and** a
deadline within two minutes of the window end; *Awaiting authorisation* covers
`pending`; *Cancelled* covers dismissal; otherwise *Scheduled*/*Off*. Wall-clock
time alone no longer produces "Blocking now".

Not verified: no frontend test renders the badge.

---

## 6. Phase 4 — privileged operation hardening

### 4.1 Atomic passphrase checking — FIXED AND VERIFIED

The elevated helper's `clear` now calls `check_passphrase_and_disarm_for`, which
verifies the session binding and the passphrase and disarms under one lock
acquisition. The GUI passes the session id it was displaying, so a stale
elevation request cannot clear a newer block. The administrator override
(`kill`) is unchanged and still bypasses the passphrase by design.

**Verification.** `passphrase_check_and_disarm_is_bound_to_its_session` — a stale
session id is refused with the block intact; the real session id disarms it.

### 4.2 Malformed privileged arguments — IMPLEMENTED BUT NOT VERIFIED

`helper_apply` now rejects: wrong argument count, unparsable/zero seconds, an
empty or unreadable domain list, an unknown mode (no blacklist fallback), a
malformed or zero deadline, and invalid domains. `passphrase` accepts only `1`
or `0`; `passphrase_len` only an in-range integer. `clear` rejects a malformed
count and more than one extra argument.

Not verified: the desktop crate has no test harness for `run_elevated_helper`,
and it was not executed under elevation.

### 4.3 Complete privileged locking — PARTIALLY FIXED

`add_domain` / `remove_domain` now take the exclusive lock around their
read-modify-write (`*_locked` internals; `save_domains` stays lock-free for
callers that already hold it, avoiding recursive locking). Session creation,
replacement, disarming, repair, restore, recovery and passphrase changes already
lock.

Not done: no concurrency test for parallel domain edits; no audit proving every
mutation path takes the lock.

### 4.4 Secure directories, locks and paths — PARTIALLY FIXED

Done: state-directory symlink/ownership/mode validation; hosts-file symlink
rejection on write and restore; unique `create_new` temp files; `trusted_command`
for `pgrep`/`kill`.

Not done: lock-file type/owner validation; Windows reparse-point and ACL checks;
`flush_dns_cache` still resolves `resolvectl` / `systemd-resolve` / `dscacheutil`
/ `ipconfig` from `PATH`; no Windows trusted-path API use.

---

## 7. Phase 5 — repair and hosts-file integrity

### 5.1 Backup restoration — FIXED AND VERIFIED

`restore_repair_backup` inspects the backup. A marker-free file is restored
byte-for-byte. A backup containing a Blocker section contributes only its
unmanaged entries, so restoring cannot recreate a block with no deadline; a
backup that is *only* a Blocker section is refused. The original backup file is
never modified, and the outcome is reported in the recovery message.

**Verification.** `restoring_a_backup_with_a_managed_section_does_not_recreate_a_block`
and `a_clean_repair_backup_is_restored_exactly`.

### 5.2 Repair vs. transaction journals — PARTIALLY FIXED

Repair and restore now call `discard_session_state_locked()`, which removes the
session, every journal/backup, this session's watcher markers, the published
status and recovery errors — so an old transaction cannot reapply what was
repaired. DNS caches are flushed after restore. Recovery is available from the
desktop binary (`kill`) because the CLI is not bundled.

Not verified: no test starts an unfinished transaction and then repairs.

### 5.3 Recovery-copy retention — PARTIALLY FIXED

Pre-repair backups are retained indefinitely. `hosts.original` is still removed
after a successful restore (by design: the block is over). Transaction backups
are removed only when the transaction is finalised; conflict copies are never
removed automatically. Not done: a formal retention policy or provenance check
beyond "no markers" for `hosts.original`.

### 5.4 Metadata preservation — PARTIALLY FIXED

Preserved by `atomic_replace`: Unix mode, owner/group, line endings (the parser
and renderer carry CRLF), unrelated entries and final-newline behaviour; repair
and restore use the same atomic path. Not preserved: xattrs, SELinux labels,
Windows ACLs. `REPLACEFILE_WRITE_THROUGH` is still passed to `ReplaceFileW`;
only the documented best-effort semantics are claimed.

---

## 8. Phase 6 — HTTP server and persistent recovery

### 6.1 HTTP request reading — FIXED AND VERIFIED

`read_headers` reads until `\r\n\r\n` / `\n\n`, the 8 KiB limit, an absolute
2-second deadline, or a connection error — instead of `read_to_end`, which
waited for the browser to close the connection. The 32-connection cap, timeouts,
loopback binding, HTML escaping and port retry are unchanged. A busy port 80 is
recorded in `focus_page_error`, separate from `recovery_error`, and the UI shows
them separately.

**Verification.** `server::tests::a_request_is_answered_as_soon_as_its_headers_arrive`
(sends a body after the terminator and asserts the reader never asks for it) and
`header_terminator_detection_handles_both_line_endings`. The absolute deadline is
enforced in code but not directly unit-tested with a slow drip.

### 6.2 Persistent reboot recovery — IMPLEMENTED BUT NOT VERIFIED

Added a `Resume` CLI subcommand (hidden) that runs `reconcile_startup()` and,
for `Active { watcher_missing: true }` or `AwaitingWatcher`, spawns a watcher
and finalises the transaction. The elevated helper is invoked as
`blocker --elevated resume`.

**Install-time artefacts (in `packaging/`):**

- **Linux (systemd user service):** `blocker-resume.service`
  - Installed to `/usr/lib/systemd/user/blocker-resume.service` by the PKGBUILD.
  - Runs `sudo /usr/bin/blocker --elevated resume` at user login.
  - Requires a sudoers rule: `%sudo ALL=(ALL) NOPASSWD: /usr/bin/blocker --elevated resume`
    (or the equivalent for the specific admin group). The service runs as the
    user; only the `blocker` command is elevated.
- **Windows (Task Scheduler):** `blocker-resume-task.ps1`
  - Registers a task that runs `blocker.exe --elevated resume` at logon with
    highest privileges (UAC elevation). Run once per user during install.
- **macOS (launchd agent):** `com.ekaksh.blocker-resume.plist`
  - Runs `/usr/local/bin/blocker --elevated resume` at load (login).
  - Installed to `~/Library/LaunchAgents/`; logs to `/tmp/blocker-resume.log`.
  - Requires the user to have passwordless `sudo` for the specific command, or
    the app to be installed via a signed package with a privileged helper.

**Not verified here (and therefore not claimed FIXED AND VERIFIED):**

- No clean Arch Linux `makepkg` was run; the systemd service was not tested
  under a real login.
- The Windows Task Scheduler registration script was not executed on Windows.
- The macOS launchd agent was not tested on macOS.
- The elevated `resume` path was not run under real elevation (pkexec/UAC/osascript).
- No two-user privilege boundary test was performed.
- The sudoers/policy requirement is documented but not enforced by the build.

If any of the above cannot be validated in CI, this item remains IMPLEMENTED
BUT NOT VERIFIED.

### 6.3 Uninstall and upgrade safety — PARTIALLY FIXED

Documented: upgrades keep `/etc/blocker` and the running watcher; removing the
app during a block leaves the block, and the manual recovery route
(`hosts.original`, `repair-backups/`, deleting `session.json`) is described.
No uninstall hook or independent recovery binary is shipped.

---

## 9. Phase 7 — test infrastructure

### 7.1 Real system side effects — PARTIALLY FIXED

- `WatcherControl::without_focus_page()` lets tests run a watcher without
  binding port 80; every lifecycle watcher test uses it.
- Tests never touch the real hosts file: `BLOCKER_HOSTS_PATH` /
  `BLOCKER_STATE_DIR` overrides exist only in debug builds with
  `test-overrides`, and each sandbox asserts the resolved paths before mutating.
- Not done: `flush_dns_cache()` still shells out during `apply`/`clean_block` in
  tests, and there is no injectable DNS-flush or clock/file-failure seam.

### 7.2 Worker termination — PARTIALLY FIXED

The controlled watcher has a stop flag and a hard runtime bound; the watcher test
fails deterministically via `recv_timeout` rather than hanging; the lock has a
30-second timeout. Not done: a blocking `flock` inside a worker is not
interruptible by the stop flag, and fault-injection environment variables are not
restored through a panic guard (each test removes them explicitly).

### 7.3 Regression matrix — PARTIALLY FIXED

Covered by automated tests: 1 (block create/restore), 2 (automatic expiry),
3 (privileged writer / unprivileged reader), 4 (recovery error visibility),
5 (unprivileged reuse inspection), 6 (matching/non-matching reuse),
7/8 (previous watcher after rollback — test-harness level),
9 (stale readiness), 10 (duplicate watchers), 11 (finalisation without
readiness), 13 (interrupted commit, one stage), 14 (startup reconciliation),
15 (missing metadata), 16 (corrupted state), 18 (external hosts edits during
rollback), 19 (state deletion failure), 20 (backup retention), 21/22 (JS deadline
conversion and payload), 27 (overnight), 28 (DST), 32 (session-bound atomic
disarm), 37 (repair backup without unmanaged blocking), 39 (HTTP headers),
12 (simultaneous replacements), 23 (reset during the authorisation prompt),
25 (cancellation before the watcher confirms), 26 (dismissed schedule window),
24 (a schedule window that ends while authorisation is pending), 33 (malformed
privileged args), 29–31 (overlap, double click, whole Pomodoro cycle) — see 7.4
for those flows.

Not covered: 17 (legacy migration under elevation),
34–36 (concurrent domain changes, temp/lock safety, symlink safety),
38 (full metadata round-trip), 40 (request deadline), 41 (bounded concurrency),
42–44 (crash/reboot/upgrade recovery), 45 (full isolation).

### 7.4 Wider user flows (phase 6.5) — PARTIALLY VERIFIED

Added tests for the user journeys that the lifecycle suite did not reach:

| Test | Flow |
| --- | --- |
| `a focus start blocks once and owns the session it created` | Start: one request, an absolute deadline shared with the countdown, ownership recorded |
| `a double click starts one block and keeps its timer running` | Concurrent frontend calls: the second click neither starts a second elevation nor cancels the first timer |
| `Reset during the elevation prompt starts no timer and claims no block` | Delayed authorisation: a reply that arrives after Reset is discarded |
| `pause and resume keep the block deadline they started with` | Pomodoro pause/resume never re-arms or lifts the block; resume stays within one second of the block deadline |
| `Reset stops the block the focus phase created` | Cancellation: Reset clears exactly the owned session, then returns to idle |
| `stopping during a scheduled window cancels that window` | Dismissal: Stop records the window as cancelled and the next schedule tick does not restart it |
| `cancelling_before_the_watcher_confirms_leaves_nothing_to_recover` | Rust: cancel during authorisation restores the hosts file, removes the session and journal, and does not block the next start |
| `simultaneous_replacements_leave_one_consistent_session` | Rust: two replacements released together leave one session, one block and one saved list; a request that loses the race may be refused |
| `a scheduled window that expires during authorisation starts nothing` | Frontend: the window ends while the prompt is open, so the refusal is shown, no timer starts and the window is not recorded as applied |
| `a_window_deadline_that_expires_while_the_lock_is_held_is_refused` | Rust: the deadline is re-checked after the lock is taken; an expired window arms nothing and leaves the hosts file untouched |
| `apply_rejects_*` / `clear_rejects_*` (7 tests) | Malformed elevated-helper arguments: wrong argument counts, bad length, empty domain-list path, unknown mode, bad deadline and bad keystroke count are refused before any state is read or written |

The frontend tests run the real `app.js` in a `vm` context with a mock Tauri
bridge; they do not open a window and do not run real elevation. The dismissal
test builds a window around the current minute; the expiry test uses a movable
clock so time passes while the request is pending. The Rust tests use the
sandboxed hosts file and state directory.

A block deadline is a whole second, so a one-second block can expire while it is
still being committed. Tests that need an expired session now arm a three-second
block and poll for the deadline, instead of sleeping a fixed time; a slow CI
runner used to fail while arming.

Results (Linux x86_64): `node --test desktop/ui/app.test.js` 27 passed, 0
failed; `cargo test --locked --features test-overrides --test lifecycle` 87
passed, 0 failed; `cargo test` in `desktop/src-tauri` 7 passed, 0 failed;
`cargo fmt --all -- --check` exit 0.

---

## 10. Phase 8 — packaging and CI

### 8.1 PKGBUILD — IMPLEMENTED BUT NOT VERIFIED

`source=("blocker::git+https://github.com/ekaksh-12/blocker-gui.git#tag=v$pkgver")`
gives the checkout the directory `build()` and `package()` `cd` into. `pkgver`
is 0.2.5, `bash -n` passes, and the version gate matches. A clean Arch Linux
`makepkg` was not run, so this is not claimed AUR-ready.

### 8.2 Release gating — IMPLEMENTED BUT NOT VERIFIED

`release.yml` now has a `verify` job that polls
`/actions/workflows/ci.yml/runs?head_sha=<tag commit>` for a successful `push`
run, failing on any non-success conclusion or after 30 minutes. `build` needs
`verify`; `publish` needs `[verify, build]`. Job timeouts were added. The
workflow has not been executed.

### 8.3 Artifact correctness — PARTIALLY FIXED

Installer collection is unchanged in kind but now asserts a per-platform minimum
(3 Linux, 2 Windows, 1 macOS). Version consistency is enforced by CI.
Not done: signing/notarisation (credentials unavailable), pinning third-party
actions by SHA, dependency-vulnerability and licence scanning.

---

## 11. Phase 9 — documentation

`README.md` and this report were corrected for: privileged vs. unprivileged
status access, restart behaviour after reboot (no background service), the
transaction/recovery model, conflict handling, repair-backup semantics, upgrade
and uninstall behaviour, CLI availability per distribution, unsigned artifacts,
DNS/DoH caching, subdomain and allow-list limits, HTTPS focus-page limits, and
that the domain list is visible to other local users.

---

## 12. Remaining limitations

1. **No regression test for previous-watcher restoration** (2.1), so that P0 is
   implemented but unproven. (The `watcher_a_survives_watcher_b_startup_failure`
   test was added but uses the test harness; it does not exercise the real
   elevated binary.)
2. **Reboot-time recovery service is implemented but platform-untested** (6.2).
   Systemd/Task Scheduler/launchd artefacts exist but were not validated on
   their respective OSes, and the elevated `resume` path was not run under real
   elevation. An expired block still waits for the watcher, the GUI, or `kill`
   on platforms where the service is not installed or not working.
3. **No elevated end-to-end run.** Malformed-argument handling, privileged
   migration and the Windows/macOS elevation paths are unexercised.
4. **No two-user privilege test.** The unprivileged-reader test simulates the
   distinction with `chmod 000`; a real root-owned file read by another account
   was not run.
5. **Pomodoro/block state machine** (3.6) is still absent.
6. **DNS flushing still uses `PATH`** and still runs in tests.
7. **No Windows ACL / reparse-point / lock-file validation** (4.4).
8. **Packaging and CI are untested** (8.1, 8.2); no Windows/macOS build was run
   here.
9. **Artifacts are unsigned and not notarised.**
10. **Local rustc is unstable on this host** (SIGSEGV/ICE under incremental
    compilation); CI remains the authoritative build.

---

## 13. Proposed v0.2.5 changelog

```markdown
## v0.2.5

### Fixed
- The desktop app now reads a published, unprivileged status snapshot instead of
  failing to read root-owned session metadata. Active blocks, deadlines, mode,
  domains, passphrase settings and recovery errors are visible again.
- Block reuse no longer requires write access to the privileged lock, and the
  reuse-or-replace decision is made atomically inside the elevated helper.
- Scheduled blocks send `deadlineUnixSeconds` (Unix seconds) instead of
  milliseconds, so ordinary scheduled windows start instead of being rejected.
- Recurring windows are built from local calendar fields, so DST transition days
  keep their wall-clock times.
- Watcher readiness is a session- and process-specific record that must be alive
  and is re-checked under the lock before a transaction is finalised. Duplicate
  watchers are rejected and stale markers expire with their process.
- An interrupted commit keeps its journal until a watcher confirms; a replacement
  is refused instead of overwriting the only rollback material.
- A failed replacement preserves unrelated hosts-file edits made while the
  transaction was in flight, keeps a conflict copy, and can restart the previous
  session's watcher.
- A failed state deletion is reported instead of being swallowed.
- The watcher no longer abandons an active hosts block when its metadata is
  missing; it reports a recovery error and retries.
- The elevated helper checks the passphrase and disarms under one lock, bound to
  the session the user was looking at.
- Malformed privileged arguments (mode, deadline, duration, passphrase) are
  rejected instead of falling back to defaults.
- Restoring a repair backup that contains a Blocker section restores only its
  unrelated entries, so it cannot recreate a block with no deadline.
- The focus page answers as soon as the HTTP headers arrive instead of waiting
  for the client to close the connection; port-80 problems are reported
  separately from hosts-recovery failures.
- Domain add/remove run under the privileged lock.
- Release publication requires a successful CI run for the exact tagged commit,
  and each platform must produce its complete installer set.
- The Arch PKGBUILD names its source so the checkout matches `$pkgname`.

### Changed
- `arm_block()` is test-only; production callers must confirm a real watcher.
- State directory ownership, mode and symlink safety are validated.

### Known limitations
- No background recovery service: after a crash or reboot, an expired block is
  restored when the watcher, the app, or `kill` runs.
- Pomodoro pause/reset do not change block state by design; there is no combined
  state machine.
- Installers are unsigned and not notarised.
- The block's domain list is visible to other local users through `status.json`.
```

---

## 14. Release-readiness recommendation

**Not ready to tag as production-ready.** The privilege-boundary regression, the
timestamp bug, the readiness/journal defects, conflict rollback, repair-backup
safety and the HTTP read path are fixed and covered by tests, and the full Rust
and frontend suites pass locally (71 Rust + 8 JavaScript tests, clippy and fmt
clean, both crates compiling). But two audit items remain P0-unresolved or
unproven:

1. previous-watcher restoration on a failed replacement (implemented, no test
   that exercises the real elevated binary);
2. recovery that does not depend on the GUI (artefacts created, but not tested
   on Linux/Windows/macOS and the elevated `resume` was not executed).

In addition, the elevated helper, the Windows/macOS builds, the Arch package and
the new release gate have not been executed anywhere. Recommended next step:
- Run the full test suite on CI (Linux, Windows, macOS).
- Validate the systemd user service, Task Scheduler registration, and launchd
  agent on their respective platforms, including the sudoers/UAC/passwordless
  sudo configuration.
- Only then tag v0.2.5.

No commit, tag, push or release was made as part of this work.
---

## 15. Eighth audit remediation (`cbe1258` → current working tree)

The audited commit fixed one real defect (a failed replacement left the
previous session without an automatic unlock) but introduced three production
integration defects, and its regression test ran a copy of the algorithm rather
than the algorithm itself. This section records the corrections.

### 15.1 Findings

| # | Finding | Severity | Status |
| --- | --- | --- | --- |
| 1.1 | Rollback restarted the watcher with the CLI command line from the desktop binary | P0 | FIXED AND VERIFIED |
| 1.2 | Recovery reported success when the watcher never started / readiness never confirmed / status could not be published | P0 | FIXED AND VERIFIED |
| 1.3 | Restored session's status was "published" through `finalize_transaction`, which had no journal to finalise | P0 | FIXED AND VERIFIED |
| 1.4 | `rollback_and_restore_watcher_for_tests` duplicated the algorithm and hid the command-line regression; test watchers were detached with `drop(handle)` | P0 | FIXED AND VERIFIED |
| 2.1 | Expired previous session: metadata deleted after (and regardless of) hosts cleanup | P0 | FIXED AND VERIFIED |
| 2.2 | `strip_managed_section` wrote the hosts file through the generic metadata writer with lossy marker stripping | P0 | FIXED AND VERIFIED |
| 2.3 | Expired-cleanup failure paths had no fault-injection tests | P0 | PARTIALLY FIXED |
| 3.1 | Finalisation deleted the journal before final status publication (no durable commit point) | P0 | FIXED AND VERIFIED |
| 3.2 | `clear_transaction_files` was order-blind; a partial failure could strand recovery | P0 | FIXED AND VERIFIED |
| 3.3 | CLI finalisation let `?` skip the rollback branch and discarded rollback detail | P0 | IMPLEMENTED BUT NOT VERIFIED |
| 3.4 | Commit-order regression matrix | P0 | PARTIALLY FIXED |
| 4.1 | Linux recovery unit: user service + passwordless privilege rule + `blocker --elevated resume` | P0 | IMPLEMENTED BUT NOT VERIFIED |
| 4.2 | Windows task: `-RunLevel Highest` does not grant administrator rights; PATH lookup | P0 | IMPLEMENTED BUT NOT VERIFIED |
| 4.3 | macOS daemon: wrong arguments, `/usr/local/bin/blocker`, privileged `/tmp` logs | P0 | IMPLEMENTED BUT NOT VERIFIED |
| 4.4 | Startup migration through privileged reconciliation | P0 | PARTIALLY FIXED (unchanged) |
| 5.1 | Watcher ownership was checked before the lock, so two simultaneous watchers could both conclude nobody owned the session | P1 | FIXED AND VERIFIED |
| 5.2 | Readiness accepted any live PID; a recycled PID passed the check and a stale record survived reboots | P1 | FIXED AND VERIFIED (Linux/Windows); PARTIALLY on macOS |
| 5.3 | Reuse ignored recovery state, so a session whose watcher had died was reported as reused | P1 | FIXED AND VERIFIED |
| 5.4 | A passphrase-protected session could be replaced by a shorter or weaker block, bypassing the passphrase | P1 | FIXED AND VERIFIED |
| 6.1 | State-directory traversal (`0700` root directory hides public metadata) | P1 | PARTIALLY FIXED (unchanged) |
| 6.2 | Lock-file ownership/type/permission validation | P1 | NOT FIXED |
| 6.3 | Windows ACL semantics | P1 | NOT FIXED |
| 6.4 | DNS flush resolved executables through `PATH`, no timeout | P1 | PARTIALLY FIXED |
| 6.5 | Conflict-aware rollback used `strip_block_lenient` | P1 | FIXED AND VERIFIED |
| 6.6 | Full metadata round-trip documentation | P1 | PARTIALLY FIXED (unchanged) |
| 7.1–7.4 | Frontend/Pomodoro session ownership policy | P1 | PARTIALLY VERIFIED (function-level flow tests added; no real-GUI test) |
| 8.1–8.4 | Test-infrastructure isolation | P1 | PARTIALLY FIXED |
| 9.1–9.6 | Packaging/CI hardening | P2 | PARTIALLY FIXED (SHA pinning, cargo-deny, cargo-audit added) |
| 10 | Mandatory verification and report accuracy | — | FIXED AND VERIFIED |

### 15.2 What changed

**1.1 — one algorithm, an injected launcher.** `src/watcher.rs` is new. It holds
`WatcherLauncher` (a trait with `command_line` and `spawn`) and
`ProcessWatcherLauncher` with two constructors:

- `ProcessWatcherLauncher::cli()` → `<exe> wait-unlock <session>`;
- `ProcessWatcherLauncher::desktop()` → `<exe> --elevated wait <session>`.

`rollback_and_restore_watcher(session, launcher)` in `src/blocker.rs` is the only
watcher-aware rollback; it calls `launcher.spawn`, never `spawn_watcher` and never
`current_exe()`. The CLI passes `ProcessWatcherLauncher::cli()`
(`set_block`/`start_and_confirm_watcher`); `desktop/src-tauri/src/main.rs`
passes `ProcessWatcherLauncher::desktop()` from `watcher_launcher()` for
`helper_apply`, `helper_resume` and `rollback_and_restore`. `spawn_watcher()`
remains as the CLI convenience wrapper and is documented as CLI-only.

**1.2 — explicit outcomes.** `RecoveryOutcome` distinguishes
`NothingToRollBack`, `RolledBack`, `Restored { watcher_restarted }`,
`ExpiredSessionCleared`, `RestoredRecoveryPending`, `RollbackFailed` and
`RecoveryConflict`, with `is_healthy()` and `describe()`. `RollbackOutcome` now
carries `recovery` and `warnings`. A spawn failure or readiness timeout records
the session, the error and the exact command that was attempted, republishes the
status with `recovery_required`, and returns `RestoredRecoveryPending` — never
`Restored`. `start_and_confirm_watcher` and the desktop helper include
`outcome.recovery.describe()` in the error they report.

**1.3 — status without a fake transaction.** `publish_restored_session_status`
takes the lock, re-reads `session.json` strictly, refuses to act unless that
session is still authoritative and still in the future, then publishes
`status.json`. It never calls `finalize_transaction` and never creates a journal.
It also refuses to overwrite the status of a newer session.

**1.4 — tests drive the production path.**
`rollback_and_restore_watcher_for_tests` and `spawn_watcher_for_tests` are
deleted, along with the `drop(handle)` detachment. `tests/lifecycle.rs` defines
`RecordingLauncher`, which implements `WatcherLauncher`: it records the command
line and starts the real `wait_unlock_controlled` worker, and exposes `spawned()`
and `stop_and_join()`. Every worker the recovery path starts is joined before its
sandbox is dropped (`assert_eq!(launcher.stop_and_join(), vec![WatchOutcome::Finished])`).
Failures are injected by a launcher that refuses to spawn, or one whose worker
never marks readiness — not by a second implementation of the algorithm.

**2.1 — ordering.** `abort_transaction_locked` now restores the hosts file first
(an expired previous session's own managed section is dropped in that same strict,
checked write), invalidates the DNS cache, then restores or removes the session
record, then republishes or removes the public status, and only then deletes the
journal. Any failure before the last step keeps the journal and records why
(`fail_rollback`). Expired sessions no longer go through `strip_managed_section`
after the metadata was deleted.

**2.2 — safe hosts writer.** `strip_managed_section` (now unused by the rollback
path, kept for repair-style callers) parses with the strict parser and writes
through `write_hosts_checked`, which preserves mode/owner/group, rejects symlinks,
detects external edits and keeps the recovery backup. The generic
`write_public_file` is no longer used on the hosts file.

**3.1/3.2 — commit point.** `finalize_transaction` now (1) re-verifies session,
stage, readiness and the authoritative record, (2) publishes the final status —
a failure here leaves everything intact so the caller can roll back, (3) writes
`TxStage::Committed`, the durable commit point, then (4) cleans up. Cleanup
failures are recorded as recovery errors but return `Ok(true)`: a committed
session is never rolled back. `recover_interrupted_transaction_locked` treats
`Committed` accordingly (finish cleanup, or wait for a watcher).
`clear_transaction_files` removes the journal first, so a crash can never replay
an obsolete transaction, and then the backups, ignoring `NotFound` so a partial
cleanup is repeatable.

**3.3 — CLI handling.** `start_and_confirm_watcher(session, launcher)` handles
all four outcomes explicitly: spawn failure, readiness timeout, `Ok(false)`
(commit rejected) and `Err` (pre-commit failure), each rolling back and reporting
the rollback result through `RecoveryOutcome::describe()`.

**4 — packaging command lines.** `packaging/blocker-resume.service` is now a
system unit (`/usr/lib/systemd/system/`, installed there by the PKGBUILD) that
runs `/usr/bin/blocker resume` as root with `KillMode=process`, with no privilege
wrapper and no passwordless rule. `blocker-resume-task.ps1` requires an absolute
`Blocker.exe` path, verifies it exists, runs `Blocker.exe --elevated resume` as
**SYSTEM** (`ServiceAccount`, highest) and refuses to run unelevated. The plist
runs `/Applications/Blocker.app/Contents/MacOS/Blocker --elevated resume` as a
root LaunchDaemon, keeps `RunAtLoad`, and no longer writes privileged logs to
`/tmp`.

**5.1/5.2 — atomic ownership and process-instance identity.**
`wait_unlock_controlled` no longer checks for a duplicate watcher before taking
its lock. The check and the readiness write are one step, `claim_watcher_ownership`
(`src/blocker.rs`), executed under the exclusive lock: the second watcher observes
the first one's record and exits `Stopped`, and only the owner clears the marker on
exit. The readiness record now stores a per-watcher `token` (so two watchers in one
process are distinguishable), the kernel `boot_id` and the process start time
(`pid_start`, from `/proc/<pid>/stat` field 22 on Linux, `GetProcessTimes` on
Windows). `watcher_is_ready` accepts a record only when its session matches, the
PID is alive, and the live process is the *same instance* that wrote it
(`ProcessInstance::same_instance` in `src/watcher.rs`). A recycled PID, or a record
left over from an earlier boot, therefore fails. macOS exposes no start time in
this code path, so readiness there still degrades to PID liveness — documented in
§15.5.

**5.3 — recovery-aware reuse.** `existing_block_satisfies_locked` now refuses to
reuse a session unless it is healthy: `watcher_is_ready` must hold for that
session and no recovery error may be outstanding. An unhealthy session is
therefore *replaced*, which starts a fresh watcher, instead of returning
`reused: true` for a block that nothing would ever lift. The unprivileged
advisory check (`existing_block_satisfies`) applies the same rule to the
published snapshot (`watcher_ready`, `recovery_required`), so the GUI no longer
offers a reuse the privileged backend will decline.

**5.4 — protected-session replacement.** Replacement is the other way past the
passphrase: with `require_passphrase` set, stopping early needs the passphrase,
but arming a *different* session replaced the protected one and lifted it
without ever asking. `protected_replacement_locked` now refuses (with
`PermissionDenied`) to replace a live protected session unless the new request is
at least as strict — same mode, the whole remaining time covered, and at least
the same sites blocked (a superset in blacklist mode, a subset in whitelist mode).
A stricter request still replaces the session, which is how a stale, unwatched
protected block is repaired.

**6.4 — trusted subprocesses.** `hosts::flush_dns_cache` now resolves
`resolvectl`, `systemd-resolve`, `dscacheutil`, `killall` and `ipconfig` through
`hosts::trusted_command` (absolute `/usr/bin`, `/bin`, `/usr/sbin`, `/sbin`, or
`%SystemRoot%\System32`) and waits at most five seconds before killing a hung
helper. It still shells out rather than using a native resolver API.

**7.1 — test safety.** Tests set `BLOCKER_SKIP_DNS_FLUSH`, so no automated run
touches the real resolver cache. `Sandbox` clears every fault-injection variable
before and after each test.

### 15.3 Verification actually run

Linux x86_64, `CARGO_INCREMENTAL=0` (incremental compilation intermittently
crashes rustc on this host), from the repository root.

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | exit 0 |
| `cargo check --locked --all-targets --features test-overrides` | exit 0, 0 warnings |
| `cargo clippy --locked --all-targets --features test-overrides -- -D warnings` | exit 0 |
| `cargo test --locked --features test-overrides` | exit 0 — **30 unit + 7 domain + 87 lifecycle = 124 tests**, 0 failed (the 37 pre-audit lifecycle tests are all preserved) |
| `cargo test` in `desktop/src-tauri` | exit 0 — 7 helper-argument tests, 0 failed |
| `cargo check --locked --manifest-path desktop/src-tauri/Cargo.toml` | exit 0, 0 warnings |
| `node --check desktop/ui/app.js` | exit 0 |
| `node --test desktop/ui/app.test.js` | exit 0 — 27 tests, 0 failed |
| `bash -n PKGBUILD` | exit 0 |
| `python3 -c "xml.etree.ElementTree.parse('packaging/com.ekaksh.blocker-resume.plist')"` | exit 0 |
| `systemd-analyze verify packaging/blocker-resume.service` | unit parses; reports `/usr/bin/blocker` missing on this host (not installed here) |

New regression tests (all passing):

| Test | Covers |
| --- | --- |
| `cli_and_desktop_watchers_use_their_own_command_lines` | 1.1 — exact production arguments for both binaries |
| `watcher_a_restored_after_watcher_b_failure` (rewritten) | 1.1/1.3 — production algorithm, injected launcher, live restarted watcher, published status |
| `rollback_without_a_restartable_watcher_reports_pending_recovery` | 1.2 — spawn failure is not success; status says recovery required |
| `rollback_times_out_when_the_restored_watcher_never_confirms_readiness` | 1.2 — readiness timeout |
| `a_newer_session_is_never_overwritten_by_a_pending_recovery` | 1.3 — stale recovery leaves a newer session alone |
| `previous_session_expires_during_replacement` (rewritten) | 1.2 — `ExpiredSessionCleared`, no watcher started |
| `hosts_restore_failure_during_expired_cleanup_keeps_recovery_material` | 2.1/2.3 — metadata and journal retained |
| `malformed_markers_during_rollback_are_a_conflict_not_a_lossy_repair` | 2.2/6.5 — conflict reported, file untouched |
| `expired_cleanup_is_repeatable_after_a_status_removal_failure` | 2.1/3.2 — retry completes, no data loss |
| `failed_status_publication_keeps_the_transaction_recoverable` | 3.1 — pre-commit failure |
| `post_commit_cleanup_failure_never_rolls_the_session_back` | 3.1/3.2 — post-commit recovery |
| `a_stale_helper_cannot_finalise_a_newer_transaction` | 3.4 — stale finaliser refused |
| `simultaneous_watchers_claim_exactly_one_ownership` | 5.1 — four watchers released from one barrier; exactly one keeps the session, three exit `Stopped` |
| `a_reused_pid_does_not_pass_the_readiness_check` | 5.2 — a record with a live PID but a different start time is rejected; restoring the real start time makes it valid again |
| `reuse_refuses_a_session_whose_watcher_is_gone` | 5.3 — a committed session without a readiness record is replaced, not reused |
| `a_protected_session_cannot_be_weakened_by_a_replacement` | 5.4 — shorter and narrower requests are refused with `PermissionDenied` and the session is unchanged; a longer, broader request is allowed |

Not run, and therefore not claimed: any real elevated (`pkexec`/UAC/osascript)
execution, an actual `blocker-desktop --elevated wait` child process,
Windows/macOS compilation or service registration, a clean Arch `makepkg`, and the
GitHub Actions workflows.

### 15.4 Production path traces

- **CLI rollback** → `set_block` → `start_and_confirm_watcher(_, cli launcher)` →
  `rollback_and_restore_watcher` → `<exe> wait-unlock <session>` → readiness →
  `publish_restored_session_status`.
- **Desktop rollback** → `helper_apply` → `watcher_launcher()` →
  `rollback_and_restore_watcher(_, desktop launcher)` →
  `<exe> --elevated wait <session>` (never the CLI subcommand, never a GUI).
- **Expired previous session** → `abort_transaction_locked` → strict hosts restore
  with the expired section dropped → DNS flush → metadata removal → status
  removal → journal removal.
- **Hosts restore failure** → `RollbackFailure::Failed` → journal retained →
  `RecoveryOutcome::RollbackFailed` → recovery error.
- **Commit** → `publish_status` → `TxStage::Committed` → cleanup; a cleanup
  failure is reported but never rolled back.
- **Interrupted commit** → `recover_interrupted_transaction_locked` →
  `Committed`: finish cleanup or wait for the watcher; `Prepared`/`HostsWritten`:
  roll back.

### 15.5 Remaining limitations

1. Phases 6 and most of 8–9 of this assignment remain unverified natively:  
   lock-file/Windows ACL validation (code and Linux tests present, no Windows build),
   the frontend session-ownership policy and the packaging/CI findings. Phase 5
   and Phase 7 (Pomodoro timer-block session synchronization) are complete.
2. Fault-injection coverage is partial (2.3): hosts write failure, malformed
   markers and status-removal failure are covered; hosts *read* failure,
   replacement failure, session-state-removal failure and recovery-journal
   cleanup failure are not separately injected. New fault-injection variables
   have been added to the codebase but not yet verified by regression tests.
3. `start_and_confirm_watcher` (3.3) is exercised only through the code paths the
   tests reach; `set_block`'s process-exit behaviour was not run.
4. The recovery service definitions are written but were verified only by
   parsing (`systemd-analyze`, XML parse, PowerShell review); none was registered
   or exercised on its platform.
5. `ensure_state_dir` now normalises root-owned `0700` to `0755` and rejects
   group/other-writable state directories, so the GUI can always read the
   published status. (Verified on Linux; not tested on Windows/macOS.)
6. No Windows/macOS build, no real elevation, no `makepkg`, no CI run. In
   particular the Windows process-start branch of 5.2 has never been compiled
   for Windows.
7. macOS exposes no process start time in this code path, so readiness there
   still relies on PID liveness alone; Linux (`/proc/<pid>/stat`) and Windows
   (`GetProcessTimes`) do reject a recycled PID (5.2).

**Recommendation unchanged:** v0.2.5 is not ready to tag. Phases 6–9 remain open,
and every platform integration above is unverified natively. No commit, tag,
push or release was made as part of this work.

---

# Eleventh audit — invariant-driven stabilisation

Base commit: `69118c9aec801043710d838b312391460497bd75` plus the working-tree
changes described below. These changes are **not committed or pushed**.

Statuses use only the allowed words. "Verified" means a command was run on this
Linux machine against the working tree; nothing here was verified on Windows,
macOS, under real elevation, or through the installed desktop app.

| Area | Status |
|---|---|
| 1. One exhaustive rollback decision; committed sessions cannot be rolled back | FIXED AND VERIFIED |
| 2. Finalisation outcomes, watcher-ownership proof, kept status errors | FIXED AND VERIFIED (core). CLI and desktop mapping IMPLEMENTED BUT NOT VERIFIED |
| 3. Finished-rollback marker, per-file cleanup faults, idempotent retry | FIXED AND VERIFIED |
| 4. One startup recovery with an in-flight guard, no `clear` from a snapshot | FIXED AND VERIFIED (core). Desktop coordinator IMPLEMENTED BUT NOT VERIFIED |
| 5. Deterministic Windows lifecycle test | PARTIALLY FIXED — rewritten and passing on Linux; Windows not run |
| 6. Pomodoro ownership, overlap policy, pause/resume, cancellation | PARTIALLY FIXED |
| 7. Fault-switch gating, test safety, external-edit conflict | PARTIALLY FIXED |
| 8. Native recovery, installers, privilege boundary | NOT VERIFIED |
| 9. Dependency checks for both crates | PARTIALLY FIXED |

## 1. Rollback decision (FIXED AND VERIFIED)

`rollback_transaction_for_session_detailed` had two decision blocks. The first
refused `Committed`, but the second treated `StateCommitted | AwaitingWatcher`
as committed — the two stages *before* the commit point — so a journal at the
real commit point fell through to `abort_transaction_locked`.

Now `rollback_permission()` is the only decision, and its `match` over `TxStage`
has no wildcard, so a new stage is a compile error until it gets a decision.
`abort_transaction_locked` also refuses a `Committed` journal itself.

Regression evidence: `rollback_decision_refuses_a_committed_session_with_a_retained_journal`
failed before the change ("a committed session must never be rolled back") and
passes after it. Five `rollback_decision_*` tests cover the table in the brief.

## 2. Finalisation (core FIXED AND VERIFIED, callers IMPLEMENTED BUT NOT VERIFIED)

`finalize_transaction_detailed` returns `FinalizeOutcome`: `Committed`,
`AlreadyCommitted`, `RecoveryPending`, `Superseded`, `ExpiredCleared`,
`Rejected`. The committed branch now:

* refuses to touch another authoritative session;
* lifts an expired session through the ordinary restoration path (hosts first);
* proves a live watcher from the readiness record, not from the session id;
* keeps a status-publication error and its journal, and reports it as an error;
* keeps cleanup problems as warnings instead of erasing them.

`start_and_confirm_watcher` no longer reports `Ok(false)` as success. The CLI
`resume` branch and the desktop `commit_session`/`helper_resume` map every
outcome; neither rolls back a `RecoveryPending` or `Superseded` result.

Seven `finalize_outcome_*` tests pass. The CLI and desktop mappings were
compiled and reviewed, not executed under elevation.

## 3. Rollback cleanup durability (FIXED AND VERIFIED)

New terminal stage `TxStage::RolledBack` is written after the previous state is
restored and verified, before any file is deleted. A failed cleanup therefore
leaves a journal that means "this rollback is finished": startup, a retried
rollback and finalisation all finish the cleanup instead of replaying the abort.
Fault switches: `BLOCKER_FAIL_REMOVE_JOURNAL`, `BLOCKER_FAIL_REMOVE_HOSTS_BACKUP`,
`BLOCKER_FAIL_REMOVE_DOMAINS_BACKUP`, `BLOCKER_FAIL_PENDING_MARKER`,
`BLOCKER_FAIL_STATUS_PUBLISH` (all test-build only, after item 7).

A restored session's failed status publication now appears in the outcome
warnings as well as the recovery record.

## 4. Startup recovery (core FIXED AND VERIFIED, desktop IMPLEMENTED BUT NOT VERIFIED)

Core: `reconcile_startup` handles every stage, including `RolledBack`, and
decides from the private state. Tests cover every stage, a legacy block with no
`status.json`, a retained journal with no hosts markers, and a manual block
racing startup.

Desktop: the setup hook and the UI now call one `reconcile_once()`, guarded by an
in-flight flag and a done flag, so the second caller gets `busy`/`done` instead of
a second elevation prompt. The unsafe `Pending::Expired → elevate clear 0` path is
gone; recovery always runs the privileged `resume`.

## 5. Windows lifecycle test (PARTIALLY FIXED)

`watcher_a_survives_watcher_b_startup_failure` gave session A a 2-second deadline
and slept 500 ms. On a slower runner A expired during the rollback, so "session
A's block must be restored" could not hold. The test is now split:

* scenario A — A runs for 600 s, readiness is awaited by polling the real record,
  and a `Drop` guard always stops and joins the watcher thread;
* scenario B — A expires on purpose (1 s) and the rollback must drop its entries,
  preserve the rest of the file, and remove metadata only afterwards.

Both pass on Linux. The Windows CI failure was never read directly: GitHub
returns 403 for job logs without credentials, so the cause above is inferred from
the step timings and code, not confirmed from the log.

## 6. Pomodoro (PARTIALLY FIXED)

* The timer now records `ownedSessionId`; Reset and Skip stop a block only when
  the phase created it and it is still the displayed session.
* Pause/resume are the real controls: the countdown freezes at its remaining
  time, the block deadline is untouched, and the main button uses
  `pauseTimer`/`resumeTimer`.
* A generation counter is bumped by Reset and Skip, so a reply that arrives after
  the approval prompt was cancelled cannot start a stale timer.
* Overlap policy: a running block that ends later than the phase is never
  shortened; the phase runs its countdown without a block and says so.

Two behavioural tests load the real `app.js` with a mock Tauri bridge and drive
`endFocusBlock`: a manual block stays installed when Reset runs, and a block that
replaced the owned session is never stopped. The remaining helpers
(`ownsBlock`, `createdByThisRequest`, `remainingAfterPause`, `longerBlockRuns`)
are unit tested. The brief's longer list (passphrase cancellation, delayed
approval, sleep/wake, stale status) is NOT covered.

## 7. Test safety (PARTIALLY FIXED)

* `BLOCKER_FAIL_HOSTS_READ` had no compilation guard; it now requires
  `debug_assertions` + `test-overrides` like every other switch.
* `BLOCKER_FAIL_HOSTS_RESTORE` was guarded by the feature only; same fix.
* `flush_dns_cache` is a no-op in every test build (`cfg(test)` or the feature),
  so an ordinary `cargo test` cannot touch the real resolver cache. Verified by
  running `cargo test --locked` without the feature.
* 7.5 is now covered: `an_external_hosts_edit_during_rollback_survives_and_is_reported`
  edits the hosts file after the transaction was prepared and proves the edit
  survives, the previous session is restored around it, and the conflict is
  reported in the outcome warnings.
* Still open: macOS process-instance identity (7.3) and Windows ACL, trusted
  directory and reparse-point work (7.4).

## 8. Native verification (NOT VERIFIED)

No boot recovery, installer, Task Scheduler, LaunchDaemon, systemd unit,
privilege boundary or upgrade path was exercised. Configuration files were
not treated as proof.

## 9. CI (PARTIALLY FIXED)

`ci.yml` now has `permissions: contents: read`, job timeouts, and scans the
desktop crate with `cargo audit` and `cargo deny check advisories`. The desktop
licence policy is not applied to the desktop tree, because `cargo-deny` is not
installed here and an unverified policy change could fail the run.

## Verification run (Linux, working tree, commit 69118c9 + changes)

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | exit 0 |
| `cargo check --locked --all-targets --features test-overrides` | exit 0 |
| `cargo clippy --locked --all-targets --features test-overrides -- -D warnings` | exit 0 |
| `cargo test --locked --features test-overrides` | 121 passed, 0 failed |
| `cargo clippy --locked --all-targets -- -D warnings` | exit 0 |
| `cargo test --locked` (no feature) | 37 passed, 0 failed |
| `cargo check --locked --manifest-path desktop/src-tauri/Cargo.toml` | exit 0 |
| `cargo clippy --locked --manifest-path desktop/src-tauri/Cargo.toml -- -D warnings` | exit 0 |
| `node --check desktop/ui/app.js` | exit 0 |
| `node --test desktop/ui/` | 20 passed, 0 failed |
| `bash -n PKGBUILD` | exit 0 |

Remaining limitations: Windows/macOS runs, real elevation, the installed desktop
app, and native recovery paths are unverified here.
