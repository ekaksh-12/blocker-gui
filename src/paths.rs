use std::path::PathBuf;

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
