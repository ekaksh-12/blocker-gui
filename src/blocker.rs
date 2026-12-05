use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::hosts::{Mode, apply, clean_block};
use crate::lock::ExclusiveLock;
use crate::paths;

/// Default keystrokes needed to lift a block early, shared by the CLI and the GUI.
pub const PASSPHRASE_LEN: u16 = 10000;
/// Bounds for a custom passphrase length.
pub const PASSPHRASE_LEN_MIN: u16 = 1;
pub const PASSPHRASE_LEN_MAX: u16 = 50_000;

/// How long a privileged operation waits for another process to finish.
pub(crate) const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the watcher waits before retrying a failed restore.
const RECOVERY_RETRY: Duration = Duration::from_secs(15);
/// Normal polling interval of the unlock watcher.
const WATCH_INTERVAL: Duration = Duration::from_secs(5);

/// Versioned session state record for atomic transactional updates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SessionState {
    version: u32,
    session_id: String,
    unlock_at: u64,
    mode: Mode,
    domains: Vec<String>,
    armed_at: u64,
}

impl SessionState {
    const CURRENT_VERSION: u32 = 1;

    fn new(session_id: String, unlock_at: u64, mode: Mode, domains: Vec<String>) -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            session_id,
            unlock_at,
            mode,
            domains,
            armed_at: now_secs(),
        }
    }

    fn path() -> PathBuf {
        paths::state_dir().join("session.json")
    }

    fn temp_path() -> PathBuf {
        paths::state_dir().join("session.json.tmp")
    }

    fn backup_path() -> PathBuf {
        paths::state_dir().join("session.json.bak")
    }

    /// Atomically write session state to disk.
    fn write_atomic(&self) -> io::Result<()> {
        fs::create_dir_all(paths::state_dir())?;
        let content = serde_json::to_vec(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let tmp = Self::temp_path();
        {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)?;
            file.write_all(&content)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, Self::path())?;
        // Sync directory to make rename durable
        if let Ok(dir) = fs::File::open(paths::state_dir()) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Read session state, returning None if missing or corrupted.
    fn read() -> Option<Self> {
        let content = fs::read_to_string(Self::path()).ok()?;
        serde_json::from_str(&content).ok()
    }

    /// Read session state, returning an error if corrupted (not just missing).
    fn read_or_error() -> io::Result<Option<Self>> {
        let path = Self::path();
        if !path.exists() {
            return Ok(None);
        }
        let content = fs::read_to_string(&path)?;
        serde_json::from_str(&content)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("corrupted session state: {e}")))
    }

    /// Atomically remove session state.
    pub(crate) fn remove_atomic() -> io::Result<()> {
        let path = Self::path();
        let _ = fs::remove_file(&path);
        let tmp = Self::temp_path();
        let _ = fs::remove_file(&tmp);
        let bak = Self::backup_path();
        let _ = fs::remove_file(&bak);
        Ok(())
    }

    /// Create a backup of current session state before replacement.
    fn backup_current() -> io::Result<()> {
        let path = Self::path();
        let bak = Self::backup_path();
        if path.exists() {
            fs::copy(&path, &bak)?;
        }
        Ok(())
    }

    /// Restore session state from backup.
    fn restore_backup() -> io::Result<()> {
        let path = Self::path();
        let bak = Self::backup_path();
        if bak.exists() {
            fs::rename(&bak, &path)?;
        }
        Ok(())
    }

    /// Remove backup file.
    fn clear_backup() -> io::Result<()> {
        let _ = fs::remove_file(Self::backup_path());
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Unit {
    Min,
    Hour,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read the armed unlock timestamp from the session state, if any.
pub fn armed_until() -> Option<u64> {
    SessionState::read().map(|s| s.unlock_at)
}

/// Seconds left until the block lifts. `None` when nothing is armed.
pub fn remaining_seconds() -> Option<u64> {
    armed_until().map(|at| at.saturating_sub(now_secs()))
}

/// State of a block found on disk at startup, before anything has reconciled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pending {
    /// Nothing blocked in the hosts file.
    None,
    /// Hosts blocked and the deadline is still in the future.
    Active,
    /// Hosts blocked but the deadline is gone or already passed, so nothing
    /// would lift it any more (the watcher died with a reboot or a crash).
    Expired,
}

/// A reboot keeps `/etc/hosts` and the deadline but kills the watcher, so the
/// app reconciles this on launch.
pub fn pending_block() -> Pending {
    let blocked = crate::hosts::is_blocked();
    let remaining = remaining_seconds();

    // If we have a valid session state with a future deadline, it's Active
    if let Some(state) = SessionState::read() {
        if state.unlock_at > now_secs() && blocked {
            return Pending::Active;
        }
    }

    classify(blocked, remaining)
}

fn classify(blocked: bool, remaining: Option<u64>) -> Pending {
    if !blocked {
        return Pending::None;
    }
    match remaining {
        Some(left) if left > 0 => Pending::Active,
        _ => Pending::Expired,
    }
}

/// Persisted mode, so the CLI follows whatever the desktop app last used.
pub fn save_mode(mode: Mode) -> io::Result<()> {
    fs::create_dir_all(paths::state_dir())?;
    fs::write(paths::mode_path(), mode.as_str())
}

pub fn load_mode() -> Mode {
    // If there's an active session, use its mode (authoritative)
    if let Some(state) = SessionState::read() {
        if state.unlock_at > now_secs() {
            return state.mode;
        }
    }
    // Fall back to persisted mode file
    fs::read_to_string(paths::mode_path())
        .ok()
        .and_then(|raw| Mode::parse(&raw))
        .unwrap_or(Mode::Blacklist)
}

/// Remember whether an early stop needs the keystroke passphrase.
pub fn save_passphrase_required(required: bool) -> io::Result<()> {
    // Prevent passphrase changes while a block is active so an armed session
    // cannot be weakened mid-block.
    if remaining_seconds().map(|left| left > 0).unwrap_or(false) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Passphrase settings cannot be changed while a block is active.",
        ));
    }
    fs::create_dir_all(paths::state_dir())?;
    fs::write(paths::passphrase_path(), if required { "1" } else { "0" })
}

