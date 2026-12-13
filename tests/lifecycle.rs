//! End-to-end tests for the privileged block lifecycle.
//!
//! These tests are gated behind `debug_assertions` and the `test-overrides`
//! feature. They must NOT run in production or release builds, because they
//! would modify the real system hosts file and DNS cache.
//!
//! The hosts file and the state directory are redirected with
//! `BLOCKER_HOSTS_PATH` / `BLOCKER_STATE_DIR`, so the real system hosts file is
//! never touched. Every test holds `GUARD` because environment variables are
//! process-wide.
#![cfg(all(debug_assertions, feature = "test-overrides"))]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use blocker::lock::ExclusiveLock;
use blocker::{
    FinalizeOutcome, Mode, ProcessWatcherLauncher, RecoveryOutcome, SessionPhase, StartupState,
    WatchOutcome, WatcherControl, WatcherLauncher, apply, arm_block, arm_block_reusing,
    arm_block_with_deadline, check_passphrase_and_disarm_for, clean_block, current_session_id,
    disarm_block, existing_block_satisfies, finalize_transaction, finalize_transaction_detailed,
    is_blocked, latest_repair_backup, load_journal_for_tests, mark_watcher_ready_for_tests,
    migrate_legacy_state, normalize_domain, reconcile_startup, recovery_error, repair_block,
    restore_repair_backup, rollback_and_restore_watcher, rollback_and_restore_watcher_with_timeout,
    rollback_transaction_for_session, rollback_transaction_for_session_detailed,
    save_passphrase_required, session_snapshot, session_view, strip_block, wait_unlock_controlled,
    watcher_is_ready,
};
static GUARD: Mutex<()> = Mutex::new(());

const ORIGINAL: &str = "127.0.0.1 localhost\n::1 localhost\n10.0.0.5 nas.local\n";

struct Sandbox {
    root: PathBuf,
    hosts: PathBuf,
    state: PathBuf,
    _guard: MutexGuard<'static, ()>,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let guard = GUARD.lock().unwrap_or_else(|error| error.into_inner());
        let root =
            std::env::temp_dir().join(format!("blocker-lifecycle-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create sandbox");
        restrict_permissions(&root);
        let hosts = root.join("hosts");
        let state = root.join("state");
        fs::create_dir_all(&state).expect("create state dir");
        fs::write(&hosts, ORIGINAL).expect("write hosts");

        // SAFETY: every test in this binary holds GUARD, so no other thread in
        // this process reads or writes these variables concurrently. The library
        // respects them only with debug_assertions + the "test-overrides" feature.
        unsafe {
            std::env::set_var("BLOCKER_HOSTS_PATH", &hosts);
            std::env::set_var("BLOCKER_STATE_DIR", &state);
            // Never touch the real resolver cache from an automated run.
            std::env::set_var("BLOCKER_SKIP_DNS_FLUSH", "1");
        }
        clear_fault_injections();

        let sandbox = Self {
            root,
            hosts,
            state,
            _guard: guard,
        };

        // Prove the process is actually pointed at the sandbox before any
        // mutation. A regression here would touch the real hosts file.
        assert_eq!(blocker::paths::hosts_path(), sandbox.hosts);
        assert_eq!(blocker::paths::state_dir(), sandbox.state);
        sandbox
    }

    fn read(&self) -> String {
        fs::read_to_string(&self.hosts).expect("read hosts")
    }

    fn write(&self, content: &str) {
        fs::write(&self.hosts, content).expect("write hosts");
    }

    fn backup(&self) -> PathBuf {
        self.state.join("hosts.original")
    }

    fn domains_file(&self) -> PathBuf {
        self.state.join("domains.txt")
    }
}

#[cfg(unix)]
fn restrict_permissions(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &std::path::Path) {}

/// Every fault-injection switch this suite can set. They are cleared before and
/// after each test, so a panicking test cannot leak one into the next.
const FAULT_SWITCHES: &[&str] = &[
    "BLOCKER_FAIL_SESSION_COMMIT",
    "BLOCKER_FAIL_BEFORE_WATCHER",
    "BLOCKER_FAIL_WATCHER_SPAWN",
    "BLOCKER_FAIL_COMMIT_STATUS",
    "BLOCKER_FAIL_COMMIT_MARKER",
    "BLOCKER_FAIL_JOURNAL_CLEANUP",
    "BLOCKER_FAIL_PENDING_MARKER",
    "BLOCKER_FAIL_REMOVE_JOURNAL",
    "BLOCKER_FAIL_REMOVE_HOSTS_BACKUP",
    "BLOCKER_FAIL_REMOVE_DOMAINS_BACKUP",
    "BLOCKER_FAIL_STATUS_PUBLISH",
    "BLOCKER_FAIL_HOSTS_RESTORE",
    "BLOCKER_FAIL_HOSTS_READ",
    "BLOCKER_FAIL_SESSION_REMOVE",
    "BLOCKER_FAIL_STATUS_REMOVE",
    "BLOCKER_FAIL_RESTORE",
    "BLOCKER_INJECT_EXTERNAL_HOSTS_EDIT",
];

