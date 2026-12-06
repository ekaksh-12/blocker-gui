use std::fs;
use std::io;
use std::path::PathBuf;

/// Create and validate the state directory.
///
/// The directory is root-owned and `0755`; only the elevated helper can write
/// into it. Two classes of file live here:
///
/// * authoritative state (`session.json`, transaction journals, readiness and
///   recovery backups) created `0600`, which only a privileged process may
///   read or write;
/// * a minimal public snapshot (`status.json`, `domains.txt`, the mode and the
///   passphrase configuration) created `0644`, which the unprivileged desktop
///   process needs in order to display the real session.
///
/// A directory that is not traversable would make all of that unreadable, and a
/// directory owned or writable by an ordinary user would let that user replace
/// the authoritative records, so both are rejected here.
pub fn ensure_state_dir() -> io::Result<()> {
    let dir = state_dir();

    // Never follow a symbolic link planted at the privileged state path.
    if let Ok(meta) = fs::symlink_metadata(&dir) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} is a symbolic link; refusing to use it for privileged state.",
                    dir.display()
                ),
            ));
        }
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} exists but is not a directory.", dir.display()),
            ));
        }
    }

    fs::create_dir_all(&dir)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        /// The only mode the state directory may have: root-owned, traversable
        /// by everyone, writable by root alone.
        const STATE_DIR_MODE: u32 = 0o755;
        let meta = fs::metadata(&dir)?;
        let mode = meta.permissions().mode() & 0o7777;

        // Only demand root ownership when this process actually is root; the
        // test sandbox runs unprivileged with an explicit override path.
        if unsafe { libc::geteuid() } == 0 && meta.uid() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is owned by uid {} instead of root; refusing to use it.",
                    dir.display(),
                    meta.uid()
                ),
            ));
        }
        if mode & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is writable by group or others ({mode:o}); refusing to use it.",
                    dir.display()
                ),
            ));
        }
        // The public snapshot (`status.json`, `domains.txt`, the mode and the
        // passphrase flags) is written 0644 so the unprivileged GUI can show the
        // live block. A `0700` directory defeats that: the desktop process
        // cannot traverse it and reports an unreadable session while a block is
        // running. The authoritative files inside stay 0600, so traversal
        // exposes nothing privileged; the directory is therefore normalised to
        // 0755 instead of being accepted as-is.
        if mode != STATE_DIR_MODE {
            fs::set_permissions(&dir, fs::Permissions::from_mode(STATE_DIR_MODE))?;
        }
        // Re-read: if the mode could not be applied (a restricted filesystem,
        // for example) the GUI would be locked out again, so fail loudly.
        let tightened = fs::metadata(&dir)?.permissions().mode() & 0o7777;
        if tightened != STATE_DIR_MODE {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is mode {tightened:o}; the GUI needs a traversable {STATE_DIR_MODE:o} directory to read the block status.",
                    dir.display()
                ),
            ));
        }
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

/// Non-critical warning about the focus page (for example a port-80 conflict).
/// Kept separate so it can never overwrite a hosts-restoration error.
pub fn focus_page_error_path() -> PathBuf {
    state_dir().join("focus_page_error")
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

/// Minimal, world-readable derivative of the authoritative session state.
///
/// It holds only what the GUI must display (session id, mode, domains, start and
/// end time) and never the recovery journals or backups. It is written by the
/// elevated helper after a durable state commit and must never be trusted for a
/// privileged decision: every reuse, replacement or disarm is re-decided from
/// `session.json` while the exclusive lock is held.
pub fn status_path() -> PathBuf {
    state_dir().join("status.json")
}

/// Session whose watcher still has to be (re)started after a crash.
pub fn watcher_pending_path() -> PathBuf {
    state_dir().join("watcher.pending")
}

/// Directory holding durable pre-repair hosts-file backups.
pub fn repair_backup_dir() -> PathBuf {
    state_dir().join("repair-backups")
}
