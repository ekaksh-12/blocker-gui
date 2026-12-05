use std::fs;
use std::io;
use std::path::PathBuf;

/// Create the state directory with permissions that let the unprivileged GUI
/// read non-secret metadata while only the elevated helper can write it.
///
/// Privileged files themselves are still created `0600`; the metadata the GUI
/// needs (`session.json`, `domains.txt`, mode and passphrase settings) is
/// created `0644`. A directory that is not traversable would make all of that
/// unreadable, so ensure it is `0755` on Unix.
pub fn ensure_state_dir() -> io::Result<()> {
    fs::create_dir_all(state_dir())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(state_dir(), fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Test and packaging hook: an explicit hosts file (and state directory) can be
/// supplied so the privileged lifecycle can be exercised without touching the
/// real system hosts file.
///
/// This is ONLY available in debug builds and when the "test-overrides" feature
/// is explicitly enabled. Production builds ignore these environment variables
/// entirely to prevent path traversal attacks in privileged operations.
fn override_path(key: &str) -> Option<PathBuf> {
    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    {
        std::env::var_os(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(all(debug_assertions, feature = "test-overrides")))]
    {
        let _ = key; // Suppress unused warning
        None
    }
}

/// Location of the system hosts file for the current platform.
#[cfg(windows)]
pub fn hosts_path() -> PathBuf {
    if let Some(path) = override_path("BLOCKER_HOSTS_PATH") {
        return path;
    }
    let windir = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    windir.join(r"System32\drivers\etc\hosts")
}

#[cfg(not(windows))]
pub fn hosts_path() -> PathBuf {
    if let Some(path) = override_path("BLOCKER_HOSTS_PATH") {
        return path;
    }
    PathBuf::from("/etc/hosts")
}

/// Directory holding the domain list, unlock timestamp and session state.
/// Requires elevated rights to write, which is why every mutation happens
/// inside the elevated helper process.
#[cfg(windows)]
pub fn state_dir() -> PathBuf {
    if let Some(path) = override_path("BLOCKER_STATE_DIR") {
        return path;
    }
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("Blocker")
}

#[cfg(not(windows))]
pub fn state_dir() -> PathBuf {
    if let Some(path) = override_path("BLOCKER_STATE_DIR") {
        return path;
    }
    PathBuf::from("/etc/blocker")
}

pub fn domains_path() -> PathBuf {
    state_dir().join("domains.txt")
}

pub fn unlock_at_path() -> PathBuf {
    state_dir().join("unlock_at")
}

/// Unique identifier for the currently armed session. Used to prevent an older
/// watcher from disarming a newer block.
pub fn session_id_path() -> PathBuf {
    state_dir().join("session_id")
}

/// One process-wide exclusive lock covering every privileged mutation.
pub fn lock_path() -> PathBuf {
    state_dir().join("session.lock")
}

/// The hosts file exactly as it was before this session started, so a failed
/// restore can always be recovered by hand.
pub fn hosts_backup_path() -> PathBuf {
    state_dir().join("hosts.original")
}

/// Last error the unlock watcher hit while trying to restore the hosts file.
pub fn recovery_error_path() -> PathBuf {
    state_dir().join("recovery_error")
}

pub fn mode_path() -> PathBuf {
    state_dir().join("mode")
}

/// "1" when stopping a block early needs the keystroke passphrase.
pub fn passphrase_path() -> PathBuf {
    state_dir().join("require_passphrase")
}

/// How many keystrokes that passphrase needs.
pub fn passphrase_len_path() -> PathBuf {
    state_dir().join("passphrase_len")
}

/// Durable, in-progress privileged transaction journal. It is only removed
/// after the operation (including watcher readiness) has committed.
pub fn transaction_path() -> PathBuf {
    state_dir().join("transaction.json")
}

/// Exact pre-transaction contents of the hosts file, kept beside the journal so
/// a failed replacement can restore the previous session byte-for-byte.
pub fn transaction_hosts_path() -> PathBuf {
    state_dir().join("transaction.hosts.bak")
}

/// Pre-transaction domain preferences, restored if the operation fails.
pub fn transaction_domains_path() -> PathBuf {
    state_dir().join("transaction.domains.bak")
}

/// Proof that a watcher process started and reached its polling loop for the
/// named session. A successful process spawn alone is not enough to commit.
pub fn watcher_ready_path() -> PathBuf {
    state_dir().join("watcher.ready")
}

/// Session whose watcher still has to be (re)started after a crash.
pub fn watcher_pending_path() -> PathBuf {
    state_dir().join("watcher.pending")
}

/// Directory holding durable pre-repair hosts-file backups.
pub fn repair_backup_dir() -> PathBuf {
    state_dir().join("repair-backups")
}