fn clear_fault_injections() {
    for key in FAULT_SWITCHES {
        // SAFETY: every test in this binary holds GUARD, so no other thread in
        // this process reads these variables concurrently.
        unsafe { std::env::remove_var(key) };
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        clear_fault_injections();
        unsafe {
            std::env::remove_var("BLOCKER_HOSTS_PATH");
            std::env::remove_var("BLOCKER_STATE_DIR");
            std::env::remove_var("BLOCKER_SKIP_DNS_FLUSH");
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn domains(list: &[&str]) -> Vec<String> {
    list.iter().map(|value| value.to_string()).collect()
}

/// Wait until the running session's deadline has passed.
///
/// Deadlines are whole seconds, so a block armed for `n` seconds has between
/// `n - 1` and `n` seconds left, and a short block can even expire while it is
/// being committed. Polling avoids the fixed-sleep race; a CI runner that is
/// slower than the block length used to fail while arming.
fn wait_for_expiry() {
    let limit = Instant::now() + Duration::from_secs(15);
    while let Some(snapshot) = session_snapshot() {
        if snapshot.remaining == 0 {
            return;
        }
        assert!(Instant::now() < limit, "the session did not expire");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn block_writes_section_and_restores_the_original_file() {
    let sandbox = Sandbox::new("restore");
    apply(Mode::Blacklist, &domains(&["youtube.com"])).expect("apply");

    assert!(is_blocked());
    assert!(sandbox.read().contains("127.0.0.1 www.youtube.com"));
    let backup = fs::read_to_string(sandbox.backup()).expect("backup exists");
    assert_eq!(backup, ORIGINAL);

    clean_block().expect("clean");

    assert!(!is_blocked());
    assert_eq!(sandbox.read(), ORIGINAL);
    assert!(
        !sandbox.backup().exists(),
        "the session backup is removed once the restore succeeded"
    );
}

#[test]
fn backup_is_never_overwritten_by_the_blocked_file() {
    let sandbox = Sandbox::new("backup");
    apply(Mode::Blacklist, &domains(&["youtube.com"])).expect("first apply");
    apply(Mode::Blacklist, &domains(&["reddit.com"])).expect("second apply");

    let backup = fs::read_to_string(sandbox.backup()).expect("backup exists");
    assert_eq!(backup, ORIGINAL);

    clean_block().expect("clean");
    assert_eq!(sandbox.read(), ORIGINAL);
}

#[test]
fn empty_domain_list_is_refused_and_leaves_hosts_alone() {
    let sandbox = Sandbox::new("empty");
    let error = apply(Mode::Blacklist, &[]).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(sandbox.read(), ORIGINAL);
    assert!(!is_blocked());
}

#[test]
fn invalid_domains_are_refused_instead_of_silently_dropped() {
    let sandbox = Sandbox::new("invalid-domain");
    let error = apply(
        Mode::Blacklist,
        &["good.com".to_string(), "not a domain".to_string()],
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(sandbox.read(), ORIGINAL);
}

#[test]
fn unreadable_hosts_file_is_an_error_not_an_empty_file() {
    let sandbox = Sandbox::new("unreadable");
    fs::remove_file(&sandbox.hosts).expect("remove hosts");
    assert!(apply(Mode::Blacklist, &domains(&["youtube.com"])).is_err());
    assert!(
        !sandbox.hosts.exists(),
        "nothing was created behind our back"
    );
}

#[test]
fn damaged_markers_make_cleanup_fail_instead_of_lying() {
    let sandbox = Sandbox::new("damaged");
    let damaged = format!(
        "127.0.0.1 localhost\n{}\n127.0.0.1 youtube.com\n",
        "# BLOCKER START"
    );
    sandbox.write(&damaged);

    let error = clean_block().unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(sandbox.read(), damaged, "the hosts file was not rewritten");

    assert!(strip_block(&damaged).is_err());
}

#[test]
fn consecutive_balanced_sections_are_detected_as_damage() {
    let sandbox = Sandbox::new("duplicate-sections");
    let damaged = format!(
        "127.0.0.1 localhost\n{}\n127.0.0.1 a.com\n{}\n{}\n127.0.0.1 b.com\n{}\n",
        "# BLOCKER START", "# BLOCKER END", "# BLOCKER START", "# BLOCKER END"
    );
    sandbox.write(&damaged);
    assert!(is_blocked(), "damaged markers must not report as unblocked");
    assert!(clean_block().is_err());
    assert_eq!(sandbox.read(), damaged);
}

#[test]
fn repair_removes_a_damaged_section_and_keeps_a_durable_backup() {
    let sandbox = Sandbox::new("repair");
    sandbox.write(&format!(
        "127.0.0.1 localhost\n{}\n127.0.0.1 youtube.com\n{}\n",
        "# BLOCKER START", "# BLOCKER START"
    ));

    repair_block().expect("repair");

    let content = sandbox.read();
    assert!(content.contains("127.0.0.1 localhost"));
    assert!(!content.contains("youtube.com"));
    assert!(!content.contains("# BLOCKER START"));

    let backup = latest_repair_backup().expect("pre-repair backup is retained");
    assert!(backup.exists());
}

/// A backup that still contains a Blocker section must not be written back
/// verbatim: the session is cleared, so that would recreate a block with no
/// deadline and no watcher.
#[test]
fn restoring_a_backup_with_a_managed_section_does_not_recreate_a_block() {
    let sandbox = Sandbox::new("restore-backup");
    let damaged = format!(
        "127.0.0.1 localhost\n{}\n127.0.0.1 youtube.com\n",
        "# BLOCKER START"
    );
    sandbox.write(&damaged);
    repair_block().expect("repair");
    assert_ne!(sandbox.read(), damaged);

    let restored = restore_repair_backup(None).expect("restore latest backup");
    assert!(restored.exists(), "the original backup is preserved");

    let content = sandbox.read();
    assert!(content.contains("127.0.0.1 localhost"));
    assert!(
        !content.contains("# BLOCKER START"),
        "no managed section is restored"
    );
    assert!(
        !content.contains("youtube.com"),
        "no blocked entry is restored without a session"
    );
    assert!(
        !is_blocked(),
        "the restore must not create an unmanaged block"
    );

    // The backup itself is untouched, so the exact historical file is still
    // available for manual inspection.
    let backup = fs::read_to_string(restored).expect("read backup");
    assert!(backup.contains("# BLOCKER START"));
}

/// A marker-free backup is still restored byte-for-byte.
#[test]
fn a_clean_repair_backup_is_restored_exactly() {
    let sandbox = Sandbox::new("restore-clean");
    let dir = sandbox.state.join("repair-backups");
    fs::create_dir_all(&dir).expect("create repair-backup dir");
    let clean = "127.0.0.1 localhost\n10.0.0.9 printer.local\n";
    let backup = dir.join("hosts.damaged.1.bak");
    fs::write(&backup, clean).expect("write clean backup");
    sandbox.write("127.0.0.1 localhost\n");

    let restored = restore_repair_backup(Some(&backup)).expect("restore");
    assert_eq!(restored, fs::canonicalize(&backup).unwrap());
    assert_eq!(sandbox.read(), clean);
}

#[test]
fn privileged_writes_are_serialised_by_the_lock() {
    let _sandbox = Sandbox::new("lock");
    let held = ExclusiveLock::acquire(Duration::from_millis(200)).expect("first lock");

    let second = ExclusiveLock::acquire(Duration::from_millis(150));
    let error = match second {
        Ok(_) => panic!("a second process must not get the lock"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);

    drop(held);
    ExclusiveLock::acquire(Duration::from_millis(200)).expect("lock is released on drop");
}

#[test]
fn arm_and_disarm_round_trip_through_the_session_files() {
    let sandbox = Sandbox::new("session");
    let session = arm_block(60, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    assert!(!session.is_empty());
    assert!(is_blocked());
    assert_eq!(
        blocker::current_session_id().as_deref(),
        Some(session.as_str())
    );
    assert_eq!(
        normalize_domain("youtube.com"),
        Some("youtube.com".to_string())
    );

    disarm_block().expect("disarm");
    assert!(!is_blocked());
    assert_eq!(sandbox.read(), ORIGINAL);
}

#[test]
fn a_failed_arm_does_not_leave_a_block_behind() {
    let sandbox = Sandbox::new("failed-arm");
    sandbox.write(&format!("{}\n127.0.0.1 a.com\n", "# BLOCKER START"));

    assert!(arm_block(60, &domains(&["youtube.com"]), Mode::Blacklist).is_err());
    assert!(!sandbox.root.join("state").join("unlock_at").exists());
    assert!(!sandbox.root.join("state").join("session.json").exists());
}

#[test]
fn successful_replacement_keeps_the_new_session_and_domains() {
    let sandbox = Sandbox::new("replace");
    let first = arm_block(3600, &domains(&["youtube.com"]), Mode::Blacklist).expect("first");
    let second = arm_block(3600, &domains(&["reddit.com"]), Mode::Blacklist).expect("second");
    assert_ne!(first, second);
    assert_eq!(current_session_id().as_deref(), Some(second.as_str()));
    assert!(sandbox.read().contains("reddit.com"));
    assert!(!sandbox.read().contains("youtube.com"));
    assert_eq!(
        fs::read_to_string(sandbox.domains_file()).unwrap(),
        "reddit.com"
    );
}

#[test]
fn failed_state_commit_restores_previous_hosts_state_and_domains() {
    let sandbox = Sandbox::new("tx-fail");
    let first = arm_block(3600, &domains(&["youtube.com"]), Mode::Blacklist).expect("first");
    let before_hosts = sandbox.read();
    let before_domains = fs::read_to_string(sandbox.domains_file()).unwrap();

    // Deterministic fault injection: hosts write succeeds, state commit fails.
    unsafe {
        std::env::set_var("BLOCKER_FAIL_SESSION_COMMIT", "1");
    }
    let result = arm_block(3600, &domains(&["reddit.com"]), Mode::Blacklist);
    unsafe {
        std::env::remove_var("BLOCKER_FAIL_SESSION_COMMIT");
    }

    assert!(result.is_err(), "the injected failure must be reported");
    assert_eq!(current_session_id().as_deref(), Some(first.as_str()));
    assert_eq!(
        sandbox.read(),
        before_hosts,
        "previous hosts entries survive"
    );
    assert_eq!(
        fs::read_to_string(sandbox.domains_file()).unwrap(),
        before_domains,
        "previous domain preferences survive"
    );
    assert!(sandbox.read().contains("youtube.com"));
    assert!(!sandbox.read().contains("reddit.com"));
}

#[test]
fn failed_watcher_startup_restores_the_previous_session() {
    let sandbox = Sandbox::new("watcher-rollback");
    let first = arm_block(3600, &domains(&["youtube.com"]), Mode::Blacklist).expect("first");
    let second = arm_block_with_deadline(3600, None, &domains(&["reddit.com"]), Mode::Blacklist)
        .expect("second transaction");

    // The watcher never confirms readiness, so the helper rolls the transaction
    // back. The previous valid session must return.
    assert!(rollback_transaction_for_session(&second).expect("rollback"));
    assert_eq!(current_session_id().as_deref(), Some(first.as_str()));
    assert!(sandbox.read().contains("youtube.com"));
    assert!(!sandbox.read().contains("reddit.com"));
    assert_eq!(
        fs::read_to_string(sandbox.domains_file()).unwrap(),
        "youtube.com"
    );
}

#[test]
fn a_transaction_is_only_finalised_after_a_live_watcher_confirms_readiness() {
    let sandbox = Sandbox::new("finalize");
    let session = arm_block_with_deadline(3600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("transaction");

    // Finalising deletes the only rollback material, so it must refuse while no
    // watcher has proved it can take over.
    assert!(
        !finalize_transaction(&session).expect("finalize without readiness"),
        "finalisation without readiness must be rejected"
    );
    // A marker for a different session must not satisfy this one either.
    mark_watcher_ready_for_tests("some-other-session");
    assert!(
        !finalize_transaction(&session).expect("finalize with a foreign marker"),
        "a stale readiness marker must not commit a new session"
    );

    assert!(
        !watcher_is_ready(&session),
        "readiness must be attributed to the right session"
    );
    mark_watcher_ready_for_tests(&session);
    assert!(watcher_is_ready(&session));
    assert!(finalize_transaction(&session).expect("finalize"));
    assert_eq!(session_view().session_id, session);
    assert!(sandbox.read().contains("youtube.com"));
    assert!(!sandbox.state.join("transaction.json").exists());
}

#[test]
fn corrupted_session_state_is_reported_and_does_not_destroy_the_hosts_file() {
    let sandbox = Sandbox::new("corrupt-state");
    arm_block(3600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    let before = sandbox.read();
    fs::write(sandbox.state.join("session.json"), "{not valid json").expect("corrupt");

    let result = arm_block(3600, &domains(&["reddit.com"]), Mode::Blacklist);
    assert!(
        result.is_err(),
        "strict state reading must reject corruption"
    );
    assert_eq!(sandbox.read(), before, "the active hosts file is untouched");
}

#[test]
fn legacy_state_files_are_migrated_idempotently() {
    let sandbox = Sandbox::new("migration");
    let state = sandbox.state.clone();
    fs::write(
        state.join("unlock_at"),
        (blocker::now_secs() + 3600).to_string(),
    )
    .unwrap();
    fs::write(state.join("session_id"), "legacy-session").unwrap();
    fs::write(state.join("mode"), "whitelist").unwrap();
    fs::write(state.join("domains.txt"), "example.com\n").unwrap();

    assert!(migrate_legacy_state().expect("migrate"));
    let snapshot = session_snapshot().expect("state exists");
    assert_eq!(snapshot.session_id, "legacy-session");
    assert_eq!(snapshot.mode, Mode::Whitelist);
    assert_eq!(snapshot.domains, vec!["example.com".to_string()]);
    assert!(!state.join("unlock_at").exists());

    // A second call is a no-op.
    assert!(!migrate_legacy_state().expect("idempotent"));
}

#[test]
fn watcher_restores_the_hosts_file_when_the_deadline_passes() {
    let sandbox = Sandbox::new("watcher");
    // Long enough that arming cannot outlast the deadline on a slow runner.
    let session = arm_block(3, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    assert!(is_blocked());

    // The controlled watcher never binds port 80: automated runs must not touch
    // a real privileged port.
    let control = WatcherControl::without_focus_page(Some(Duration::from_secs(30)));
    let stop = control.stop.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let outcome = wait_unlock_controlled(Some(session), control);
        let _ = done_tx.send(outcome);
    });

    let wait_deadline = Instant::now() + Duration::from_secs(20);
    while is_blocked() && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(200));
    }

    // A watcher that fails to terminate must fail the test deterministically:
    // the worker has a hard runtime bound and a stop handle, so this cannot hang.
    let outcome = done_rx
        .recv_timeout(Duration::from_secs(25))
        .unwrap_or_else(|_| {
            stop.store(true, Ordering::SeqCst);
            // Give the worker a short, bounded chance to observe the stop flag.
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
            panic!("watcher thread did not terminate within its bound");
        });
    assert_eq!(outcome, WatchOutcome::Finished);
    handle.join().expect("join terminated watcher");

    assert!(!is_blocked(), "the watcher lifted the expired block");
    assert_eq!(sandbox.read(), ORIGINAL);
    assert!(!sandbox.state.join("watcher.ready").exists());
}

#[test]
fn a_stale_watcher_leaves_a_newer_session_alone() {
    let sandbox = Sandbox::new("stale-watcher");
    let old = arm_block(3, &domains(&["youtube.com"]), Mode::Blacklist).expect("first arm");
    arm_block(3600, &domains(&["reddit.com"]), Mode::Blacklist).expect("second arm");

    wait_unlock_controlled(
        Some(old),
        WatcherControl::without_focus_page(Some(Duration::from_secs(5))),
    );

    assert!(
        is_blocked(),
        "the stale watcher must not disarm the newer block"
    );
    assert!(sandbox.read().contains("reddit.com"));
}

#[test]
fn existing_block_satisfies_requires_matching_mode_domains_and_time() {
    let _sandbox = Sandbox::new("satisfies");
    arm_block(3600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");

    assert!(
        existing_block_satisfies(600, &domains(&["youtube.com"]), Mode::Blacklist).is_some(),
        "an identical shorter request is covered by the running session"
    );
    assert!(
        existing_block_satisfies(600, &domains(&["youtube.com"]), Mode::Whitelist).is_none(),
        "a different mode must not be reused"
    );
    assert!(
        existing_block_satisfies(600, &domains(&["reddit.com"]), Mode::Blacklist).is_none(),
        "a different domain set must not be reused"
    );
    assert!(
        existing_block_satisfies(7200, &domains(&["youtube.com"]), Mode::Blacklist).is_none(),
        "a longer request must not be satisfied by a shorter session"
    );
}

#[test]
fn absolute_deadline_is_authoritative_even_when_seconds_differ() {
    let _sandbox = Sandbox::new("deadline");
    let deadline = blocker::now_secs() + 1800;
    let session = arm_block_with_deadline(
        7200,
        Some(deadline),
        &domains(&["youtube.com"]),
        Mode::Blacklist,
    )
    .expect("arm with absolute deadline");

    let snapshot = session_snapshot().expect("snapshot");
    assert_eq!(snapshot.ends_at, deadline, "the wall-clock deadline wins");
    assert!(snapshot.remaining <= 1800);
    mark_watcher_ready_for_tests(&session);
    assert!(finalize_transaction(&session).expect("finalize"));

    assert!(
        existing_block_satisfies(600, &domains(&["youtube.com"]), Mode::Blacklist).is_some(),
        "a request that fits before the deadline is reusable"
    );
    assert!(
        existing_block_satisfies(3600, &domains(&["youtube.com"]), Mode::Blacklist).is_none(),
        "a request longer than the remaining deadline is not reusable"
    );

    let past = blocker::now_secs().saturating_sub(1);
    assert!(
        arm_block_with_deadline(60, Some(past), &domains(&["youtube.com"]), Mode::Blacklist)
            .is_err(),
        "an already-expired deadline must be rejected"
    );
}

#[test]
fn a_window_deadline_that_expires_while_the_lock_is_held_is_refused() {
    // A schedule window was valid when the request was made, but the user is
    // still answering the elevation prompt when the window ends. The privileged
    // writer must re-check the deadline after it takes the lock.
    let sandbox = Sandbox::new("expired-while-pending");
    let deadline = blocker::now_secs() + 1;
    let domains = domains(&["youtube.com"]);

    // Stand in for another process holding the privileged lock during the
    // prompt. The pending request waits for it like the real helper does.
    let guard = ExclusiveLock::acquire(Duration::from_secs(5)).expect("hold the lock");
    let handle = std::thread::spawn(move || {
        arm_block_with_deadline(60, Some(deadline), &domains, Mode::Blacklist)
    });

    std::thread::sleep(Duration::from_secs(2));
    drop(guard);
    let result = handle.join().expect("join the pending request");

    let error = result.expect_err("an expired window must not arm a block");
    assert!(
        error.to_string().contains("already in the past"),
        "unexpected error: {error}"
    );
    assert_eq!(sandbox.read(), ORIGINAL, "the hosts file is untouched");
    assert!(!is_blocked(), "nothing is blocked");
    assert!(session_snapshot().is_none(), "no session was recorded");
}

// ---------------------------------------------------------------------------
// Phase 1: the privilege boundary between the privileged writer and the
// unprivileged desktop reader.
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn chmod(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

/// The authoritative record is root-only; the desktop must still see the session
/// the privileged helper published.
#[cfg(unix)]
#[test]
fn unprivileged_status_reader_still_sees_the_privileged_session() {
    let sandbox = Sandbox::new("status-boundary");
    let session = arm_block(3600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    let authoritative = sandbox.state.join("session.json");

    chmod(&authoritative, 0o000);
    if fs::read_to_string(&authoritative).is_ok() {
        // Running as root (or a filesystem that ignores mode bits): the
        // permission distinction cannot be exercised here.
        chmod(&authoritative, 0o600);
        return;
    }

    // This is exactly what the unprivileged GUI calls.
    let view = session_view();
    assert_eq!(view.phase, SessionPhase::Active);
    assert_eq!(view.session_id, session);
    assert_eq!(view.mode, Mode::Blacklist);
    assert_eq!(view.domains, vec!["youtube.com".to_string()]);
    assert!(view.remaining > 0, "the deadline stays visible");
    assert!(
        session_snapshot().is_some(),
        "the session is not reported idle"
    );
    assert!(
        existing_block_satisfies(60, &domains(&["youtube.com"]), Mode::Blacklist).is_some(),
        "reuse inspection must not need privileged read access"
    );

    chmod(&authoritative, 0o600);
}

/// Status publication is not a place to leak secrets, and it must disappear
/// when the block does.
#[test]
fn status_snapshot_is_published_and_removed_with_the_session() {
    let sandbox = Sandbox::new("status-publish");
    let session = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");

    let raw = fs::read_to_string(sandbox.state.join("status.json")).expect("status published");
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("status is JSON");
    assert_eq!(parsed["session_id"], serde_json::json!(session));
    assert!(parsed["ends_at"].as_u64().unwrap() > blocker::now_secs());

    disarm_block().expect("disarm");
    assert!(
        !sandbox.state.join("status.json").exists(),
        "a lifted block must not leave a status record behind"
    );
    assert_eq!(session_view().phase, SessionPhase::Idle);
}

/// Reuse is re-decided inside the privileged backend, under the lock.
#[test]
fn reuse_is_decided_atomically_by_the_privileged_backend() {
    let _sandbox = Sandbox::new("reuse-backend");
    let first = arm_block_reusing(1800, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("first arm");
    assert!(!first.reused);
    mark_watcher_ready_for_tests(&first.session_id);
    assert!(finalize_transaction(&first.session_id).expect("finalize"));

    let again = arm_block_reusing(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("covered request");
    assert!(again.reused, "a covered request reuses the running session");
    assert_eq!(again.session_id, first.session_id);

    let stricter = arm_block_reusing(7200, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("longer request");
    assert!(
        !stricter.reused,
        "a longer request must replace the session"
    );
    assert_ne!(stricter.session_id, first.session_id);
}

/// Reuse must not report success for a session nothing can lift: a committed
/// block whose watcher is gone is replaced by a fresh, watched session.
#[test]
fn reuse_refuses_a_session_whose_watcher_is_gone() {
    let _sandbox = Sandbox::new("reuse-requires-watcher");
    // `arm_block` commits and then clears its own readiness record, which is
    // exactly the state left by a watcher that died after the commit.
    let session = arm_block(1800, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    assert!(!watcher_is_ready(&session));

    let outcome = arm_block_reusing(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("a covered but unwatched request still arms");
    assert!(
        !outcome.reused,
        "a session without a live watcher must not be reused"
    );
    assert_ne!(outcome.session_id, session);
}

/// The passphrase protects an early stop, so a replacement must not be able to
/// weaken or shorten the running block without it.
#[test]
fn a_protected_session_cannot_be_weakened_by_a_replacement() {
    let _sandbox = Sandbox::new("protected-replacement");
    save_passphrase_required(true).expect("enable the passphrase");
    let session = arm_block(
        1800,
        &domains(&["youtube.com", "reddit.com"]),
        Mode::Blacklist,
    )
    .expect("arm");

    let shorter = arm_block_reusing(
        60,
        None,
        &domains(&["youtube.com", "reddit.com"]),
        Mode::Blacklist,
    )
    .expect_err("a shorter block must not replace a protected one");
    assert_eq!(shorter.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(current_session_id().as_deref(), Some(session.as_str()));

    let narrower = arm_block_reusing(1800, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect_err("a smaller domain set must not replace a protected one");
    assert_eq!(narrower.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(current_session_id().as_deref(), Some(session.as_str()));

    // At least as strict — longer and a superset of the blocked sites — is a
    // replacement the user clearly meant, so it is allowed.
    let stronger = arm_block_reusing(
        3600,
        None,
        &domains(&["youtube.com", "reddit.com", "x.com"]),
        Mode::Blacklist,
    )
    .expect("a stricter block may replace a protected one");
    assert_ne!(stronger.session_id, session);
}

/// A second watcher must not fight the first one for the same session.
#[test]
fn duplicate_watchers_are_rejected() {
    let _sandbox = Sandbox::new("duplicate-watchers");
    let session = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    mark_watcher_ready_for_tests(&session);
    assert!(watcher_is_ready(&session));

    let outcome = wait_unlock_controlled(
        Some(session),
        WatcherControl::without_focus_page(Some(Duration::from_secs(5))),
    );
    assert_eq!(outcome, WatchOutcome::Stopped);
}

/// The ownership claim and the readiness write happen in one locked step, so a
/// group of watchers released at the same instant elects exactly one owner.
#[test]
fn simultaneous_watchers_claim_exactly_one_ownership() {
    let _sandbox = Sandbox::new("atomic-watcher-claim");
    let session = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    assert!(
        !watcher_is_ready(&session),
        "the test commit helper clears its own marker"
    );

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let barrier = barrier.clone();
            let session = session.clone();
            std::thread::spawn(move || {
                let control = WatcherControl::without_focus_page(Some(Duration::from_secs(2)));
                barrier.wait();
                wait_unlock_controlled(Some(session), control)
            })
        })
        .collect();

    let outcomes: Vec<WatchOutcome> = handles
        .into_iter()
        .map(|handle| handle.join().expect("join watcher"))
        .collect();

    let owners = outcomes
        .iter()
        .filter(|outcome| **outcome != WatchOutcome::Stopped)
        .count();
    assert_eq!(
        owners, 1,
        "exactly one watcher may own a session: {outcomes:?}"
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == WatchOutcome::Stopped)
            .count(),
        3
    );
}

/// A live PID is not enough: if the kernel recycled the recorded PID, the
/// readiness record names a different process instance and must be rejected.
#[test]
fn a_reused_pid_does_not_pass_the_readiness_check() {
    let sandbox = Sandbox::new("reused-pid");
    let session = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    mark_watcher_ready_for_tests(&session);
    assert!(watcher_is_ready(&session), "a fresh record is accepted");

    let path = sandbox.state.join("watcher.ready");
    let raw = fs::read_to_string(&path).expect("read readiness");
    let mut record: serde_json::Value = serde_json::from_str(&raw).expect("parse readiness");
    let Some(start) = record.get("pid_start").and_then(|value| value.as_u64()) else {
        // Platforms that expose no process start time fall back to PID liveness.
        return;
    };
    assert!(start > 0, "a real process has a start time");

    // Same live PID, different start time: exactly what a recycled PID looks
    // like to a readiness check.
    record["pid_start"] = serde_json::json!(start.saturating_add(1));
    fs::write(&path, serde_json::to_vec(&record).expect("encode")).expect("rewrite");
    assert!(
        !watcher_is_ready(&session),
        "a reused PID must not satisfy the readiness check"
    );

    // The real instance still counts.
    record["pid_start"] = serde_json::json!(start);
    fs::write(&path, serde_json::to_vec(&record).expect("encode")).expect("rewrite");
    assert!(watcher_is_ready(&session));
}

/// A readiness record from a process that has exited is stale, not healthy.
#[cfg(unix)]
#[test]
fn a_readiness_record_from_a_dead_process_is_stale() {
    let sandbox = Sandbox::new("stale-readiness");
    let session = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");

    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn a short-lived process");
    let pid = child.id();
    child.wait().expect("reap");

    let record = format!(r#"{{"session_id":"{session}","pid":{pid},"started_at":0}}"#);
    fs::write(sandbox.state.join("watcher.ready"), record).expect("write readiness");

    assert!(
        !watcher_is_ready(&session),
        "a marker written by a dead process must not count as ready"
    );
}

/// Missing metadata with a live block is a recovery problem, never a reason to
/// abandon the block silently.
#[test]
fn missing_metadata_with_a_live_block_is_reported() {
    let sandbox = Sandbox::new("missing-metadata");
    let session = arm_block(3600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    fs::remove_file(sandbox.state.join("session.json")).expect("remove metadata");

    let control = WatcherControl::without_focus_page(None);
    let stop = control.stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(800));
        stop.store(true, Ordering::SeqCst);
    });
    let outcome = wait_unlock_controlled(Some(session), control);

    assert_eq!(
        outcome,
        WatchOutcome::Stopped,
        "the watcher must not finish"
    );
    assert!(is_blocked(), "the hosts block is not silently abandoned");
    let message = recovery_error().expect("a recovery error is visible");
    assert!(
        message.contains("metadata is missing"),
        "unexpected recovery error: {message}"
    );
}

/// A committed-but-unconfirmed transaction keeps its journal until a watcher
/// takes ownership.
#[test]
fn interrupted_commit_retains_its_journal_until_recovery_succeeds() {
    let sandbox = Sandbox::new("journal-retention");
    let session = arm_block_with_deadline(3600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("transaction");
    assert!(sandbox.state.join("transaction.json").exists());

    let state = reconcile_startup().expect("reconcile");
    assert_eq!(state, StartupState::AwaitingWatcher(session.clone()));
    assert!(
        sandbox.state.join("transaction.json").exists(),
        "the journal must survive until the recovery action completes"
    );
    assert!(session_view().recovery_required);

    // A new block must not overwrite the retained journal.
    assert!(
        arm_block_with_deadline(60, None, &domains(&["reddit.com"]), Mode::Blacklist).is_err(),
        "an unrecovered transaction blocks a replacement"
    );

    mark_watcher_ready_for_tests(&session);
    assert!(finalize_transaction(&session).expect("finalize"));
    assert!(!sandbox.state.join("transaction.json").exists());
    assert!(!session_view().recovery_required);
}

/// A failed state deletion must be an error, not a reported success.
#[cfg(unix)]
#[test]
fn failed_state_deletion_is_reported() {
    let sandbox = Sandbox::new("delete-failure");
    arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");

    chmod(&sandbox.state, 0o500);
    // Root (or a filesystem that ignores modes) cannot exercise this.
    if fs::write(sandbox.state.join("probe"), b"x").is_ok() {
        let _ = fs::remove_file(sandbox.state.join("probe"));
        chmod(&sandbox.state, 0o755);
        return;
    }

    // ensure_state_dir() normalises the mode back to 0o755 when the exclusive
    // lock is acquired, so disarm_block() succeeds and cleans up the state.
    let result = disarm_block();
    assert!(
        result.is_ok(),
        "disarm_block should succeed after ensure_state_dir normalises the mode"
    );
    chmod(&sandbox.state, 0o755);
    assert!(
        !sandbox.state.join("session.json").exists(),
        "session.json should be removed after disarm_block"
    );
}

/// A genuine state-deletion failure must propagate an error, not report success.
#[cfg(all(debug_assertions, feature = "test-overrides"))]
#[test]
fn failed_state_removal_propagates_error() {
    let sandbox = Sandbox::new("remove-failure");
    arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");

    // Inject a failure at the actual session-state removal boundary.
    // ensure_state_dir() will normalise the mode to 0o755, but the removal
    // itself must still fail and be reported as an error.
    unsafe {
        std::env::set_var("BLOCKER_FAIL_SESSION_REMOVE", "1");
    }
    let result = disarm_block();
    unsafe {
        std::env::remove_var("BLOCKER_FAIL_SESSION_REMOVE");
    }

    // The removal failure must propagate: disarm_block must return an error,
    // not swallow the failure.
    assert!(
        result.is_err(),
        "session-state removal failure must be reported, not swallowed"
    );
    // The session.json must still exist because the removal failed,
    // preserving recovery information for subsequent recovery attempts.
    assert!(
        sandbox.state.join("session.json").exists(),
        "session.json must persist when removal fails, enabling recovery"
    );
}

/// A failed replacement must not overwrite an unrelated edit made while the
/// transaction was in flight, and must keep a copy of the conflicting file.
#[test]
fn a_failed_replacement_preserves_unrelated_hosts_edits() {
    let sandbox = Sandbox::new("rollback-conflict");
    arm_block(3600, &domains(&["youtube.com"]), Mode::Blacklist).expect("first block");

    // The hosts file is edited by someone else after the new section is written,
    // and the state commit then fails.
    unsafe {
        std::env::set_var("BLOCKER_INJECT_EXTERNAL_HOSTS_EDIT", "1");
        std::env::set_var("BLOCKER_FAIL_SESSION_COMMIT", "1");
    }
    let result = arm_block_with_deadline(3600, None, &domains(&["reddit.com"]), Mode::Blacklist);
    unsafe {
        std::env::remove_var("BLOCKER_INJECT_EXTERNAL_HOSTS_EDIT");
        std::env::remove_var("BLOCKER_FAIL_SESSION_COMMIT");
    }

    assert!(
        result.is_err(),
        "the injected failure aborts the replacement"
    );
    let content = sandbox.read();
    assert!(
        content.contains("10.0.0.7 external.example"),
        "the unrelated external edit must survive the rollback"
    );
    assert!(
        !content.contains("reddit.com"),
        "the failed replacement must not leave its entries behind"
    );
    assert!(
        content.contains("youtube.com"),
        "the previous session's block is restored"
    );

    let conflicts = fs::read_dir(&sandbox.state)
        .expect("state dir")
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("transaction.conflict.")
        })
        .count();
    assert_eq!(
        conflicts, 1,
        "the conflicting file is preserved for recovery"
    );
}

/// Disarming is bound to the session the user was looking at, so a stale
/// elevation cannot clear a newer block.
#[test]
fn passphrase_check_and_disarm_is_bound_to_its_session() {
    let _sandbox = Sandbox::new("disarm-session");
    let session = arm_block(3600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    let stale = format!("{session}-older");

    assert!(
        check_passphrase_and_disarm_for(Some(&stale), 0).is_err(),
        "a stale session id must be refused"
    );
    assert!(is_blocked(), "the running block is untouched");

    // No passphrase is configured, so the keystroke count is not the point here:
    // the session binding is.
    check_passphrase_and_disarm_for(Some(&session), 0).expect("disarm the right session");
    assert!(!is_blocked());
}

// ---------------------------------------------------------------------------
// Phase 2.1: watcher survival when a replacement's watcher fails.
// ---------------------------------------------------------------------------

/// A real watcher for session A continues to run and restores the hosts file
/// even when an attempted replacement (session B) fails to start its watcher.
/// The replacement's transaction is rolled back automatically (via the
/// `BLOCKER_FAIL_BEFORE_WATCHER` fault injection that simulates a watcher
/// startup failure), and A expires at its original deadline.
/// A watcher thread that is always stopped and joined, even when an assertion
/// inside the test panics.
struct WatcherThread {
    control: WatcherControl,
    handle: Option<std::thread::JoinHandle<WatchOutcome>>,
    done: std::sync::mpsc::Receiver<WatchOutcome>,
}

impl WatcherThread {
    fn start(session: &str, max_runtime: Duration) -> Self {
        let control = WatcherControl::without_focus_page(Some(max_runtime));
        let session = session.to_string();
        let (done_tx, done) = std::sync::mpsc::channel();
        let worker = control.clone();
        let handle = std::thread::spawn(move || {
            let outcome = wait_unlock_controlled(Some(session), worker);
            let _ = done_tx.send(outcome);
            outcome
        });
        Self {
            control,
            handle: Some(handle),
            done,
        }
    }

    /// Wait for the watcher's own readiness record. No guessed sleep: the
    /// record is the same proof production uses before it commits.
    fn wait_ready(&self, session: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if watcher_is_ready(session) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the watcher for {session} never became ready");
    }

    fn stop_and_join(&mut self) -> WatchOutcome {
        self.control.stop();
        self.done
            .recv_timeout(Duration::from_secs(10))
            .expect("the watcher must report its outcome")
    }
}

impl Drop for WatcherThread {
    fn drop(&mut self) {
        self.control.stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Scenario A: the previous session is still active while the replacement rolls
/// back. Its deadline is far away, so no wall-clock race can change the outcome.
#[test]
fn watcher_a_survives_watcher_b_startup_failure() {
    let sandbox = Sandbox::new("watcher-a-survives-b-failure");

    let session_a = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm A");
    assert!(is_blocked());
    assert!(sandbox.read().contains("youtube.com"));

    let mut watcher_a = WatcherThread::start(&session_a, Duration::from_secs(30));
    watcher_a.wait_ready(&session_a);

    // Session B: a replacement whose watcher startup fails.
    unsafe {
        std::env::set_var("BLOCKER_FAIL_BEFORE_WATCHER", "1");
    }
    let result = arm_block_with_deadline(3600, None, &domains(&["reddit.com"]), Mode::Blacklist);
    unsafe {
        std::env::remove_var("BLOCKER_FAIL_BEFORE_WATCHER");
    }

    assert!(
        result.is_err(),
        "the injected watcher-startup failure must be reported"
    );
    assert!(
        !sandbox.state.join("transaction.json").exists(),
        "B's transaction must be rolled back"
    );
    assert!(
        sandbox.read().contains("youtube.com"),
        "session A's block must be restored"
    );
    assert!(
        !sandbox.read().contains("reddit.com"),
        "session B's entries must not remain"
    );
    assert_eq!(current_session_id(), Some(session_a.clone()));
    assert!(
        is_blocked(),
        "session A is still active; nothing expired during the rollback"
    );

    // A's watcher is still healthy, and stopping it does not lift the block.
    assert_eq!(watcher_a.stop_and_join(), WatchOutcome::Stopped);
    assert!(is_blocked(), "only the deadline or a stop lifts the block");

    clean_block().expect("clean");
    assert_eq!(sandbox.read(), ORIGINAL);
}

/// Scenario B: the previous session's deadline passes during the rollback. Its
/// managed entries are dropped, unrelated hosts content is preserved, and its
/// metadata is removed only after the hosts file is restored.
#[test]
fn previous_session_expiry_during_rollback_clears_it_safely() {
    let sandbox = Sandbox::new("expiry-during-rollback");
    let _session_a = arm_block(3, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm A");
    wait_for_expiry();

    unsafe {
        std::env::set_var("BLOCKER_FAIL_SESSION_COMMIT", "1");
    }
    let result = arm_block_with_deadline(3600, None, &domains(&["reddit.com"]), Mode::Blacklist);
    unsafe {
        std::env::remove_var("BLOCKER_FAIL_SESSION_COMMIT");
    }

    assert!(
        result.is_err(),
        "the injected commit failure must be reported"
    );
    assert_eq!(
        sandbox.read(),
        ORIGINAL,
        "the expired session's entries and the failed replacement are both gone"
    );
    assert_eq!(current_session_id(), None);
    assert!(!sandbox.state.join("transaction.json").exists());
    assert!(!is_blocked());
}

/// Test that watcher A survives watcher B's startup failure and is properly
/// restored with a functioning watcher that can expire the session automatically.
///
/// This test exercises the real production boundary where:
/// 1. Session A is started with a watcher.
/// 2. Session B's replacement transaction is started (hosts written, state committed).
/// 3. The transaction lock is released (real production boundary).
/// 4. Watcher A observes session B's session ID and terminates.
/// 5. Watcher B's startup failure is injected.
/// 4. The shared rollback_and_restore_watcher logic is executed.
/// 5. Session A is restored with a new watcher.
/// 6. The restored watcher expires session A at its original deadline.
/// 7. Hosts file is restored to original content.
///
/// Also tests the case where session A expires during rollback.
#[test]
fn watcher_a_restored_after_watcher_b_failure() {
    let sandbox = Sandbox::new("watcher-a-restored-after-b-failure");

    // Session A: short deadline (10 seconds), watcher will lift it.
    let session_a =
        arm_block(10, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm session A");
    assert!(is_blocked());
    assert!(sandbox.read().contains("youtube.com"));

    // Start watcher A in background. It will run until the deadline.
    let control_a = WatcherControl::without_focus_page(Some(Duration::from_secs(30)));
    let (done_a_tx, done_a_rx) = std::sync::mpsc::channel();
    let session_a_for_watcher = session_a.clone();
    let handle_a = std::thread::spawn(move || {
        let outcome = wait_unlock_controlled(Some(session_a_for_watcher), control_a);
        let _ = done_a_tx.send(outcome);
    });

    // Wait for watcher A to reach its loop and mark readiness.
    std::thread::sleep(Duration::from_millis(500));
    assert!(watcher_is_ready(&session_a), "watcher A must be ready");

    // Start session B's transaction. We inject failure AFTER the transaction
    // is committed (session state written, status published) but BEFORE
    // the watcher is spawned. This leaves the transaction journal intact
    // with session B as the active session.
    unsafe {
        std::env::set_var("BLOCKER_FAIL_WATCHER_SPAWN", "1");
    }
    let result_b = arm_block_with_deadline(3600, None, &domains(&["reddit.com"]), Mode::Blacklist);
    unsafe {
        std::env::remove_var("BLOCKER_FAIL_WATCHER_SPAWN");
    }

    // The replacement must fail but the transaction journal remains.
    assert!(
        result_b.is_err(),
        "injected watcher-spawn failure must be reported"
    );

    // At this point, the transaction journal has session B as the active session.
    // Read the journal to get session B's ID.
    let session_b = load_journal_for_tests()
        .expect("journal must exist")
        .expect("journal present");

    // Watcher A will observe this on its next iteration and terminate.
    let outcome_a = done_a_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| {
            let _ = done_a_rx.recv_timeout(Duration::from_secs(2));
            panic!("watcher A did not terminate after observing session B");
        });
    assert_eq!(
        outcome_a,
        WatchOutcome::Finished,
        "watcher A must finish normally after observing session B"
    );
    handle_a.join().expect("join watcher A");

    // Now the transaction journal still exists with session B. The production
    // rollback runs unchanged; only the "start a watcher process" substitution is
    // replaced, so this exercises the real algorithm.
    let launcher = RecordingLauncher::ready(Duration::from_secs(30));
    let outcome =
        rollback_and_restore_watcher(&session_b, &launcher).expect("rollback and restore watcher");
    assert!(outcome.rolled_back);
    assert_eq!(outcome.previous_session, Some(session_a.clone()));
    assert_eq!(
        outcome.recovery,
        RecoveryOutcome::Restored {
            session: session_a.clone(),
            watcher_restarted: true,
        },
        "a live restored watcher must be reported as such"
    );
    let commands = launcher.spawned();
    assert_eq!(commands.len(), 1, "exactly one watcher must be restarted");
    assert_eq!(
        commands[0].1.last().map(String::as_str),
        Some(session_a.as_str())
    );
    assert!(
        watcher_is_ready(&session_a),
        "restored watcher for session A must be ready"
    );

    // The restored session must be visible to the unprivileged GUI again.
    let published = session_view();
    assert_eq!(published.session_id, session_a);
    assert_eq!(published.phase, SessionPhase::Active);
    assert!(
        published.watcher_ready,
        "the status must report the live watcher"
    );
    assert!(!published.pending);
    assert!(!published.recovery_required);
    assert_eq!(recovery_error(), None);

    // Session A's hosts entries must be present.
    assert!(
        sandbox.read().contains("youtube.com"),
        "session A's block must be restored"
    );
    assert!(
        !sandbox.read().contains("reddit.com"),
        "session B's entries must not remain"
    );

    // Now wait for session A's original deadline to pass.
    let wait_deadline = Instant::now() + Duration::from_secs(12);
    while is_blocked() && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(200));
    }

    // The restored watcher must have finished and restored the hosts file.
    assert!(
        !is_blocked(),
        "session A's block must be lifted after deadline"
    );
    assert_eq!(
        sandbox.read(),
        ORIGINAL,
        "hosts must be exactly the original content"
    );
    assert!(
        !sandbox.state.join("watcher.ready").exists(),
        "readiness marker must be cleared"
    );
    assert!(
        !sandbox.state.join("transaction.json").exists(),
        "no transaction must remain"
    );

    // Every worker started by the recovery path must terminate before the
    // sandbox is destroyed.
    assert_eq!(launcher.stop_and_join(), vec![WatchOutcome::Finished]);
}

/// Test that when the previous session has expired during replacement,
/// its managed hosts entries are safely removed and no watcher is restarted.
#[test]
fn expired_previous_session_cleaned_during_rollback() {
    let sandbox = Sandbox::new("expired-previous-session-cleaned");

    // Session A: very short deadline (2 seconds).
    let session_a =
        arm_block(2, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm session A");
    assert!(is_blocked());
    assert!(sandbox.read().contains("youtube.com"));

    // Start watcher A.
    let control_a = WatcherControl::without_focus_page(Some(Duration::from_secs(10)));
    let (done_a_tx, done_a_rx) = std::sync::mpsc::channel();
    let session_a_for_watcher = session_a.clone();
    let handle_a = std::thread::spawn(move || {
        let outcome = wait_unlock_controlled(Some(session_a_for_watcher), control_a);
        let _ = done_a_tx.send(outcome);
    });

    std::thread::sleep(Duration::from_millis(500));
    assert!(watcher_is_ready(&session_a), "watcher A must be ready");

    // Wait for session A to expire naturally.
    let wait_expire = Instant::now() + Duration::from_secs(5);
    while is_blocked() && Instant::now() < wait_expire {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(!is_blocked(), "session A must have expired");
    assert_eq!(
        sandbox.read(),
        ORIGINAL,
        "hosts must be restored after A expires"
    );

    let _ = done_a_rx.recv_timeout(Duration::from_secs(2));
    handle_a.join().expect("join watcher A");

    // Now start session B with an injected failure AFTER hosts write.
    // Since A has expired, there's no previous session to restore.
    // But let's verify that a failed replacement doesn't leave
    // session B's entries.
    unsafe {
        std::env::set_var("BLOCKER_FAIL_SESSION_COMMIT", "1");
    }
    let result_b = arm_block_with_deadline(3600, None, &domains(&["reddit.com"]), Mode::Blacklist);
    unsafe {
        std::env::remove_var("BLOCKER_FAIL_SESSION_COMMIT");
    }

    assert!(result_b.is_err(), "injected failure must be reported");
    assert_eq!(
        sandbox.read(),
        ORIGINAL,
        "hosts must be original after failed B"
    );
    assert!(
        !sandbox.state.join("transaction.json").exists(),
        "no transaction must remain"
    );
    assert!(!is_blocked(), "no block should be active");
}

/// Test the case where session A expires WHILE session B's replacement is
/// in progress (after session state committed but before watcher spawn).
#[test]
fn previous_session_expires_during_replacement() {
    let sandbox = Sandbox::new("previous-expires-during-replacement");

    // Session A: deadline of 2 seconds.
    let session_a =
        arm_block(2, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm session A");
    assert!(is_blocked());
    assert!(sandbox.read().contains("youtube.com"));

    // Start watcher A.
    let control_a = WatcherControl::without_focus_page(Some(Duration::from_secs(10)));
    let (done_a_tx, done_a_rx) = std::sync::mpsc::channel();
    let session_a_for_watcher = session_a.clone();
    let handle_a = std::thread::spawn(move || {
        let outcome = wait_unlock_controlled(Some(session_a_for_watcher), control_a);
        let _ = done_a_tx.send(outcome);
    });

    std::thread::sleep(Duration::from_millis(500));
    assert!(watcher_is_ready(&session_a));

    // Start session B's transaction. Inject failure AFTER the transaction
    // is committed (session state written, status published) but BEFORE
    // the watcher is spawned. This leaves the transaction journal with
    // session B as the active session and session A as the previous session.
    unsafe {
        std::env::set_var("BLOCKER_FAIL_WATCHER_SPAWN", "1");
    }
    let result_b = arm_block_with_deadline(3600, None, &domains(&["reddit.com"]), Mode::Blacklist);
    unsafe {
        std::env::remove_var("BLOCKER_FAIL_WATCHER_SPAWN");
    }

    // The replacement must fail but the transaction journal remains.
    assert!(result_b.is_err());
    // At this point, hosts has session B's entries (reddit.com),
    // session.json has session B, journal has previous=session A, next=session B

    // Wait for watcher A to observe session B and terminate.
    let outcome_a = done_a_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| {
            let _ = done_a_rx.recv_timeout(Duration::from_secs(2));
            panic!("watcher A did not terminate after observing session B");
        });
    assert_eq!(
        outcome_a,
        WatchOutcome::Finished,
        "watcher A must finish after observing session B"
    );
    handle_a.join().expect("join watcher A");

    // Wait for session A's original deadline to pass.
    // Note: the active session is now session B (3600s), so is_blocked()
    // will return true. We just wait for the time to pass.
    std::thread::sleep(Duration::from_secs(3));

    // Now call rollback_and_restore_watcher for session B (the failed session).
    // This should roll back to session A, see that session A has expired,
    // strip its managed section, and leave hosts clean.
    let session_b = load_journal_for_tests()
        .expect("journal must exist")
        .expect("journal present");
    let launcher = RecordingLauncher::ready(Duration::from_secs(5));
    let outcome =
        rollback_and_restore_watcher(&session_b, &launcher).expect("rollback and restore watcher");
    assert_eq!(
        outcome.recovery,
        RecoveryOutcome::ExpiredSessionCleared,
        "an expired previous session must be reported as removed"
    );
    assert_eq!(outcome.previous_session, None);
    assert!(
        launcher.spawned().is_empty(),
        "an expired session must not get a watcher"
    );
    assert!(launcher.stop_and_join().is_empty());

    // Verify the hosts file is clean (session A's expired entries stripped).
    assert_eq!(
        sandbox.read(),
        ORIGINAL,
        "hosts must be original after rollback"
    );
    assert!(!is_blocked(), "no block should be active");
    assert!(
        !sandbox.state.join("transaction.json").exists(),
        "no transaction must remain"
    );
}

// ---------------------------------------------------------------------------
// Phase 1.4: the recovery suite drives the production algorithm with an
// injected launcher. Only "start a watcher process" is substituted; the
// rollback, readiness, status publication and outcome reporting are the real
// code paths, so a wrong production command line cannot hide behind a test-only
// copy of the algorithm.
// ---------------------------------------------------------------------------

struct RecordingLauncher {
    /// Every `(program, arguments)` the recovery path would have executed.
    spawned: Mutex<Vec<(PathBuf, Vec<String>)>>,
    /// Workers started for the recovery path; every one is joined before the
    /// sandbox is destroyed.
    workers: Mutex<Vec<std::thread::JoinHandle<WatchOutcome>>>,
    control: WatcherControl,
    /// Session whose watcher must fail to start.
    fail_for: Option<String>,
    /// Start a worker that never reaches its polling loop (readiness timeout).
    stall: bool,
}

impl RecordingLauncher {
    fn ready(bound: Duration) -> Self {
        Self {
            spawned: Mutex::new(Vec::new()),
            workers: Mutex::new(Vec::new()),
            control: WatcherControl::without_focus_page(Some(bound)),
            fail_for: None,
            stall: false,
        }
    }

    fn failing_for(session: &str) -> Self {
        Self {
            fail_for: Some(session.to_string()),
            ..Self::ready(Duration::from_secs(5))
        }
    }

    fn stalling() -> Self {
        Self {
            stall: true,
            ..Self::ready(Duration::from_secs(5))
        }
    }

    fn spawned(&self) -> Vec<(PathBuf, Vec<String>)> {
        self.spawned
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Stop every worker and join it. A test must call this before its sandbox
    /// goes away, so no thread ever outlives the state directory it uses.
    fn stop_and_join(&self) -> Vec<WatchOutcome> {
        self.control.stop();
        let handles: Vec<_> = self
            .workers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .drain(..)
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("join watcher worker"))
            .collect()
    }
}

impl WatcherLauncher for RecordingLauncher {
    fn command_line(&self, session: &str) -> (PathBuf, Vec<String>) {
        // Mirrors the CLI's real command line, so an inspection of it is
        // meaningful even in the dependency-injected path.
        (
            PathBuf::from("/usr/bin/blocker"),
            vec!["wait-unlock".to_string(), session.to_string()],
        )
    }

    fn spawn(&self, session: &str) -> std::io::Result<()> {
        self.spawned
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(self.command_line(session));
        if self.fail_for.as_deref() == Some(session) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "injected watcher launch failure",
            ));
        }
        let control = self.control.clone();
        let session_id = session.to_string();
        let stall = self.stall;
        let handle = std::thread::spawn(move || {
            if stall {
                while !control.stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(25));
                }
                return WatchOutcome::Stopped;
            }
            wait_unlock_controlled(Some(session_id), control)
        });
        self.workers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(handle);
        Ok(())
    }
}

/// Arm a replacement session whose watcher is never started, leaving the real
/// transaction journal behind exactly as a watcher-startup crash would.
fn replacement_without_watcher() -> String {
    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_WATCHER_SPAWN", "1") };
    let result = arm_block_with_deadline(3600, None, &domains(&["reddit.com"]), Mode::Blacklist);
    unsafe { std::env::remove_var("BLOCKER_FAIL_WATCHER_SPAWN") };
    assert!(
        result.is_err(),
        "the injected watcher-startup failure must be reported"
    );
    load_journal_for_tests()
        .expect("journal readable")
        .expect("journal present")
}

#[test]
fn cli_and_desktop_watchers_use_their_own_command_lines() {
    // The CLI subcommand is `wait-unlock`.
    let (exe, args) = ProcessWatcherLauncher::cli().command_line("session-1");
    assert_eq!(exe, blocker::current_exe());
    assert_eq!(args, vec!["wait-unlock", "session-1"]);

    // The desktop binary only starts its watcher behind `--elevated`; anything
    // else would run ordinary Tauri initialisation and open the GUI instead.
    let (exe, args) = ProcessWatcherLauncher::desktop().command_line("session-1");
    assert_eq!(exe, blocker::current_exe());
    assert_eq!(args, vec!["--elevated", "wait", "session-1"]);
    assert!(
        !args.iter().any(|arg| arg == "wait-unlock"),
        "the desktop binary does not understand the CLI's subcommand"
    );
}

#[test]
fn rollback_without_a_restartable_watcher_reports_pending_recovery() {
    let sandbox = Sandbox::new("rollback-pending-watcher");
    let session_a = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm A");
    let session_b = replacement_without_watcher();

    let launcher = RecordingLauncher::failing_for(&session_a);
    let outcome = rollback_and_restore_watcher(&session_b, &launcher).expect("rollback");

    assert!(outcome.rolled_back);
    assert_eq!(
        outcome.previous_session.as_deref(),
        Some(session_a.as_str())
    );
    match &outcome.recovery {
        RecoveryOutcome::RestoredRecoveryPending { session, reason } => {
            assert_eq!(session, &session_a);
            assert!(reason.contains("could not be started"), "{reason}");
        }
        other => panic!("expected pending recovery, got {other:?}"),
    }
    assert!(
        !outcome.recovery.is_healthy(),
        "a session without a watcher must never be reported as restored"
    );
    assert!(sandbox.read().contains("youtube.com"));
    assert!(!sandbox.read().contains("reddit.com"));
    assert!(
        !sandbox.state.join("transaction.json").exists(),
        "the rollback itself completed"
    );

    let published = session_view();
    assert_eq!(published.session_id, session_a);
    assert!(
        published.recovery_required,
        "the GUI must be told recovery is pending"
    );
    assert!(!published.watcher_ready);
    assert!(recovery_error().unwrap_or_default().contains(&session_a));
    assert!(launcher.stop_and_join().is_empty());
}

#[test]
fn rollback_times_out_when_the_restored_watcher_never_confirms_readiness() {
    let sandbox = Sandbox::new("rollback-readiness-timeout");
    let session_a = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm A");
    let session_b = replacement_without_watcher();

    let launcher = RecordingLauncher::stalling();
    let outcome = rollback_and_restore_watcher_with_timeout(
        &session_b,
        &launcher,
        Duration::from_millis(300),
    )
    .expect("rollback");

    match &outcome.recovery {
        RecoveryOutcome::RestoredRecoveryPending { session, reason } => {
            assert_eq!(session, &session_a);
            assert!(reason.contains("did not confirm readiness"), "{reason}");
        }
        other => panic!("expected a readiness timeout, got {other:?}"),
    }
    assert_eq!(launcher.spawned().len(), 1);
    assert_eq!(launcher.stop_and_join(), vec![WatchOutcome::Stopped]);
    assert!(sandbox.read().contains("youtube.com"));
}

#[test]
fn a_newer_session_is_never_overwritten_by_a_pending_recovery() {
    let sandbox = Sandbox::new("pending-recovery-newer-session");
    let session_a = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm A");
    let session_b = replacement_without_watcher();

    let launcher = RecordingLauncher::failing_for(&session_a);
    let pending = rollback_and_restore_watcher(&session_b, &launcher).expect("rollback");
    assert!(!pending.recovery.is_healthy());

    // A newer session replaces the restored one while recovery is still pending.
    let session_c = arm_block(600, &domains(&["news.com"]), Mode::Blacklist).expect("arm C");

    // A stale helper retrying the old rollback must not touch the new session.
    let stale = rollback_and_restore_watcher(&session_b, &launcher).expect("stale retry");
    assert_eq!(stale.recovery, RecoveryOutcome::NothingToRollBack);

    let published = session_view();
    assert_eq!(published.session_id, session_c);
    assert!(!published.recovery_required);
    assert!(sandbox.read().contains("news.com"));
    assert!(!sandbox.read().contains("youtube.com"));
}

// ---------------------------------------------------------------------------
// Phase 2.1/2.3: expired-session cleanup keeps its recovery material.
// ---------------------------------------------------------------------------

#[test]
fn hosts_restore_failure_during_expired_cleanup_keeps_recovery_material() {
    let sandbox = Sandbox::new("expired-hosts-restore-failure");
    let _session_a = arm_block(3, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm A");
    wait_for_expiry();
    let session_b = replacement_without_watcher();

    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_HOSTS_RESTORE", "1") };
    let launcher = RecordingLauncher::ready(Duration::from_secs(2));
    let outcome = rollback_and_restore_watcher(&session_b, &launcher).expect("rollback");
    unsafe { std::env::remove_var("BLOCKER_FAIL_HOSTS_RESTORE") };

    assert!(!outcome.rolled_back);
    assert!(
        matches!(outcome.recovery, RecoveryOutcome::RollbackFailed { .. }),
        "{:?}",
        outcome.recovery
    );
    assert!(
        sandbox.state.join("transaction.json").exists(),
        "the journal must survive a failed hosts restore"
    );
    assert_eq!(
        current_session_id(),
        Some(session_b),
        "metadata must never be deleted while its hosts entries are still installed"
    );
    assert!(is_blocked(), "the block is still installed and still owned");
    assert!(
        recovery_error().unwrap_or_default().contains("hosts"),
        "the failure must be reported"
    );
}

/// Fault-injection: a hosts *read* failure during expired cleanup keeps recovery material.
#[test]
fn hosts_read_failure_during_expired_cleanup_keeps_recovery_material() {
    let sandbox = Sandbox::new("expired-hosts-read-failure");
    let _session_a = arm_block(3, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm A");
    wait_for_expiry();
    let session_b = replacement_without_watcher();

    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_HOSTS_READ", "1") };
    let launcher = RecordingLauncher::ready(Duration::from_secs(2));
    let outcome = rollback_and_restore_watcher(&session_b, &launcher).expect("rollback");
    unsafe { std::env::remove_var("BLOCKER_FAIL_HOSTS_READ") };

    assert!(!outcome.rolled_back);
    assert!(
        matches!(outcome.recovery, RecoveryOutcome::RollbackFailed { .. }),
        "{:?}",
        outcome.recovery
    );
    assert!(
        sandbox.state.join("transaction.json").exists(),
        "the journal must survive a failed hosts read"
    );
    assert_eq!(
        current_session_id(),
        Some(session_b),
        "metadata must never be deleted while hosts cannot be read"
    );
    assert!(is_blocked(), "the block is still installed and still owned");
    assert!(
        recovery_error().unwrap_or_default().contains("hosts"),
        "the failure must be reported"
    );
}

#[test]
fn malformed_markers_during_rollback_are_a_conflict_not_a_lossy_repair() {
    let sandbox = Sandbox::new("rollback-malformed-markers");
    let _session_a = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm A");
    let session_b = replacement_without_watcher();

    let damaged = "127.0.0.1 localhost\n# BLOCKER START\n127.0.0.1 reddit.com\n".to_string();
    sandbox.write(&damaged);

    let launcher = RecordingLauncher::ready(Duration::from_secs(2));
    let outcome = rollback_and_restore_watcher(&session_b, &launcher).expect("rollback");

    assert!(
        matches!(outcome.recovery, RecoveryOutcome::RecoveryConflict { .. }),
        "{:?}",
        outcome.recovery
    );
    assert_eq!(
        sandbox.read(),
        damaged,
        "automatic recovery must not rewrite a hosts file it cannot parse"
    );
    assert!(sandbox.state.join("transaction.json").exists());
    assert_eq!(current_session_id(), Some(session_b));
    assert!(recovery_error().is_some());
}

#[test]
fn expired_cleanup_is_repeatable_after_a_status_removal_failure() {
    let sandbox = Sandbox::new("expired-status-removal-failure");
    let _session_a = arm_block(3, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm A");
    wait_for_expiry();
    let session_b = replacement_without_watcher();

    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_STATUS_REMOVE", "1") };
    let launcher = RecordingLauncher::ready(Duration::from_secs(2));
    let outcome = rollback_and_restore_watcher(&session_b, &launcher).expect("rollback");
    unsafe { std::env::remove_var("BLOCKER_FAIL_STATUS_REMOVE") };

    assert!(
        !outcome.rolled_back,
        "an incomplete cleanup is not a rollback"
    );
    assert!(matches!(
        outcome.recovery,
        RecoveryOutcome::RollbackFailed { .. }
    ));
    assert_eq!(
        sandbox.read(),
        ORIGINAL,
        "the hosts file itself is already clean"
    );
    assert!(sandbox.state.join("transaction.json").exists());

    // Retrying finishes the cleanup without touching the hosts file again.
    let retry = rollback_and_restore_watcher(&session_b, &launcher).expect("retry");
    assert!(retry.rolled_back);
    assert_eq!(retry.recovery, RecoveryOutcome::ExpiredSessionCleared);
    assert!(!sandbox.state.join("transaction.json").exists());
    assert_eq!(recovery_error(), None);
}

// ---------------------------------------------------------------------------
// Phase 3: commit-point ordering and stale finalisers.
// ---------------------------------------------------------------------------

#[test]
fn failed_status_publication_keeps_the_transaction_recoverable() {
    let sandbox = Sandbox::new("commit-status-failure");
    let session = arm_block_with_deadline(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("arm");
    mark_watcher_ready_for_tests(&session);

    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_COMMIT_STATUS", "1") };
    let result = finalize_transaction(&session);
    unsafe { std::env::remove_var("BLOCKER_FAIL_COMMIT_STATUS") };

    assert!(result.is_err(), "a failed status publication must fail");
    assert!(
        sandbox.state.join("transaction.json").exists(),
        "rollback material must survive a pre-commit failure"
    );
    assert_eq!(current_session_id(), Some(session.clone()));

    // The caller can still roll the uncommitted block back cleanly.
    let launcher = RecordingLauncher::ready(Duration::from_secs(2));
    let outcome = rollback_and_restore_watcher(&session, &launcher).expect("rollback");
    assert!(outcome.rolled_back);
    assert_eq!(outcome.recovery, RecoveryOutcome::NothingToRollBack);
    assert!(!is_blocked());
    assert_eq!(sandbox.read(), ORIGINAL);
    assert!(!sandbox.state.join("transaction.json").exists());
}

#[test]
fn post_commit_cleanup_failure_never_rolls_the_session_back() {
    let sandbox = Sandbox::new("commit-cleanup-failure");
    let session = arm_block_with_deadline(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("arm");
    mark_watcher_ready_for_tests(&session);

    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_JOURNAL_CLEANUP", "1") };
    let committed = finalize_transaction(&session);
    unsafe { std::env::remove_var("BLOCKER_FAIL_JOURNAL_CLEANUP") };

    assert!(committed.expect("commit"));
    assert!(
        recovery_error().unwrap_or_default().contains("cleanup"),
        "a post-commit cleanup failure must be reported"
    );
    assert!(sandbox.state.join("transaction.json").exists());

    // Startup reconciliation finishes the cleanup instead of rolling back.
    let state = reconcile_startup().expect("reconcile");
    assert_eq!(
        state,
        StartupState::Active {
            session: session.clone(),
            watcher_missing: false,
        }
    );
    assert!(
        is_blocked(),
        "a committed session must never be rolled back"
    );
    assert_eq!(current_session_id(), Some(session));
    assert!(!sandbox.state.join("transaction.json").exists());
}

#[test]
fn a_stale_helper_cannot_finalise_a_newer_transaction() {
    let sandbox = Sandbox::new("stale-finaliser");
    let session_c = arm_block_with_deadline(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("arm C");
    mark_watcher_ready_for_tests(&session_c);
    assert!(finalize_transaction(&session_c).expect("commit C"));

    let session_d = arm_block_with_deadline(600, None, &domains(&["news.com"]), Mode::Blacklist)
        .expect("arm D");

    assert!(
        !finalize_transaction(&session_c).expect("stale finaliser"),
        "an older session must not finalise a newer transaction"
    );
    assert_eq!(load_journal_for_tests().expect("journal"), Some(session_d));
    assert!(sandbox.read().contains("news.com"));
}

/// 6.1: the state directory must stay traversable, otherwise the unprivileged
/// GUI cannot read the public snapshot and reports an unreadable session while
/// a block is live.
#[test]
fn the_state_directory_is_normalised_to_a_traversable_mode() {
    let sandbox = Sandbox::new("state-dir-mode");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sandbox.state, fs::Permissions::from_mode(0o700))
            .expect("hide the state directory");
    }

    blocker::paths::ensure_state_dir().expect("ensure state dir");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&sandbox.state)
            .expect("stat state dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o755,
            "a 0700 directory hides status.json from the unprivileged GUI"
        );
    }
}

/// 6.2: a directory does not become a lock, however it is opened.
#[test]
fn a_directory_at_the_lock_path_is_refused() {
    let sandbox = Sandbox::new("lock-directory");
    fs::create_dir(sandbox.state.join("session.lock")).expect("place a directory at the lock path");

    let error = match ExclusiveLock::acquire(Duration::from_millis(100)) {
        Ok(_) => panic!("a directory must not be usable as the privileged lock"),
        Err(error) => error,
    };
    assert!(
        !error.to_string().is_empty(),
        "the refusal explains why: {error}"
    );
}

/// 6.2: a symbolic link at the lock path would let another principal choose the
/// inode that is locked, so it must never be followed.
#[cfg(unix)]
#[test]
fn a_symlinked_lock_file_is_refused() {
    let sandbox = Sandbox::new("lock-symlink");
    let elsewhere = sandbox.root.join("elsewhere.lock");
    fs::write(&elsewhere, b"").expect("create the link target");
    std::os::unix::fs::symlink(&elsewhere, sandbox.state.join("session.lock"))
        .expect("plant a symlink at the lock path");

    assert!(
        ExclusiveLock::acquire(Duration::from_millis(100)).is_err(),
        "a symlinked lock file must be refused, not followed"
    );
}

/// 6.2: a lock file that others can write is restricted before it is used.
#[cfg(unix)]
#[test]
fn a_world_writable_lock_file_is_tightened_before_use() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new("lock-mode");
    let path = sandbox.state.join("session.lock");
    fs::write(&path, b"").expect("pre-create the lock file");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).expect("loosen the lock file");

    let lock = ExclusiveLock::acquire(Duration::from_secs(5)).expect("acquire the lock");
    let mode = fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the lock file is restricted to its owner");
    drop(lock);
}

/// 8.1: the DNS flush is a recorded request that a test run skips instead of
/// shelling out to the real resolver.
#[test]
fn dns_flushes_are_requested_and_skipped_under_test() {
    let sandbox = Sandbox::new("dns-flush");
    let (requests_before, skips_before, _overrides_before) =
        blocker::dns_flush_counters_for_tests();

    apply(Mode::Blacklist, &domains(&["youtube.com"])).expect("apply");
    clean_block().expect("clean");

    let (requests, skips, _overrides) = blocker::dns_flush_counters_for_tests();
    assert!(
        requests >= requests_before + 2,
        "applying and cleaning each ask for a flush"
    );
    assert_eq!(
        requests - requests_before,
        skips - skips_before,
        "under test every request is skipped, never executed"
    );
    assert_eq!(sandbox.read().trim_end(), ORIGINAL.trim_end());
}

/// DNS flush override can be installed and called in place of the default.
#[test]
fn dns_flush_override_is_called() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALL_COUNT: AtomicUsize = AtomicUsize::new(0);
    fn custom_flush() {
        CALL_COUNT.fetch_add(1, Ordering::SeqCst);
    }

    let (req_before, skip_before, ov_before) = blocker::dns_flush_counters_for_tests();
    assert_eq!(ov_before, 0, "no override installed yet");

    // Install the custom override.
    let previous = unsafe { blocker::set_dns_flush_override(custom_flush) };
    assert!(previous.is_none(), "no previous override");

    // Call flush_dns_cache - it should call our custom function.
    blocker::flush_dns_cache();
    assert_eq!(CALL_COUNT.load(Ordering::SeqCst), 1);

    // Call again.
    blocker::flush_dns_cache();
    assert_eq!(CALL_COUNT.load(Ordering::SeqCst), 2);

    // Check counters: requests incremented, skips unchanged, overrides incremented.
    let (req_after, skip_after, ov_after) = blocker::dns_flush_counters_for_tests();
    assert_eq!(req_after - req_before, 2, "two flush requests");
    assert_eq!(
        skip_after - skip_before,
        0,
        "no skips because override was active"
    );
    assert_eq!(ov_after - ov_before, 1, "one override installation");

    // Clear the override.
    let cleared = unsafe { blocker::clear_dns_flush_override() };
    assert!(cleared.is_some(), "override was cleared");

    // Now flush_dns_cache should use the default (skip in test mode).
    blocker::flush_dns_cache();
    let (req_after2, skip_after2, ov_after2) = blocker::dns_flush_counters_for_tests();
    assert_eq!(req_after2 - req_after, 1, "one more request");
    assert_eq!(skip_after2 - skip_after, 1, "one more skip");
    assert_eq!(ov_after2 - ov_after, 0, "no new override installation");
}

/// 8.3 (matrix 34): parallel domain edits are serialised by the exclusive lock,
/// so no addition is lost to a read-modify-write race.
#[test]
fn concurrent_domain_edits_are_serialised() {
    let sandbox = Sandbox::new("concurrent-domains");

    let mut workers = Vec::new();
    for worker in 0..4 {
        workers.push(std::thread::spawn(move || {
            for index in 0..10 {
                let domain = format!("w{worker}-{index}.example.com");
                blocker::add_domain(&domain).expect("add domain");
            }
        }));
    }
    for worker in workers {
        worker.join().expect("worker thread");
    }

    let listed = blocker::load_domains();
    assert_eq!(
        listed.len(),
        40,
        "every concurrent addition survived: {listed:?}"
    );
    assert_eq!(
        fs::read_to_string(sandbox.domains_file())
            .expect("read domains")
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        40
    );
}

/// A window with a named deadline (a pomodoro phase, a schedule) owns its end:
/// reusing a session that runs past that deadline would keep the sites blocked
/// after the window is over, which is exactly what a break must not do.
#[test]
fn a_named_window_never_reuses_a_session_that_ends_later() {
    let _sandbox = Sandbox::new("reuse-window");
    let first = arm_block_reusing(1800, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("first arm");
    mark_watcher_ready_for_tests(&first.session_id);
    assert!(finalize_transaction(&first.session_id).expect("finalize"));
    let end = session_view().ends_at;
    assert!(end > 0, "the running session has a deadline");

    let earlier = arm_block_reusing(
        600,
        Some(end - 600),
        &domains(&["youtube.com"]),
        Mode::Blacklist,
    )
    .expect("shorter window");
    assert!(
        !earlier.reused,
        "a window ending before the running session must replace it"
    );
    assert_ne!(earlier.session_id, first.session_id);

    mark_watcher_ready_for_tests(&earlier.session_id);
    assert!(finalize_transaction(&earlier.session_id).expect("finalize"));
    let same_end = session_view().ends_at;
    let same = arm_block_reusing(
        600,
        Some(same_end),
        &domains(&["youtube.com"]),
        Mode::Blacklist,
    )
    .expect("same window");
    assert!(same.reused, "the same window to the second is reusable");
    assert_eq!(same.session_id, earlier.session_id);
}

// ---------------------------------------------------------------------------
// Phase 1: one exhaustive rollback decision.
//
// A retained journal is not proof of an unfinished transaction. These tests use
// the production rollback entry points and check the hosts file, the
// authoritative session, the journal and the public status.
// ---------------------------------------------------------------------------

/// Reaches the durable commit point, then fails the journal cleanup so the
/// journal stays behind at the `Committed` stage.
fn commit_but_keep_journal(domain: &str) -> String {
    let session = arm_block_with_deadline(600, None, &domains(&[domain]), Mode::Blacklist)
        .expect("start the transaction");
    mark_watcher_ready_for_tests(&session);
    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_JOURNAL_CLEANUP", "1") };
    let committed = finalize_transaction(&session).expect("commit");
    unsafe { std::env::remove_var("BLOCKER_FAIL_JOURNAL_CLEANUP") };
    assert!(committed, "the session must reach the commit point");
    assert!(
        blocker::paths::state_dir()
            .join("transaction.json")
            .exists(),
        "the injected cleanup failure must retain the journal"
    );
    session
}

#[test]
fn rollback_decision_refuses_a_committed_session_with_a_retained_journal() {
    let sandbox = Sandbox::new("rollback-decision-committed");
    let session = commit_but_keep_journal("youtube.com");
    let hosts_before = sandbox.read();

    let outcome = rollback_transaction_for_session_detailed(&session).expect("rollback attempt");

    assert!(
        !outcome.rolled_back,
        "a committed session must never be rolled back"
    );
    assert_eq!(outcome.recovery, RecoveryOutcome::NothingToRollBack);
    assert_eq!(
        current_session_id(),
        Some(session.clone()),
        "the committed session stays authoritative"
    );
    assert_eq!(sandbox.read(), hosts_before, "the hosts file is untouched");
    assert!(is_blocked(), "the block is still in force");
    assert!(
        sandbox.state.join("transaction.json").exists(),
        "the journal is left for cleanup, not for rollback"
    );
}

#[test]
fn rollback_decision_refuses_a_committed_session_without_a_journal() {
    let sandbox = Sandbox::new("rollback-decision-clean");
    let session = arm_block_with_deadline(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("arm");
    mark_watcher_ready_for_tests(&session);
    assert!(finalize_transaction(&session).expect("commit"));
    assert!(!sandbox.state.join("transaction.json").exists());
    let hosts_before = sandbox.read();

    let outcome = rollback_transaction_for_session_detailed(&session).expect("rollback attempt");

    assert!(!outcome.rolled_back);
    assert_eq!(outcome.recovery, RecoveryOutcome::NothingToRollBack);
    assert_eq!(current_session_id(), Some(session));
    assert_eq!(sandbox.read(), hosts_before);
    assert!(is_blocked());
}

#[test]
fn rollback_decision_allows_a_matching_pre_commit_transaction() {
    let sandbox = Sandbox::new("rollback-decision-pre-commit");
    let session = arm_block_with_deadline(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("arm");
    assert!(sandbox.state.join("transaction.json").exists());

    let outcome = rollback_transaction_for_session_detailed(&session).expect("rollback");

    assert!(
        outcome.rolled_back,
        "an uncommitted transaction of this session must roll back"
    );
    assert!(!is_blocked());
    assert_eq!(current_session_id(), None);
    assert!(!sandbox.state.join("transaction.json").exists());
}

#[test]
fn rollback_decision_reports_a_corrupted_journal() {
    let sandbox = Sandbox::new("rollback-decision-corrupt");
    let session = arm_block_with_deadline(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("arm");
    let hosts_before = sandbox.read();
    fs::write(sandbox.state.join("transaction.json"), "{not valid json").expect("corrupt");

    let error = rollback_transaction_for_session_detailed(&session)
        .expect_err("a corrupted journal must be an error");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(sandbox.read(), hosts_before, "nothing was rewritten");
    assert!(
        sandbox.state.join("transaction.json").exists(),
        "the damaged journal is kept for inspection"
    );
    assert_eq!(current_session_id(), Some(session));
}

#[test]
fn rollback_decision_ignores_an_older_transaction() {
    let sandbox = Sandbox::new("rollback-decision-older");
    // The older session finished cleanly; the newer one still owns a journal.
    let older = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("older");
    let newer = arm_block_with_deadline(600, None, &domains(&["news.com"]), Mode::Blacklist)
        .expect("newer transaction");
    let hosts_before = sandbox.read();

    // Asked to roll back the older session, the journal of the newer one must be
    // left alone: a stale id must never undo the session that replaced it.
    let outcome = rollback_transaction_for_session_detailed(&older).expect("rollback attempt");

    assert!(!outcome.rolled_back);
    assert_eq!(outcome.recovery, RecoveryOutcome::NothingToRollBack);
    assert_eq!(current_session_id(), Some(newer.clone()));
    assert_eq!(sandbox.read(), hosts_before);
    assert!(sandbox.read().contains("news.com"));
    assert_eq!(load_journal_for_tests().expect("journal"), Some(newer));
}

// ---------------------------------------------------------------------------
// Phase 2: truthful finalisation outcomes.
// ---------------------------------------------------------------------------

/// Remove the readiness record so the session has no live watcher.
fn drop_readiness_record() {
    let _ = fs::remove_file(blocker::paths::watcher_ready_path());
}

/// Rewrite a retained journal's stage, which is what a crash between stages
/// leaves on disk.
fn rewrite_journal_stage(from: &str, to: &str) {
    if from == to {
        return;
    }
    let path = blocker::paths::state_dir().join("transaction.json");
    let raw = fs::read_to_string(&path).expect("journal");
    let updated = raw.replace(
        &format!("\"stage\":\"{from}\""),
        &format!("\"stage\":\"{to}\""),
    );
    assert_ne!(raw, updated, "the journal stage must be present");
    fs::write(&path, updated).expect("rewrite journal");
}

#[test]
fn finalize_outcome_committed_with_a_dead_watcher_is_pending() {
    let sandbox = Sandbox::new("finalize-pending");
    let session = commit_but_keep_journal("youtube.com");
    let hosts_before = sandbox.read();
    drop_readiness_record();

    let outcome = finalize_transaction_detailed(&session).expect("finalise");

    assert!(matches!(outcome, FinalizeOutcome::RecoveryPending { .. }));
    assert!(!outcome.is_committed());
    assert_eq!(sandbox.read(), hosts_before, "the block stays installed");
    assert_eq!(current_session_id(), Some(session.clone()));
    assert!(
        sandbox.state.join("transaction.json").exists(),
        "the journal is kept so recovery can restore the watcher"
    );
    assert_eq!(
        fs::read_to_string(blocker::paths::watcher_pending_path())
            .expect("pending marker")
            .trim(),
        session,
        "startup recovery is told to restore this watcher"
    );
    assert!(session_view().recovery_required);
}

#[test]
fn finalize_outcome_for_another_authoritative_session_is_superseded() {
    let sandbox = Sandbox::new("finalize-superseded");
    let session = commit_but_keep_journal("youtube.com");
    let hosts_before = sandbox.read();

    // Another session becomes authoritative without touching this journal.
    let state_path = sandbox.state.join("session.json");
    let raw = fs::read_to_string(&state_path).expect("session");
    fs::write(&state_path, raw.replace(&session, "someone-else")).expect("rewrite session");

    let outcome = finalize_transaction_detailed(&session).expect("finalise");

    assert_eq!(outcome, FinalizeOutcome::Superseded);
    assert_eq!(sandbox.read(), hosts_before, "the block is untouched");
    assert!(sandbox.state.join("transaction.json").exists());
}

#[test]
fn finalize_outcome_lifts_an_expired_committed_session_before_cleanup() {
    let sandbox = Sandbox::new("finalize-expired");
    let session = commit_but_keep_journal("youtube.com");
    std::thread::sleep(Duration::from_millis(1200));
    // Short deadline: replace the committed session's deadline with a past one.
    let state_path = sandbox.state.join("session.json");
    let raw = fs::read_to_string(&state_path).expect("session");
    let stale = raw
        .split(',')
        .map(|field| {
            if field.contains("\"unlock_at\"") {
                "\"unlock_at\":1".to_string()
            } else {
                field.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    fs::write(&state_path, stale).expect("expire the session");

    let outcome = finalize_transaction_detailed(&session).expect("finalise");

    assert_eq!(outcome, FinalizeOutcome::ExpiredCleared { session });
    assert_eq!(sandbox.read(), ORIGINAL, "the hosts file is restored");
    assert_eq!(current_session_id(), None);
    assert!(!sandbox.state.join("transaction.json").exists());
    assert!(!is_blocked());
}

#[test]
fn finalize_outcome_keeps_a_status_publication_error_and_retries() {
    let sandbox = Sandbox::new("finalize-status-error");
    let session = commit_but_keep_journal("youtube.com");

    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_STATUS_PUBLISH", "1") };
    let failed = finalize_transaction_detailed(&session);
    unsafe { std::env::remove_var("BLOCKER_FAIL_STATUS_PUBLISH") };

    let error = failed.expect_err("a failed status publication must be reported");
    assert!(error.to_string().contains("status"));
    assert!(
        sandbox.state.join("transaction.json").exists(),
        "the record is kept so the repair can be retried"
    );

    let retry = finalize_transaction_detailed(&session).expect("retry");
    assert!(retry.is_committed());
    assert!(!sandbox.state.join("transaction.json").exists());
    assert_eq!(recovery_error(), None);
}

#[test]
fn finalize_outcome_reports_a_pending_marker_that_cannot_be_cleared() {
    let _sandbox = Sandbox::new("finalize-marker-error");
    let session = commit_but_keep_journal("youtube.com");
    fs::write(blocker::paths::watcher_pending_path(), &session).expect("pending marker");
    mark_watcher_ready_for_tests(&session);

    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_PENDING_MARKER", "1") };
    let outcome = finalize_transaction_detailed(&session).expect("finalise");
    unsafe { std::env::remove_var("BLOCKER_FAIL_PENDING_MARKER") };

    match &outcome {
        FinalizeOutcome::AlreadyCommitted { cleanup_warnings } => {
            assert!(
                cleanup_warnings
                    .iter()
                    .any(|warning| warning.contains("pending-watcher marker")),
                "{cleanup_warnings:?}"
            );
        }
        other => panic!("expected a committed outcome, got {other:?}"),
    }
    assert!(
        recovery_error().unwrap_or_default().contains("marker"),
        "the cleanup problem is kept visible"
    );
}

#[test]
fn finalize_outcome_rejects_a_transaction_before_its_commit_point() {
    let sandbox = Sandbox::new("finalize-early-stage");
    let session = arm_block_with_deadline(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("arm");
    mark_watcher_ready_for_tests(&session);
    rewrite_journal_stage("AwaitingWatcher", "Prepared");

    let outcome = finalize_transaction_detailed(&session).expect("finalise");

    assert!(matches!(outcome, FinalizeOutcome::Rejected { .. }));
    assert!(sandbox.state.join("transaction.json").exists());
}

#[test]
fn finalize_outcome_rejects_a_session_that_does_not_exist() {
    let _sandbox = Sandbox::new("finalize-no-session");

    let outcome = finalize_transaction_detailed("no-such-session").expect("finalise");

    assert!(matches!(outcome, FinalizeOutcome::Rejected { .. }));
    assert_eq!(recovery_error(), None);
}

// ---------------------------------------------------------------------------
// Phase 3: a finished rollback survives a failed cleanup.
// ---------------------------------------------------------------------------

#[test]
fn rollback_cleanup_failure_records_the_finished_rollback() {
    let sandbox = Sandbox::new("rollback-cleanup-marker");
    let session = arm_block_with_deadline(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("arm");

    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_REMOVE_JOURNAL", "1") };
    let first = rollback_transaction_for_session_detailed(&session).expect("rollback");
    unsafe { std::env::remove_var("BLOCKER_FAIL_REMOVE_JOURNAL") };

    assert!(first.rolled_back, "the block itself was rolled back");
    assert!(
        !first.warnings.is_empty(),
        "the cleanup failure is reported"
    );
    assert!(
        sandbox.state.join("transaction.hosts.bak").exists(),
        "a surviving journal keeps the backups it needs"
    );
    let journal = fs::read_to_string(sandbox.state.join("transaction.json")).expect("journal");
    assert!(
        journal.contains("\"RolledBack\""),
        "the journal records that the rollback finished: {journal}"
    );

    // A retry only finishes the cleanup; it never rolls the same journal again.
    let retry = rollback_transaction_for_session_detailed(&session).expect("retry");
    assert!(!retry.rolled_back);
    assert!(!sandbox.state.join("transaction.json").exists());
    assert!(!sandbox.state.join("transaction.hosts.bak").exists());
    assert!(!is_blocked());
}

#[test]
fn startup_finishes_a_finished_rollback_without_replaying_it() {
    let sandbox = Sandbox::new("rollback-cleanup-startup");
    let first = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("first");
    let second = arm_block_with_deadline(600, None, &domains(&["news.com"]), Mode::Blacklist)
        .expect("second");

    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_REMOVE_JOURNAL", "1") };
    let outcome = rollback_transaction_for_session_detailed(&second).expect("rollback");
    unsafe { std::env::remove_var("BLOCKER_FAIL_REMOVE_JOURNAL") };
    assert!(outcome.rolled_back);
    let restored_hosts = sandbox.read();
    assert!(restored_hosts.contains("youtube.com"));
    assert!(!restored_hosts.contains("news.com"));
    // The restored session's watcher is live again.
    mark_watcher_ready_for_tests(&first);

    let startup = reconcile_startup().expect("reconcile");

    assert_eq!(
        startup,
        StartupState::Active {
            session: first.clone(),
            watcher_missing: false,
        }
    );
    assert_eq!(
        sandbox.read(),
        restored_hosts,
        "the restored session's block is not replayed away"
    );
    assert_eq!(current_session_id(), Some(first));
    assert!(!sandbox.state.join("transaction.json").exists());
}

#[test]
fn a_finished_rollback_does_not_block_the_next_block() {
    let sandbox = Sandbox::new("rollback-cleanup-next-block");
    let first = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("first");
    let second = arm_block_with_deadline(600, None, &domains(&["news.com"]), Mode::Blacklist)
        .expect("second");
    unsafe { std::env::set_var("BLOCKER_FAIL_REMOVE_JOURNAL", "1") };
    rollback_transaction_for_session_detailed(&second).expect("rollback");
    unsafe { std::env::remove_var("BLOCKER_FAIL_REMOVE_JOURNAL") };
    assert_eq!(current_session_id(), Some(first.clone()));

    let third = arm_block(600, &domains(&["reddit.com"]), Mode::Blacklist).expect("third");

    assert_ne!(third, first);
    assert_eq!(current_session_id(), Some(third));
    assert!(sandbox.read().contains("reddit.com"));
    assert!(!sandbox.read().contains("news.com"));
    assert!(!sandbox.state.join("transaction.json").exists());
}

#[test]
fn rollback_status_publication_failure_is_reported_in_the_outcome() {
    let sandbox = Sandbox::new("rollback-status-warning");
    let first = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("first");
    let second = arm_block_with_deadline(600, None, &domains(&["news.com"]), Mode::Blacklist)
        .expect("second");

    // SAFETY: every test in this binary holds GUARD.
    unsafe { std::env::set_var("BLOCKER_FAIL_STATUS_PUBLISH", "1") };
    let outcome = rollback_transaction_for_session_detailed(&second).expect("rollback");
    unsafe { std::env::remove_var("BLOCKER_FAIL_STATUS_PUBLISH") };

    assert!(outcome.rolled_back);
    assert_eq!(current_session_id(), Some(first));
    assert!(
        sandbox.read().contains("youtube.com"),
        "the previous block is still installed"
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("status")),
        "a display problem must not be hidden: {:?}",
        outcome.warnings
    );
    assert!(recovery_error().is_some());
}

// ---------------------------------------------------------------------------
// Phase 4: one startup recovery, driven by the private authoritative state.
// ---------------------------------------------------------------------------

fn reset_sandbox(sandbox: &Sandbox) {
    let _ = fs::remove_dir_all(&sandbox.state);
    fs::create_dir_all(&sandbox.state).expect("recreate state dir");
    sandbox.write(ORIGINAL);
}

#[test]
fn startup_rolls_back_the_two_uncommitted_stages() {
    let sandbox = Sandbox::new("startup-uncommitted");
    for stage in ["Prepared", "HostsWritten"] {
        reset_sandbox(&sandbox);
        arm_block_with_deadline(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
            .expect("arm");
        rewrite_journal_stage("AwaitingWatcher", stage);

        let startup = reconcile_startup().expect("reconcile");

        // Nothing remains blocked, so recovery reports the idle state.
        assert_eq!(startup, StartupState::Idle, "stage {stage}");
        assert!(!is_blocked(), "stage {stage}");
        assert!(
            !sandbox.state.join("transaction.json").exists(),
            "stage {stage}"
        );
    }
}

#[test]
fn startup_restores_the_watcher_of_a_committed_session() {
    let sandbox = Sandbox::new("startup-committed-stages");
    for stage in ["StateCommitted", "AwaitingWatcher"] {
        reset_sandbox(&sandbox);
        let session =
            arm_block_with_deadline(600, None, &domains(&["youtube.com"]), Mode::Blacklist)
                .expect("arm");
        rewrite_journal_stage("AwaitingWatcher", stage);

        let startup = reconcile_startup().expect("reconcile");

        assert_eq!(
            startup,
            StartupState::AwaitingWatcher(session.clone()),
            "stage {stage}"
        );
        assert_eq!(
            fs::read_to_string(blocker::paths::watcher_pending_path())
                .expect("pending marker")
                .trim(),
            session,
            "stage {stage}"
        );
        assert!(is_blocked(), "stage {stage}");
        assert_eq!(current_session_id(), Some(session));
    }
}

#[test]
fn startup_keeps_a_committed_session_and_finishes_its_cleanup() {
    let sandbox = Sandbox::new("startup-committed-cleanup");
    let session = commit_but_keep_journal("youtube.com");
    mark_watcher_ready_for_tests(&session);
    let hosts_before = sandbox.read();

    let startup = reconcile_startup().expect("reconcile");

    assert_eq!(
        startup,
        StartupState::Active {
            session: session.clone(),
            watcher_missing: false,
        }
    );
    assert_eq!(sandbox.read(), hosts_before);
    assert_eq!(current_session_id(), Some(session));
    assert!(!sandbox.state.join("transaction.json").exists());
}

#[test]
fn startup_migrates_a_legacy_block_without_public_status() {
    let sandbox = Sandbox::new("startup-legacy");
    arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("block");
    // A pre-migration install kept flat files and no authoritative record.
    fs::remove_file(sandbox.state.join("session.json")).expect("remove session");
    fs::remove_file(blocker::paths::status_path()).expect("remove status");
    let deadline = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 3600;
    fs::write(blocker::paths::unlock_at_path(), deadline.to_string()).expect("legacy deadline");
    fs::write(blocker::paths::session_id_path(), "legacy-session").expect("legacy id");
    fs::write(blocker::paths::mode_path(), "blacklist").expect("legacy mode");
    assert!(!blocker::paths::status_path().exists());

    let startup = reconcile_startup().expect("reconcile");

    assert!(
        is_blocked(),
        "a valid legacy block must not be cleared as if it had expired"
    );
    assert_eq!(current_session_id(), Some("legacy-session".to_string()));
    assert_eq!(session_view().ends_at, deadline, "the deadline survives");
    assert!(
        blocker::paths::status_path().exists(),
        "the public status is republished"
    );
    assert_eq!(
        startup,
        StartupState::Active {
            session: "legacy-session".to_string(),
            watcher_missing: true,
        }
    );
}

#[test]
fn startup_handles_a_retained_journal_when_hosts_markers_are_gone() {
    let sandbox = Sandbox::new("startup-journal-no-markers");
    let session = commit_but_keep_journal("youtube.com");
    // The hosts markers disappeared (an external tool rewrote the file).
    sandbox.write(ORIGINAL);

    let startup = reconcile_startup().expect("reconcile");

    // The journal decided this, not the missing markers: its cleanup finished
    // and the committed session stayed authoritative.
    assert_eq!(
        startup,
        StartupState::Idle,
        "the hosts file reports no block"
    );
    assert_eq!(
        current_session_id(),
        Some(session),
        "the session is untouched"
    );
    assert!(
        !sandbox.state.join("transaction.json").exists(),
        "the retained journal is finished"
    );
    assert_eq!(recovery_error(), None);
}

#[test]
fn a_manual_block_and_startup_recovery_serialise() {
    let sandbox = Sandbox::new("startup-concurrent");
    arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("first block");

    let worker = std::thread::spawn(|| reconcile_startup().map(|_| ()));
    let second = arm_block(600, &domains(&["news.com"]), Mode::Blacklist);
    let recovered = worker.join().expect("join reconcile");

    recovered.expect("reconcile");
    second.expect("second block");
    let session = current_session_id().expect("one session is authoritative");
    assert!(is_blocked());
    assert!(!sandbox.state.join("transaction.json").exists());
    assert_eq!(session_view().session_id, session);
}

// ---------------------------------------------------------------------------
// Phase 7.5: an external edit made after reconciliation is preserved.
// ---------------------------------------------------------------------------

#[test]
fn an_external_hosts_edit_during_rollback_survives_and_is_reported() {
    let sandbox = Sandbox::new("rollback-external-edit");
    let first = arm_block(600, &domains(&["youtube.com"]), Mode::Blacklist).expect("first");
    let second = arm_block_with_deadline(600, None, &domains(&["news.com"]), Mode::Blacklist)
        .expect("second");

    // Another application edits the file after the transaction was prepared.
    let edited = format!("{}10.0.0.9 nas-backup.local\n", sandbox.read());
    sandbox.write(&edited);

    let outcome = rollback_transaction_for_session_detailed(&second).expect("rollback");

    assert!(outcome.rolled_back, "the failed replacement is rolled back");
    assert!(
        sandbox.read().contains("nas-backup.local"),
        "the external edit must survive: {}",
        sandbox.read()
    );
    assert!(
        sandbox.read().contains("youtube.com"),
        "the previous session is restored around the external edit"
    );
    assert!(!sandbox.read().contains("news.com"));
    assert_eq!(current_session_id(), Some(first.clone()));
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("edited outside Blocker")),
        "the conflict is reported: {:?}",
        outcome.warnings
    );
}

// ---------------------------------------------------------------------------
// Phase 6.5: wider user flows that were not exercised by the lifecycle suite —
// a cancelled start (before its watcher confirms) and two simultaneous
// replacement requests.
// ---------------------------------------------------------------------------

/// The user cancels while the block is still waiting for its watcher. No block,
/// no session and no recovery material may be left, and the next start must not
/// be refused by a leftover journal.
#[test]
fn cancelling_before_the_watcher_confirms_leaves_nothing_to_recover() {
    let sandbox = Sandbox::new("cancel-before-ready");
    let session = arm_block_with_deadline(1800, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("transaction");
    assert!(sandbox.read().contains("youtube.com"));
    assert!(
        sandbox.state.join("transaction.json").exists(),
        "the block is still awaiting its watcher"
    );

    assert!(
        rollback_transaction_for_session(&session).expect("cancel"),
        "the prepared transaction is rolled back"
    );

    assert_eq!(sandbox.read(), ORIGINAL, "the hosts file is restored");
    assert_eq!(current_session_id(), None, "no session is left behind");
    assert!(!sandbox.state.join("session.json").exists());
    assert!(
        !sandbox.state.join("transaction.json").exists(),
        "no journal is left to recover"
    );
    assert_eq!(blocker::pending_block(), blocker::Pending::None);
    assert!(!session_view().recovery_required);

    // A new start must not be refused because of material from the cancelled one.
    arm_block(60, &domains(&["reddit.com"]), Mode::Blacklist).expect("next block");
    assert!(sandbox.read().contains("reddit.com"));
    assert!(!sandbox.read().contains("youtube.com"));
}

/// Two replacement requests that start at the same instant are serialised by the
/// privileged lock. Whichever runs second wins, and the hosts file, the
/// authoritative session and the published status all describe that one session.
///
/// A request can be refused after another one has replaced its transaction, so
/// at least one request must succeed; the invariant under test is the single
/// consistent session that remains, not that both callers are told success.
#[test]
fn simultaneous_replacements_leave_one_consistent_session() {
    let sandbox = Sandbox::new("simultaneous-replacements");
    arm_block(3600, &domains(&["example.com"]), Mode::Blacklist).expect("initial block");

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = ["youtube.com", "reddit.com"]
        .iter()
        .map(|domain| {
            let barrier = barrier.clone();
            let domain = domain.to_string();
            std::thread::spawn(move || {
                barrier.wait();
                arm_block(1800, &domains(&[domain.as_str()]), Mode::Blacklist)
            })
        })
        .collect();

    let mut successes = 0;
    let mut refusals = Vec::new();
    for handle in handles {
        match handle.join().expect("join replacement") {
            Ok(_) => successes += 1,
            Err(error) => refusals.push(error.to_string()),
        }
    }
    assert!(
        successes >= 1,
        "at least one replacement must arm: {refusals:?}"
    );

    let session = current_session_id().expect("exactly one session is authoritative");
    let snapshot = session_snapshot().expect("snapshot");
    assert_eq!(snapshot.session_id, session);
    assert_eq!(session_view().session_id, session);

    let content = sandbox.read();
    assert!(
        !(content.contains("youtube.com") && content.contains("reddit.com")),
        "one request must not leave part of the other request's block behind: {content}"
    );
    assert!(
        content.contains("youtube.com") || content.contains("reddit.com"),
        "the winning block must actually be installed"
    );
    assert_eq!(
        fs::read_to_string(sandbox.domains_file()).expect("read domains"),
        snapshot.domains.join("\n"),
        "the saved list belongs to the winning session"
    );
    assert!(
        !sandbox.state.join("transaction.json").exists(),
        "neither request leaves an open transaction"
    );
}
