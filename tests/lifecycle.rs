//! End-to-end tests for the privileged block lifecycle.
//!
//! These tests are gated behind `debug_assertions` and the `test-overrides` feature.
//! They must NOT run in production or release builds, because they would modify
//! the real system hosts file and DNS cache.
//!
//! ```ignore
//! `cargo test --features test-overrides` (also requires `--test lifecycle`)
//! ```
//!
//! The hosts file and the state directory are redirected with
//! `BLOCKER_HOSTS_PATH` / `BLOCKER_STATE_DIR`, so the real system hosts file is
//! never touched. Every test holds `GUARD` because environment variables are
//! process-wide.
#![cfg(all(debug_assertions, feature = "test-overrides"))]

use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use blocker::lock::ExclusiveLock;
use blocker::{
    Mode, apply, arm_block, clean_block, disarm_block, is_blocked, normalize_domain,
    repair_block, strip_block, wait_unlock,
};

static GUARD: Mutex<()> = Mutex::new(());

const ORIGINAL: &str = "127.0.0.1 localhost\n::1 localhost\n10.0.0.5 nas.local\n";

struct Sandbox {
    root: PathBuf,
    hosts: PathBuf,
    _guard: MutexGuard<'static, ()>,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let guard = GUARD.lock().unwrap_or_else(|error| error.into_inner());
        let root = std::env::temp_dir().join(format!(
            "blocker-lifecycle-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create sandbox");
        let hosts = root.join("hosts");
        fs::write(&hosts, ORIGINAL).expect("write hosts");

        // SAFETY: every test in this binary holds GUARD, so no other thread in
        // this process reads or writes these variables concurrently.
        // The library respects these env vars only when built with debug_assertions
        // and the "test-overrides" feature.
        unsafe {
            std::env::set_var("BLOCKER_HOSTS_PATH", &hosts);
            std::env::set_var("BLOCKER_STATE_DIR", root.join("state"));
        }

        Self {
            root,
            hosts,
            _guard: guard,
        }
    }

    fn read(&self) -> String {
        fs::read_to_string(&self.hosts).expect("read hosts")
    }

    fn write(&self, content: &str) {
        fs::write(&self.hosts, content).expect("write hosts");
    }

    fn backup(&self) -> PathBuf {
        self.root.join("state").join("hosts.original")
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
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
    // Starting a second block must not copy the already-blocked file over the
    // pristine backup.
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
fn unreadable_hosts_file_is_an_error_not_an_empty_file() {
    let sandbox = Sandbox::new("unreadable");
    fs::remove_file(&sandbox.hosts).expect("remove hosts");
    assert!(apply(Mode::Blacklist, &domains(&["youtube.com"])).is_err());
    assert!(!sandbox.hosts.exists(), "nothing was created behind our back");
}

#[test]
fn damaged_markers_make_cleanup_fail_instead_of_lying() {
    let sandbox = Sandbox::new("damaged");
    let damaged = format!("127.0.0.1 localhost\n{}\n127.0.0.1 youtube.com\n", "# BLOCKER START");
    sandbox.write(&damaged);

    let error = clean_block().unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(sandbox.read(), damaged, "the hosts file was not rewritten");

    // strip_block itself refuses the same input.
    assert!(strip_block(&damaged).is_err());
}

#[test]
fn repair_removes_a_damaged_section_and_keeps_the_rest() {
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
}

#[test]
fn privileged_writes_are_serialised_by_the_lock() {
    let _sandbox = Sandbox::new("lock");
    let held = ExclusiveLock::acquire(std::time::Duration::from_millis(200)).expect("first lock");

    let second = ExclusiveLock::acquire(std::time::Duration::from_millis(150));
    let error = match second {
        Ok(_) => panic!("a second process must not get the lock"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);

    drop(held);
    ExclusiveLock::acquire(std::time::Duration::from_millis(200)).expect("lock is released on drop");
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
    // Damaged markers: apply() cannot compute a clean base, so arming must fail.
    sandbox.write(&format!("{}\n127.0.0.1 a.com\n", "# BLOCKER START"));

    assert!(arm_block(60, &domains(&["youtube.com"]), Mode::Blacklist).is_err());
    assert!(!sandbox.root.join("state").join("unlock_at").exists());
    assert!(!sandbox.root.join("state").join("session.json").exists());
}

#[test]
fn watcher_restores_the_hosts_file_when_the_deadline_passes() {
    let sandbox = Sandbox::new("watcher");
    let session = arm_block(1, &domains(&["youtube.com"]), Mode::Blacklist).expect("arm");
    assert!(is_blocked());

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        wait_unlock(Some(session));
        let _ = done_tx.send(());
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while is_blocked() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // Wait for the watcher thread to finish, but never hang the test suite.
    if done_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .is_ok()
    {
        let _ = handle.join();
    } else {
        eprintln!("WARNING: watcher thread did not finish within timeout");
    }

    assert!(!is_blocked(), "the watcher lifted the expired block");
    assert_eq!(sandbox.read(), ORIGINAL);
}

#[test]
fn a_stale_watcher_leaves_a_newer_session_alone() {
    let sandbox = Sandbox::new("stale-watcher");
    let old = arm_block(1, &domains(&["youtube.com"]), Mode::Blacklist).expect("first arm");
    // A newer block replaces the session ID before the old watcher fires.
    arm_block(3600, &domains(&["reddit.com"]), Mode::Blacklist).expect("second arm");

    wait_unlock(Some(old));

    assert!(is_blocked(), "the stale watcher must not disarm the newer block");
    assert!(sandbox.read().contains("reddit.com"));
}