pub fn passphrase_required() -> bool {
    fs::read_to_string(paths::passphrase_path())
        .map(|raw| raw.trim() == "1")
        .unwrap_or(false)
}

/// Remember how many keystrokes the passphrase needs.
pub fn save_passphrase_len(len: u16) -> io::Result<()> {
    // Prevent passphrase changes while a block is active.
    if remaining_seconds().map(|left| left > 0).unwrap_or(false) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Passphrase length cannot be changed while a block is active.",
        ));
    }
    fs::create_dir_all(paths::state_dir())?;
    let len = len.clamp(PASSPHRASE_LEN_MIN, PASSPHRASE_LEN_MAX);
    fs::write(paths::passphrase_len_path(), len.to_string())
}

/// Configured passphrase length, falling back to the default when unset.
pub fn passphrase_len() -> u16 {
    fs::read_to_string(paths::passphrase_len_path())
        .ok()
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .map(|len| len.clamp(PASSPHRASE_LEN_MIN, PASSPHRASE_LEN_MAX))
        .unwrap_or(PASSPHRASE_LEN)
}

/// Refuse an early exit that has not collected the whole passphrase. Used by the
/// desktop app both before elevating and again inside the elevated helper, so the
/// GUI cannot skip the check. Once the deadline has passed (or is missing after a
/// reboot) nothing is being cut short, so cleaning up is always allowed.
pub fn check_passphrase(typed: u64) -> Result<(), String> {
    let armed = remaining_seconds().map(|left| left > 0).unwrap_or(false);
    let needed = passphrase_len();
    if needs_more_keystrokes(armed, passphrase_required(), needed, typed) {
        return Err(format!(
            "Type the whole passphrase first: {} keystrokes ({} typed).",
            needed, typed
        ));
    }
    Ok(())
}

fn needs_more_keystrokes(armed: bool, required: bool, needed: u16, typed: u64) -> bool {
    armed && required && typed < u64::from(needed)
}

