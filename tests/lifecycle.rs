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
    Mode, WatchOutcome, WatcherControl, apply, arm_block, arm_block_with_deadline, clean_block,
    current_session_id, disarm_block, existing_block_satisfies, finalize_transaction, is_blocked,
    latest_repair_backup, migrate_legacy_state, normalize_domain, repair_block,
    restore_repair_backup, rollback_transaction_for_session, session_snapshot, strip_block,
    wait_unlock_controlled,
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
        }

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

impl Drop for Sandbox {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("BLOCKER_HOSTS_PATH");
            std::env::remove_var("BLOCKER_STATE_DIR");
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn domains(list: &[&str]) -> Vec<String> {
    list.iter().map(|value| value.to_string()).collect()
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

#[test]
fn an_explicit_repair_backup_can_be_restored() {
    let sandbox = Sandbox::new("restore-backup");
    let damaged = format!(
        "127.0.0.1 localhost\n{}\n127.0.0.1 youtube.com\n",
        "# BLOCKER START"
    );
    sandbox.write(&damaged);
    repair_block().expect("repair");
    assert_ne!(sandbox.read(), damaged);

    let restored = restore_repair_backup(None).expect("restore latest backup");
    assert!(restored.exists());
    assert_eq!(sandbox.read(), damaged);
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
fn a_transaction_can_be_finalised_after_readiness() {
    let sandbox = Sandbox::new("finalize");
    let session = arm_block_with_deadline(3600, None, &domains(&["youtube.com"]), Mode::Blacklist)
        .expect("transaction");
    assert!(finalize_transaction(&session).expect("finalize"));
    assert_eq!(current_session_id().as_deref(), Some(session.as_str()));
    assert!(sandbox.read().contains("youtube.com"));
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
    let session = arm_block(1, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    assert!(is_blocked());

    let control = WatcherControl::new(Some(Duration::from_secs(30)));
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
    let old = arm_block(1, &domains(&["youtube.com"]), Mode::Blacklist).expect("first arm");
    arm_block(3600, &domains(&["reddit.com"]), Mode::Blacklist).expect("second arm");

    wait_unlock_controlled(Some(old), WatcherControl::new(Some(Duration::from_secs(5))));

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