/// Arm a block for `seconds`, writing the domain list, hosts section and the
/// unlock timestamp. Must run with elevated rights. Returns the session ID the
/// watcher must be started with.
///
/// This function implements transactional session management:
/// - If an existing session exists, it is backed up before replacement
/// - The new session is only committed after the hosts file is successfully written
/// - On failure, the previous session is restored from backup
/// - Session state is stored atomically in a single versioned JSON file
pub fn arm_block(seconds: u64, domains: &[String], mode: Mode) -> io::Result<String> {
    arm_block_with_deadline(seconds, None, domains, mode)
}

/// Arm a block with an optional absolute deadline (unix timestamp).
/// If `absolute_deadline` is provided, the block ends at that exact wall-clock time,
/// regardless of when the block actually starts (e.g., admin prompt delays).
/// This is essential for scheduling: a delayed prompt must not extend the block
/// beyond its intended schedule window.
///
/// The effective duration is `max(seconds, absolute_deadline - now)`.
/// If `absolute_deadline` is in the past, the block is not started.
pub fn arm_block_with_deadline(
    seconds: u64,
    absolute_deadline: Option<u64>,
    domains: &[String],
    mode: Mode,
) -> io::Result<String> {
    if domains.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to start a block with an empty domain list.",
        ));
    }

    let now = now_secs();

    // Calculate unlock_at: if absolute_deadline is provided, use it; otherwise use relative seconds
    let unlock_at = if let Some(deadline) = absolute_deadline {
        if deadline <= now {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Absolute deadline is in the past.",
            ));
        }
        // Ensure the deadline doesn't exceed the maximum allowed duration from now
        const MAX_BLOCK_SECONDS: u64 = 365 * 24 * 3600;
        if deadline > now + MAX_BLOCK_SECONDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Absolute deadline exceeds maximum allowed duration (1 year).",
            ));
        }
        deadline
    } else {
        // Validate seconds bounds to prevent overflow
        let unlock_at = now.checked_add(seconds).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Block duration exceeds maximum allowed time.")
        })?;
        // Enforce a reasonable upper bound (1 year)
        const MAX_BLOCK_SECONDS: u64 = 365 * 24 * 3600;
        if seconds > MAX_BLOCK_SECONDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Block duration exceeds maximum allowed (1 year).",
            ));
        }
        unlock_at
    };

    // One process at a time may change the hosts file or the session state.
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;

    // Backup current session state before attempting replacement
    SessionState::backup_current()?;

    let session_id = new_session_id();
    let new_state = SessionState::new(session_id.clone(), unlock_at, mode, domains.to_vec());

    // Apply the hosts file changes FIRST - if this fails, we haven't committed the new session
    if let Err(error) = apply(mode, domains) {
        // Hosts write failed - restore previous session from backup.
        let backup_restored = SessionState::restore_backup();
        // If backup restore failed, record it for diagnostics.
        // The hosts file may be in a partially modified state; the caller
        // should investigate and run `blocker repair` if needed.
        if backup_restored.is_err() {
            record_recovery_error(&format!(
                "Block hosts write failed and previous session restore failed: {}.",
                backup_restored.unwrap_err()
            ));
        }
        return Err(error);
    }

    // Hosts file written successfully - now atomically commit the new session state
    if let Err(error) = new_state.write_atomic() {
        // Session state write failed - best-effort restore hosts file and previous session.
        // We attempt both restorations independently: even if one fails, we try the other.
        let hosts_was_cleaned = clean_block();
        let session_was_restored = SessionState::restore_backup();
        // Record any restoration failures for diagnostics, but do not suppress the
        // original write_atomic error.
        if hosts_was_cleaned.is_err() {
            record_recovery_error(&format!(
                "Block hosts write succeeded but restore failed: {}.",
                hosts_was_cleaned.unwrap_err()
            ));
        }
        if session_was_restored.is_err() {
            record_recovery_error(&format!(
                "Block session state write failed and session backup restore failed: {}.",
                session_was_restored.unwrap_err()
            ));
        }
        return Err(error);
    }

    // Success - clear backup and recovery error
    let _ = SessionState::clear_backup();
    clear_recovery_error();
    Ok(session_id)
}

fn new_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}-{}", nanos, std::process::id(), now_secs())
}

/// Lift the block while the caller already holds the exclusive lock.
fn disarm_locked() -> io::Result<()> {
    clean_block()?;
    SessionState::remove_atomic()?;
    clear_recovery_error();
    Ok(())
}

/// Lift the block: restore hosts and forget the timestamp and session.
pub fn disarm_block() -> io::Result<()> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    disarm_locked()
}

/// Rollback the block ONLY if the current session matches the expected session ID.
/// This prevents a stale watcher or failed replacement from disarming a newer session.
/// The session comparison and rollback execute under the same exclusive lock.
fn rollback_if_session_matches_inner(expected_session_id: &str) -> io::Result<bool> {
    // Read current session state (lock already held by caller)
    let current = SessionState::read_or_error()?;

    match current {
        Some(state) if state.session_id == expected_session_id => {
            // Session matches - safe to disarm
            clean_block()?;
            SessionState::remove_atomic()?;
            clear_recovery_error();
            Ok(true)
        }
        Some(_) => {
            // Different session - do NOT disarm, leave it alone
            Ok(false)
        }
        None => {
            // No session - nothing to rollback
            Ok(false)
        }
    }
}

/// Rollback the block ONLY if the current session matches the expected session ID.
/// This prevents a stale watcher or failed replacement from disarming a newer session.
/// The session comparison and rollback execute under the same exclusive lock.
pub fn rollback_if_session_matches(expected_session_id: &str) -> io::Result<bool> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    rollback_if_session_matches_inner(expected_session_id)
}

/// Check if an existing active block satisfies the requested configuration.
/// Returns the remaining seconds if the existing block can be reused, None otherwise.
///
/// This prevents starting a new block when an existing one already covers the request.
/// The comparison is strict: domains (canonicalized), mode, and deadline must satisfy the request.
pub fn existing_block_satisfies(requested_seconds: u64, requested_domains: &[String], requested_mode: Mode) -> Option<u64> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT).ok()?;

    let state = SessionState::read()?;
    let now = now_secs();

    // Check if session is still active
    if state.unlock_at <= now {
        return None;
    }

    // Check mode matches
    if state.mode != requested_mode {
        return None;
    }

    // Check domains match (canonicalized comparison)
    let mut current_domains = state.domains.clone();
    current_domains.sort();
    current_domains.dedup();

    let mut requested = requested_domains.to_vec();
    requested.sort();
    requested.dedup();

    if current_domains != requested {
        return None;
    }

    // Check if remaining time satisfies the request
    let remaining = state.unlock_at.saturating_sub(now);
    if remaining >= requested_seconds {
        Some(remaining)
    } else {
        None
    }
}

/// Get the current session ID if a block is active.
pub fn current_session_id() -> Option<String> {
    SessionState::read().map(|s| s.session_id)
}

/// Get the current session's armed_at timestamp.
pub fn session_armed_at() -> Option<u64> {
    SessionState::read().map(|s| s.armed_at)
}

/// Get the current session's mode.
pub fn session_mode() -> Option<Mode> {
    SessionState::read().map(|s| s.mode)
}

/// Get the current session's domains.
pub fn session_domains() -> Option<Vec<String>> {
    SessionState::read().map(|s| s.domains)
}

/// Last restore failure the watcher hit, if it has not recovered yet.
pub fn recovery_error() -> Option<String> {
    fs::read_to_string(paths::recovery_error_path())
        .ok()
        .map(|raw| raw.trim().to_string())
        .filter(|message| !message.is_empty())
}

fn record_recovery_error(message: &str) {
    let _ = fs::create_dir_all(paths::state_dir());
    let _ = fs::write(paths::recovery_error_path(), message);
}

pub(crate) fn clear_recovery_error() {
    let _ = fs::remove_file(paths::recovery_error_path());
}

/// Emergency stop for when the app misbehaves: restore the hosts file first (so
/// nothing stays blocked even if the kill below misfires), then stop the desktop
/// app. The watcher sees the missing deadline and exits by itself, which also
/// closes its focus-page servers. No passphrase: this is the way out.
pub fn kill_all() {
    match disarm_block() {
        Ok(()) => println!("Hosts file restored and the block lifted."),
        Err(error) => {
            eprintln!("Could not restore the hosts file: {}", error);
            eprintln!(
                "Run this with elevated rights (sudo on Linux/macOS, an administrator prompt on Windows)."
            );
            std::process::exit(1);
        }
    }

    // Say it before stopping anything: when this very process is the desktop
    // binary, the kill below may take it down too.
    println!("Blocker is stopped. Nothing is being blocked.");
    let _ = io::stdout().flush();
    let _ = stop_desktop_app();
}

/// Kill the GUI by exact process name — never by pattern, so unrelated processes
/// are left alone. Returns true when something was actually stopped.
#[cfg(unix)]
fn stop_desktop_app() -> bool {
    let me = std::process::id().to_string();
    let mut hit = false;
    for name in ["blocker-desktop", "Blocker"] {
        let Ok(output) = Command::new("pgrep").args(["-x", name]).output() else {
            continue;
        };
        for pid in String::from_utf8_lossy(&output.stdout).split_whitespace() {
            if pid == me {
                continue;
            }
            if matches!(Command::new("kill").arg(pid).status(), Ok(status) if status.success()) {
                hit = true;
            }
        }
    }
    hit
}

#[cfg(windows)]
fn stop_desktop_app() -> bool {
    let mut hit = false;
    for image in ["Blocker.exe", "blocker-desktop.exe"] {
        let status = Command::new("taskkill")
            .args(["/IM", image, "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if matches!(status, Ok(status) if status.success()) {
            hit = true;
        }
    }
    hit
}

#[cfg(not(any(unix, windows)))]
fn stop_desktop_app() -> bool {
    false
}

/// Spawn a process that outlives the caller, so the auto-unlock watcher keeps
/// running after the terminal or GUI exits.
pub fn spawn_detached(exe: &Path, args: &[&str]) -> io::Result<()> {
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    command.spawn().map(|_| ())
}

/// Path of the currently running executable, used to re-launch ourselves as the
/// elevation helper and as the unlock watcher.
pub fn current_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("blocker"))
}

/// Start the detached watcher, telling it exactly which session it belongs to.
pub fn spawn_watcher(session_id: &str) -> io::Result<()> {
    spawn_detached(&current_exe(), &["wait-unlock", session_id])
}

/// CLI entry point: block for a duration and start the detached watcher.
pub fn set_block(amount: u64, unit: Unit, mode: Mode) {
    let seconds = match unit {
        Unit::Min => amount * 60,
        Unit::Hour => amount * 3600,
    };

    let session = match arm_block(seconds, &crate::hosts::load_domains(), mode) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("Could not start the block: {}", error);
            eprintln!("Try running this command with elevated rights (sudo on Linux/macOS).");
            std::process::exit(1);
        }
    };

    if let Err(error) = spawn_watcher(&session) {
        eprintln!(
            "warning: could not start the auto-unlock watcher: {}",
            error
        );
        // Watcher creation failed - try to preserve the session rather than unconditionally clearing it.
        // rollback_if_session_matches will only disarm if the current session still matches.
        if let Err(rollback) = rollback_if_session_matches(&session) {
            eprintln!("Could not preserve session during watcher failure: {rollback}");
        }
        std::process::exit(1);
    }

    let label = match unit {
        Unit::Min => "minute(s)",
        Unit::Hour => "hour(s)",
    };
    println!(
        "Blocked for {} {}. You can safely close this terminal.",
        amount, label
    );
}

/// Background watcher that lifts the block at the wall-clock unlock time.
///
/// The session ID is passed in by whoever armed the block. The session check
/// and the restore both happen under the exclusive lock, so a delayed watcher
/// can never adopt a newer session or race a manual unblock.
pub fn wait_unlock(expected_session: Option<String>) {
    let my_session = expected_session
        .or_else(|| SessionState::read().map(|s| s.session_id))
        .unwrap_or_default();

    let mut servers_started = false;

    loop {
        let mut finished = false;
        let mut retrying = false;

        match ExclusiveLock::acquire(LOCK_TIMEOUT) {
            Err(error) => {
                record_recovery_error(&format!("Could not lock the Blocker state: {error}"));
                retrying = true;
            }
            Ok(_guard) => {
                // Read current session from atomic state file
                let current_session = SessionState::read().map(|s| s.session_id).unwrap_or_default();

                if !my_session.is_empty() && current_session != my_session {
                    // A newer session owns the block now; leave it alone.
                    finished = true;
                } else {
                    match armed_until() {
                        None => finished = true,
                        Some(at) if now_secs() >= at => {
                            // Use session-specific rollback to ensure we only disarm our session.
                            // The lock is already held by this function, so use the inner
                            // version that does not attempt to reacquire the same lock,
                            // avoiding a self-deadlock.
                            match rollback_if_session_matches_inner(&my_session) {
                                Ok(true) => finished = true,
                                Ok(false) => {
                                    // Session changed - a newer session took over
                                    finished = true;
                                }
                                Err(error) => {
                                    // Persist the failure and keep trying: giving up
                                    // would leave the hosts file blocked forever.
                                    record_recovery_error(&format!(
                                        "The block could not be lifted: {error}"
                                    ));
                                    retrying = true;
                                }
                            }
                        }
                        Some(_) => {}
                    }
                }
            }
        }

        if finished {
            break;
        }

        if !servers_started {
            crate::server::ensure_certs();
            crate::server::start_block_servers();
            servers_started = true;
        }

        std::thread::sleep(if retrying { RECOVERY_RETRY } else { WATCH_INTERVAL });
    }
}

/// Human readable status, printed by `blocker status`.
pub fn show_status() {
    if let Some(message) = recovery_error() {
        println!("Recovery problem: {}", message);
    }
    match remaining_seconds() {
        None => println!("No active block."),
        Some(0) => println!("Block timer has expired (unlocking shortly)."),
        Some(remaining) => {
            let hours = remaining / 3600;
            let mins = (remaining % 3600) / 60;
            let secs = remaining % 60;
            if hours > 0 {
                println!("Time remaining: {}h {}m {}s", hours, mins, secs);
            } else if mins > 0 {
                println!("Time remaining: {}m {}s", mins, secs);
            } else {
                println!("Time remaining: {}s", secs);
            }
            // Show session info if available
            if let Some(state) = SessionState::read() {
                println!("Session: {}", state.session_id);
                println!("Mode: {}", state.mode.as_str());
                println!("Domains: {}", state.domains.len());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_state_covers_reboot_leftovers() {
        assert_eq!(classify(false, Some(300)), Pending::None);
        assert_eq!(classify(true, Some(300)), Pending::Active);
        assert_eq!(classify(true, Some(0)), Pending::Expired);
        assert_eq!(classify(true, None), Pending::Expired);
    }

    #[test]
    fn passphrase_only_guards_an_armed_block() {
        assert!(needs_more_keystrokes(true, true, 100, 99));
        assert!(!needs_more_keystrokes(true, true, 100, 100));
        assert!(!needs_more_keystrokes(true, false, 100, 0));
        // A leftover block from before a reboot is cleaned up without typing.
        assert!(!needs_more_keystrokes(false, true, 100, 0));
    }
}

/// Interactive emergency unblock: type the passphrase, then lift the block.
pub fn set_unblock() {
    use crossterm::event::{Event, KeyCode, read};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

    if !io::stdin().is_terminal() {
        println!("This command needs an interactive terminal.");
        return;
    }

    let needed = passphrase_len();
    println!("Type {} keystrokes to unblock...", needed);
    if enable_raw_mode().is_err() {
        eprintln!("Could not enter raw terminal mode.");
        return;
    }

    let mut count = 0u16;
    loop {
        if let Ok(Event::Key(event)) = read() {
            // Only count genuine key presses, not OS key-repeat events.
            if event.kind != crossterm::event::KeyEventKind::Press {
                continue;
            }
            match event.code {
                KeyCode::Enter => {}
                KeyCode::Char(_) => {
                    count += 1;
                    print!("\rProgress: {}/{}", count, needed);
                    let _ = io::stdout().flush();
                }
                _ => {}
            }
        }

        if count >= needed {
            let _ = disable_raw_mode();
            println!("\r\nUnblocked");
            if let Err(error) = disarm_block() {
                eprintln!("Could not unblock: {} (are you root?)", error);
            }
            break;
        }
    }
}
