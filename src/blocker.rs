use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::hosts::{Mode, apply, canonicalize_domains, clean_block};
use crate::lock::ExclusiveLock;
use crate::paths;
use crate::watcher::{
    ProcessInstance, ProcessWatcherLauncher, READY_TIMEOUT, RecoveryOutcome, RollbackFailure,
    RolledBack, RolledBackState, WatcherLauncher, process_instance,
};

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
/// Upper bound on a single block (one year).
const MAX_BLOCK_SECONDS: u64 = 365 * 24 * 3600;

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

    fn backup_path() -> PathBuf {
        paths::state_dir().join("session.json.bak")
    }

    /// Atomically write session state to disk with private permissions.
    fn write_atomic(&self) -> io::Result<()> {
        let content =
            serde_json::to_vec(self).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        crate::hosts::write_private_file(&Self::path(), &content)
    }

    /// Classify the on-disk session state.
    fn classify() -> SessionRead {
        let raw = match fs::read_to_string(Self::path()) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return SessionRead::Missing,
            Err(error) => return SessionRead::Unreadable(error.to_string()),
        };
        let state: SessionState = match serde_json::from_str(&raw) {
            Ok(state) => state,
            Err(error) => return SessionRead::Corrupted(error.to_string()),
        };
        if state.version > Self::CURRENT_VERSION {
            return SessionRead::UnsupportedVersion(state.version);
        }
        if state.version == 0 || state.unlock_at == 0 || state.session_id.is_empty() {
            return SessionRead::Corrupted("missing required fields".to_string());
        }
        if state.unlock_at > now_secs() {
            SessionRead::Active(state)
        } else {
            SessionRead::Expired(state)
        }
    }

    /// Lenient read kept for callers that only want a best-effort value.
    fn read() -> Option<Self> {
        match Self::classify() {
            SessionRead::Active(state) | SessionRead::Expired(state) => Some(state),
            _ => None,
        }
    }

    /// Strict read for privileged recovery decisions: corruption is an error,
    /// never silently treated as "no session".
    fn read_strict() -> io::Result<Option<Self>> {
        match Self::classify() {
            SessionRead::Missing => Ok(None),
            SessionRead::Active(state) | SessionRead::Expired(state) => Ok(Some(state)),
            SessionRead::Corrupted(reason) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupted session state: {reason}"),
            )),
            SessionRead::UnsupportedVersion(version) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported session state version: {version}"),
            )),
            SessionRead::Unreadable(reason) => Err(io::Error::other(format!(
                "unreadable session state: {reason}"
            ))),
        }
    }

    fn id(&self) -> &str {
        &self.session_id
    }

    /// Remove the authoritative session state.
    ///
    /// A deletion failure is reported, never swallowed: a restoration that
    /// claims success while the deadline file survives would leave an
    /// unmanaged block behind after the next reconciliation.
    pub(crate) fn remove_atomic() -> io::Result<()> {
        #[cfg(all(debug_assertions, feature = "test-overrides"))]
        if std::env::var_os("BLOCKER_FAIL_SESSION_REMOVE").is_some() {
            return Err(io::Error::other("injected session-state removal failure"));
        }
        for path in [Self::path(), Self::backup_path()] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!("could not remove {}: {error}", path.display()),
                    ));
                }
            }
        }
        sync_state_dir();
        Ok(())
    }
}

/// Classification of the on-disk session state.
#[derive(Debug, Clone)]
pub(crate) enum SessionRead {
    Missing,
    Active(SessionState),
    Expired(SessionState),
    Corrupted(String),
    UnsupportedVersion(u32),
    Unreadable(String),
}

// ---------------------------------------------------------------------------
// Public status snapshot
// ---------------------------------------------------------------------------

/// Read-only derivative of the authoritative session state that the ordinary
/// desktop process is allowed to read.
///
/// `session.json` is deliberately `0600` and root-owned: writing it, and every
/// decision based on it, happens only inside the elevated helper while the
/// exclusive lock is held. The GUI still needs to *display* the block, so this
/// record is published `0644` after a durable commit. It is never trusted for a
/// privileged decision — reuse, replacement and disarming are all re-decided
/// from `session.json` under the lock.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicStatus {
    version: u32,
    session_id: String,
    mode: Mode,
    domains: Vec<String>,
    armed_at: u64,
    ends_at: u64,
    /// A transaction is committed but its watcher has not confirmed readiness.
    pending: bool,
    /// The watcher for this session proved it reached its recovery loop.
    watcher_ready: bool,
    /// A crash left work for the privileged recovery path.
    recovery_required: bool,
}

impl PublicStatus {
    const CURRENT_VERSION: u32 = 1;

    fn from_state(
        state: &SessionState,
        pending: bool,
        watcher_ready: bool,
        recovery_required: bool,
    ) -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            session_id: state.session_id.clone(),
            mode: state.mode,
            domains: state.domains.clone(),
            armed_at: state.armed_at,
            ends_at: state.unlock_at,
            pending,
            watcher_ready,
            recovery_required,
        }
    }

    fn publish(&self) -> io::Result<()> {
        let content =
            serde_json::to_vec(self).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        crate::hosts::write_public_file(&paths::status_path(), &content)
    }

    fn remove() -> io::Result<()> {
        #[cfg(all(debug_assertions, feature = "test-overrides"))]
        if std::env::var_os("BLOCKER_FAIL_STATUS_REMOVE").is_some() {
            return Err(io::Error::other("injected status-removal failure"));
        }
        match fs::remove_file(paths::status_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn read() -> StatusRead {
        let raw = match fs::read_to_string(paths::status_path()) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return StatusRead::Idle,
            Err(error) => return StatusRead::Unreadable(error.to_string()),
        };
        match serde_json::from_str::<PublicStatus>(&raw) {
            Ok(status) => {
                if status.version > Self::CURRENT_VERSION {
                    StatusRead::UnsupportedVersion(status.version)
                } else if status.version == 0 || status.session_id.is_empty() || status.ends_at == 0
                {
                    StatusRead::Corrupted("missing required fields".to_string())
                } else {
                    StatusRead::Present(status)
                }
            }
            Err(error) => StatusRead::Corrupted(error.to_string()),
        }
    }

    fn phase(&self) -> SessionPhase {
        if self.recovery_required {
            SessionPhase::RecoveryRequired
        } else if self.pending {
            SessionPhase::Pending
        } else if self.ends_at > now_secs() {
            SessionPhase::Active
        } else {
            SessionPhase::Expired
        }
    }
}

/// Result of reading the public status record.
#[derive(Debug, Clone)]
enum StatusRead {
    Idle,
    Present(PublicStatus),
    Unreadable(String),
    Corrupted(String),
    UnsupportedVersion(u32),
}

/// Every state the desktop must be able to tell apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    /// No session and no known block.
    Idle,
    /// A session whose deadline is still in the future.
    Active,
    /// A session record whose deadline has passed.
    Expired,
    /// Committed, but the watcher has not confirmed readiness yet.
    Pending,
    /// A crash left work for the privileged recovery path.
    RecoveryRequired,
    /// The status record exists but cannot be read (permissions, I/O).
    Unreadable,
    /// The status record is not valid JSON or lacks required fields.
    Corrupted,
}

/// Snapshot of the running session, for the desktop status view and the CLI.
#[derive(Debug, Clone, Serialize)]
pub struct SessionSnapshot {
    pub phase: SessionPhase,
    pub session_id: String,
    pub mode: Mode,
    pub domains: Vec<String>,
    pub armed_at: u64,
    pub ends_at: u64,
    pub remaining: u64,
    pub active: bool,
    pub pending: bool,
    pub watcher_ready: bool,
    pub recovery_required: bool,
    /// Why the status could not be read, when it could not be.
    pub error: Option<String>,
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

/// Convert a CLI duration to seconds using checked arithmetic and sane bounds.
pub fn duration_seconds(amount: u64, unit: Unit) -> Result<u64, String> {
    if amount == 0 {
        return Err("The duration must be at least one unit.".to_string());
    }
    let factor = match unit {
        Unit::Min => 60,
        Unit::Hour => 3600,
    };
    let seconds = amount
        .checked_mul(factor)
        .ok_or_else(|| "The duration is too large.".to_string())?;
    if seconds == 0 {
        return Err("The duration must be greater than zero.".to_string());
    }
    if seconds > MAX_BLOCK_SECONDS {
        return Err("The duration exceeds the one-year maximum.".to_string());
    }
    Ok(seconds)
}

/// Publish the current session for unprivileged readers.
///
/// Must be called while the exclusive lock is held, immediately after the
/// authoritative record changes.
fn publish_status(
    state: &SessionState,
    pending: bool,
    watcher_ready: bool,
    recovery_required: bool,
) -> io::Result<()> {
    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_FAIL_STATUS_PUBLISH").is_some() {
        return Err(io::Error::other("injected status publication failure"));
    }
    PublicStatus::from_state(state, pending, watcher_ready, recovery_required).publish()
}

/// Best-effort variant used while unwinding a failure: the hosts file is more
/// important than the display record, so a publish failure is reported but does
/// not replace the original error.
fn remove_published_status() -> io::Result<()> {
    PublicStatus::remove()
}

/// Snapshot built only from the public status record, so the unprivileged
/// desktop process never needs read access to the root-owned session file.
pub fn session_view() -> SessionSnapshot {
    let now = now_secs();
    match PublicStatus::read() {
        StatusRead::Idle => SessionSnapshot {
            phase: SessionPhase::Idle,
            session_id: String::new(),
            mode: Mode::Blacklist,
            domains: Vec::new(),
            armed_at: 0,
            ends_at: 0,
            remaining: 0,
            active: false,
            pending: false,
            watcher_ready: false,
            recovery_required: false,
            error: None,
        },
        StatusRead::Present(status) => {
            let remaining = status.ends_at.saturating_sub(now);
            let phase = status.phase();
            SessionSnapshot {
                phase,
                session_id: status.session_id,
                mode: status.mode,
                domains: status.domains,
                armed_at: status.armed_at,
                ends_at: status.ends_at,
                remaining,
                active: phase == SessionPhase::Active && remaining > 0,
                pending: status.pending,
                watcher_ready: status.watcher_ready,
                recovery_required: status.recovery_required,
                error: None,
            }
        }
        StatusRead::Unreadable(reason) => SessionSnapshot {
            phase: SessionPhase::Unreadable,
            session_id: String::new(),
            mode: Mode::Blacklist,
            domains: Vec::new(),
            armed_at: 0,
            ends_at: 0,
            remaining: 0,
            active: false,
            pending: false,
            watcher_ready: false,
            recovery_required: false,
            error: Some(reason),
        },
        StatusRead::Corrupted(reason) => SessionSnapshot {
            phase: SessionPhase::Corrupted,
            session_id: String::new(),
            mode: Mode::Blacklist,
            domains: Vec::new(),
            armed_at: 0,
            ends_at: 0,
            remaining: 0,
            active: false,
            pending: false,
            watcher_ready: false,
            recovery_required: false,
            error: Some(reason),
        },
        StatusRead::UnsupportedVersion(version) => SessionSnapshot {
            phase: SessionPhase::Corrupted,
            session_id: String::new(),
            mode: Mode::Blacklist,
            domains: Vec::new(),
            armed_at: 0,
            ends_at: 0,
            remaining: 0,
            active: false,
            pending: false,
            watcher_ready: false,
            recovery_required: false,
            error: Some(format!("unsupported status version {version}")),
        },
    }
}

/// Snapshot of a session that exists, in any phase other than idle/unreadable.
pub fn session_snapshot() -> Option<SessionSnapshot> {
    let view = session_view();
    match view.phase {
        SessionPhase::Idle | SessionPhase::Unreadable | SessionPhase::Corrupted => None,
        _ => Some(view),
    }
}

/// Read the armed unlock timestamp, if a session is still counting down.
pub fn armed_until() -> Option<u64> {
    let view = session_view();
    if view.phase == SessionPhase::Active {
        Some(view.ends_at)
    } else {
        None
    }
}

/// Seconds left until the block lifts. `None` when nothing is armed.
pub fn remaining_seconds() -> Option<u64> {
    armed_until().map(|at| at.saturating_sub(now_secs()))
}

/// Privileged-only: seconds left according to the root-owned session record.
/// Used where a tampered public snapshot must not influence the decision.
fn remaining_seconds_authoritative() -> io::Result<Option<u64>> {
    Ok(SessionState::read_strict()?.map(|state| state.unlock_at.saturating_sub(now_secs())))
}

/// State of a block found on disk at startup, before anything has reconciled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pending {
    /// Nothing blocked in the hosts file.
    None,
    /// Hosts blocked and the deadline is still in the future.
    Active,
    /// Hosts blocked and no session will lift it any more.
    Expired,
    /// Hosts blocked but the status cannot be read, or a crash left recovery
    /// work behind. Only the elevated helper can decide what to do.
    RecoveryRequired,
}

/// A reboot keeps `/etc/hosts` and the deadline but kills the watcher, so the
/// app reconciles this on launch.
///
/// This is read-only: it runs in the ordinary desktop process and must never
/// try to take the privileged lock or migrate legacy files. The elevated
/// `resume` operation performs both of those.
pub fn pending_block() -> Pending {
    let blocked = crate::hosts::is_blocked();
    if !blocked {
        return Pending::None;
    }
    match session_view().phase {
        SessionPhase::Active | SessionPhase::Pending => Pending::Active,
        SessionPhase::Expired => Pending::Expired,
        SessionPhase::RecoveryRequired | SessionPhase::Unreadable | SessionPhase::Corrupted => {
            Pending::RecoveryRequired
        }
        // Blocked hosts with no usable status: never report "nothing blocked".
        SessionPhase::Idle => classify(true, None),
    }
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

/// What a privileged startup reconciliation found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupState {
    /// Nothing is blocked.
    Idle,
    /// A live session; `watcher_missing` means no live watcher owns it.
    Active {
        session: String,
        watcher_missing: bool,
    },
    /// A durable session whose watcher never confirmed readiness. Its journal
    /// is retained until a watcher takes ownership.
    AwaitingWatcher(String),
    /// An uncommitted transaction was rolled back.
    RolledBack,
}

/// Privileged startup path: migrate legacy state, reconcile an interrupted
/// transaction, and report whether a live session needs its watcher restored.
///
/// The ordinary desktop process must not run this — it takes the privileged
/// lock and writes privileged files. The elevated `resume` operation does.
pub fn reconcile_startup() -> io::Result<StartupState> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    let _ = migrate_legacy_state_locked()?;

    match recover_interrupted_transaction_locked()? {
        Recovery::AwaitingWatcher(session) => return Ok(StartupState::AwaitingWatcher(session)),
        Recovery::RolledBack | Recovery::Committed | Recovery::None => {}
    }

    if !crate::hosts::is_blocked() {
        return Ok(StartupState::Idle);
    }

    let Some(state) = SessionState::read_strict()? else {
        // Fail loudly instead of abandoning an unmanaged block.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The hosts file is still blocked but the session metadata is missing. Run `blocker repair` to recover, or stop the block to restore the hosts file.",
        ));
    };

    if state.unlock_at <= now_secs() {
        // Expired while nothing was watching it: lift it now.
        disarm_locked()?;
        return Ok(StartupState::Idle);
    }

    let watcher_missing = !watcher_is_ready(&state.session_id);
    publish_status(&state, false, !watcher_missing, false)?;
    Ok(StartupState::Active {
        session: state.session_id.clone(),
        watcher_missing,
    })
}

/// Persisted mode, so the CLI follows whatever the desktop app last used.
///
/// The mode is not a secret and the GUI displays it, so it is published `0644`;
/// only the elevated helper can write it because the directory is root-owned.
pub fn save_mode(mode: Mode) -> io::Result<()> {
    paths::ensure_state_dir()?;
    crate::hosts::write_public_file(&paths::mode_path(), mode.as_str().as_bytes())
}

pub fn load_mode() -> Mode {
    // If there's an active session, use its mode. The public snapshot is
    // sufficient here: this only drives display defaults, never a privileged
    // decision.
    let view = session_view();
    if view.phase == SessionPhase::Active {
        return view.mode;
    }
    // Fall back to persisted mode file.
    fs::read_to_string(paths::mode_path())
        .ok()
        .and_then(|raw| Mode::parse(&raw))
        .unwrap_or(Mode::Blacklist)
}

fn mode_from_file() -> Mode {
    fs::read_to_string(paths::mode_path())
        .ok()
        .and_then(|raw| Mode::parse(&raw))
        .unwrap_or(Mode::Blacklist)
}

/// Remember whether an early stop needs the keystroke passphrase.
pub fn save_passphrase_required(required: bool) -> io::Result<()> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    // Prevent passphrase changes while a block is active so an armed session
    // cannot be weakened mid-block. This reads the root-owned record, not the
    // public display copy, so an edited snapshot cannot unlock the setting.
    match remaining_seconds_authoritative() {
        Ok(Some(left)) if left > 0 => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Passphrase settings cannot be changed while a block is active.",
            ));
        }
        Ok(_) => {}
        Err(error) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Cannot tell whether a block is active ({error}); refusing to change the passphrase setting."
                ),
            ));
        }
    }
    paths::ensure_state_dir()?;
    // The flag and the length are configuration, not secrets; the GUI reads
    // them to render the setting, so they are published `0644`.
    crate::hosts::write_public_file(
        &paths::passphrase_path(),
        if required { b"1" } else { b"0" },
    )
}

pub fn passphrase_required() -> bool {
    fs::read_to_string(paths::passphrase_path())
        .map(|raw| raw.trim() == "1")
        .unwrap_or(false)
}

/// Remember how many keystrokes the passphrase needs.
pub fn save_passphrase_len(len: u16) -> io::Result<()> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    // Prevent passphrase changes while a block is active.
    match remaining_seconds_authoritative() {
        Ok(Some(left)) if left > 0 => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Passphrase length cannot be changed while a block is active.",
            ));
        }
        Ok(_) => {}
        Err(error) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Cannot tell whether a block is active ({error}); refusing to change the passphrase length."
                ),
            ));
        }
    }
    paths::ensure_state_dir()?;
    let len = len.clamp(PASSPHRASE_LEN_MIN, PASSPHRASE_LEN_MAX);
    crate::hosts::write_public_file(&paths::passphrase_len_path(), len.to_string().as_bytes())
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
/// desktop app both before elevating and again inside the elevated helper.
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

fn check_passphrase_locked(typed: u64) -> Result<(), String> {
    let armed = SessionState::read()
        .map(|state| state.unlock_at > now_secs())
        .unwrap_or(false);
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

// ---------------------------------------------------------------------------
// Transaction journal
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum TxStage {
    /// Journal and previous-state backups exist; nothing has been written yet.
    Prepared,
    /// The new hosts file is in place; session state is not committed.
    HostsWritten,
    /// Session state is committed; watcher readiness is not confirmed.
    StateCommitted,
    /// Everything is committed except watcher readiness.
    AwaitingWatcher,
    /// The durable commit point was reached: the session is authoritative and
    /// may never be rolled back again. Only idempotent cleanup remains.
    Committed,
    /// The transaction was rolled back: the previous state is restored and only
    /// file cleanup remains. A replay must finish that cleanup, never roll the
    /// restored state back over the failed replacement again.
    RolledBack,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TransactionJournal {
    version: u32,
    stage: TxStage,
    previous_state: Option<SessionState>,
    had_previous_hosts: bool,
    had_previous_domains: bool,
    next_state: SessionState,
    created_at: u64,
}

impl TransactionJournal {
    const CURRENT_VERSION: u32 = 1;
}

fn write_journal(journal: &TransactionJournal) -> io::Result<()> {
    let content =
        serde_json::to_vec(journal).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    crate::hosts::write_private_file(&paths::transaction_path(), &content)
}

fn load_journal() -> io::Result<Option<TransactionJournal>> {
    let raw = match fs::read_to_string(paths::transaction_path()) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let journal: TransactionJournal = serde_json::from_str(&raw).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupted transaction journal: {error}"),
        )
    })?;
    if journal.version > TransactionJournal::CURRENT_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported transaction journal version",
        ));
    }
    Ok(Some(journal))
}

#[cfg(feature = "test-overrides")]
pub fn load_journal_for_tests() -> io::Result<Option<String>> {
    // Returns the next_state session ID if a journal exists.
    let raw = match fs::read_to_string(paths::transaction_path()) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupted transaction journal: {error}"),
        )
    })?;
    let session_id = value
        .get("next_state")
        .and_then(|ns| ns.get("session_id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Ok(session_id)
}
fn update_journal_stage(stage: TxStage) -> io::Result<()> {
    let Some(mut journal) = load_journal()? else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "transaction journal disappeared during the operation",
        ));
    };
    journal.stage = stage;
    write_journal(&journal)
}

/// Flush the state directory after a rename/remove so a crash cannot resurrect
/// a completed transaction on filesystems that defer metadata writes.
fn sync_state_dir() {
    #[cfg(unix)]
    {
        if let Ok(handle) = fs::File::open(paths::state_dir()) {
            let _ = handle.sync_all();
        }
    }
}

/// Delete the journal and its rollback material.
///
/// The journal is the only file that triggers recovery, so it is removed first:
/// a crash after this point cannot replay an obsolete transaction, and a crash
/// before it leaves every rollback file intact. Each step ignores "not found",
/// so a partially completed cleanup can be repeated safely. An error is
/// reported rather than swallowed, because a surviving journal of a *committed*
/// session would otherwise be reconciled again.
fn clear_transaction_files() -> io::Result<()> {
    let mut failures = Vec::new();

    // Remove the journal FIRST. If this fails, do NOT continue deleting
    // the recovery backups — the surviving journal must retain all recovery
    // material for safe reconciliation on next startup.
    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    let injected_journal_failure = std::env::var_os("BLOCKER_FAIL_REMOVE_JOURNAL").is_some();
    #[cfg(not(all(debug_assertions, feature = "test-overrides")))]
    let injected_journal_failure = false;

    let journal_removed = if injected_journal_failure {
        failures.push(format!(
            "{}: injected removal failure",
            paths::transaction_path().display()
        ));
        false
    } else {
        match fs::remove_file(paths::transaction_path()) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => {
                failures.push(format!("{}: {error}", paths::transaction_path().display()));
                false
            }
        }
    };
    sync_state_dir();

    // Only delete backup files if journal removal succeeded.
    if journal_removed {
        for (path, switch) in [
            (
                paths::transaction_hosts_path(),
                "BLOCKER_FAIL_REMOVE_HOSTS_BACKUP",
            ),
            (
                paths::transaction_domains_path(),
                "BLOCKER_FAIL_REMOVE_DOMAINS_BACKUP",
            ),
        ] {
            #[cfg(all(debug_assertions, feature = "test-overrides"))]
            let injected = std::env::var_os(switch).is_some();
            #[cfg(not(all(debug_assertions, feature = "test-overrides")))]
            let injected = {
                let _ = switch;
                false
            };
            if injected {
                failures.push(format!("{}: injected removal failure", path.display()));
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => failures.push(format!("{}: {error}", path.display())),
            }
        }
        sync_state_dir();
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "could not remove transaction files ({})",
            failures.join("; ")
        )))
    }
}

/// Clear only the markers that belong to `session`. A stale watcher must never
/// delete the readiness record of a newer session.
fn clear_watcher_markers(session: &str) {
    let _ = clear_watcher_ready(session);
    if fs::read_to_string(paths::watcher_pending_path())
        .map(|value| value.trim() == session)
        .unwrap_or(false)
    {
        let _ = fs::remove_file(paths::watcher_pending_path());
    }
}

fn begin_transaction(previous: Option<SessionState>, next: SessionState) -> io::Result<()> {
    fs::create_dir_all(paths::state_dir())?;

    // Distinguish "file absent" from "file unreadable": a read error must abort
    // before anything is written, otherwise rollback could not restore the
    // previous bytes and might even delete an existing file.
    let previous_hosts = match fs::read(paths::hosts_path()) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(content) = &previous_hosts {
        crate::hosts::write_private_file(&paths::transaction_hosts_path(), content)?;
    }

    let previous_domains = match fs::read(paths::domains_path()) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(content) = &previous_domains {
        crate::hosts::write_private_file(&paths::transaction_domains_path(), content)?;
    }

    let journal = TransactionJournal {
        version: TransactionJournal::CURRENT_VERSION,
        stage: TxStage::Prepared,
        previous_state: previous,
        had_previous_hosts: previous_hosts.is_some(),
        had_previous_domains: previous_domains.is_some(),
        next_state: next,
        created_at: now_secs(),
    };
    write_journal(&journal)
}

/// The exact hosts-file content `apply()` produced for `state`, given the file
/// that existed before the transaction started.
fn expected_transaction_hosts(previous: &str, state: &SessionState) -> io::Result<String> {
    let base = crate::hosts::strip_block(previous)?;
    Ok(crate::hosts::render_managed(
        &base,
        state.mode,
        &state.domains,
        crate::hosts::detect_eol(previous),
    ))
}

/// Copy a hosts file that changed underneath a transaction so the external edits
/// survive for inspection even though Blocker reconciles them.
///
/// The caller aborts the rollback when this fails: continuing would destroy the
/// only record of edits somebody else made.
fn preserve_conflict_copy(current: &str) -> io::Result<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = paths::state_dir().join(format!("transaction.conflict.{stamp}.bak"));
    crate::hosts::write_private_file(&path, current.as_bytes())?;
    Ok(path)
}

/// How a rollback's hosts-file restore was resolved.
#[derive(Debug)]
enum RestoreKind {
    /// The intended content was written.
    Restored,
    /// The file already matched the intended content.
    Unchanged,
    /// Someone else's edits were preserved, and a copy of their version was
    /// saved at this path before the file was rewritten.
    ConflictReconciled(PathBuf),
}

/// Build a rollback failure that keeps the journal and records why.
fn fail_rollback(warnings: &[String], failures: Vec<String>, context: &str) -> RollbackFailure {
    let mut parts = failures;
    parts.extend(warnings.iter().cloned());
    let message = format!("{context} ({})", parts.join("; "));
    record_recovery_error(&message);
    RollbackFailure::Failed(message)
}

/// Restore the pre-transaction hosts file without discarding unrelated edits
/// made while the transaction was in flight.
///
/// * Unchanged since our write: restore the previous bytes exactly.
/// * Changed by someone else: keep their content, remove only Blocker's managed
///   section using the strict parser, and re-apply the previous session's
///   section when that session still owns the block. A copy of their version is
///   saved beside the journal before anything is rewritten.
/// * Damaged markers, or a conflict copy that cannot be saved: nothing is
///   rewritten and the caller keeps the journal for manual recovery, because a
///   lossy strip could delete lines Blocker never wrote.
///
/// `drop_previous_section` is set when the previous session has expired: its
/// managed entries must not come back, so the restored content is the strict
/// base of `previous`.
fn restore_hosts_conflict_aware(
    previous: &str,
    drop_previous_section: bool,
) -> Result<RestoreKind, RollbackFailure> {
    let current = fs::read_to_string(paths::hosts_path())
        .map_err(|error| RollbackFailure::Failed(format!("hosts file: {error}")))?;

    let target = if drop_previous_section {
        crate::hosts::strip_block(previous).map_err(|error| {
            RollbackFailure::Conflict(format!(
                "The previous session's hosts backup has damaged Blocker markers ({error}). Nothing was rewritten; the backup and journal were kept for recovery."
            ))
        })?
    } else {
        previous.to_string()
    };

    let expected = match load_journal() {
        Ok(Some(journal)) => Some(
            expected_transaction_hosts(previous, &journal.next_state)
                .map_err(|error| RollbackFailure::Failed(format!("hosts file: {error}")))?,
        ),
        Ok(None) => None,
        Err(error) => {
            return Err(RollbackFailure::Failed(format!(
                "transaction journal: {error}"
            )));
        }
    };

    // The file is either our own write or already the intended content.
    if current == target {
        return Ok(RestoreKind::Unchanged);
    }
    if expected.is_some_and(|expected| expected == current) {
        crate::hosts::restore_hosts_content(&current, &target)
            .map_err(|error| RollbackFailure::Failed(format!("hosts file: {error}")))?;
        return Ok(RestoreKind::Restored);
    }
    // The replaced block never reached the file. Only an expired previous
    // session's own section may still need removing.
    if current == previous {
        if target == previous {
            return Ok(RestoreKind::Unchanged);
        }
        crate::hosts::restore_hosts_content(&current, &target)
            .map_err(|error| RollbackFailure::Failed(format!("hosts file: {error}")))?;
        return Ok(RestoreKind::Restored);
    }

    // Someone else edited the file. Reconcile strictly instead of inferring the
    // base with a lossy strip.
    let mut restored = crate::hosts::strip_block(&current).map_err(|error| {
        RollbackFailure::Conflict(format!(
            "The hosts file was edited outside Blocker and its markers are damaged ({error}). Nothing was rewritten; the journal was kept for recovery."
        ))
    })?;

    if !drop_previous_section {
        match crate::hosts::extract_managed_section(previous) {
            Ok(Some(section)) => {
                let eol = crate::hosts::detect_eol(&current);
                if !restored.is_empty() && !restored.ends_with('\n') {
                    restored.push_str(eol);
                }
                restored.push_str(&section);
            }
            Ok(None) => {}
            Err(error) => {
                return Err(RollbackFailure::Conflict(format!(
                    "The hosts backup has damaged Blocker markers ({error}). Nothing was rewritten; the journal was kept for recovery."
                )));
            }
        }
    }

    let conflict_path = preserve_conflict_copy(&current).map_err(|error| {
        RollbackFailure::Conflict(format!(
            "The hosts file was edited outside Blocker and a copy of it could not be saved ({error}). Nothing was rewritten; the journal was kept for recovery."
        ))
    })?;

    crate::hosts::restore_hosts_content(&current, &restored)
        .map_err(|error| RollbackFailure::Failed(format!("hosts file: {error}")))?;
    Ok(RestoreKind::ConflictReconciled(conflict_path))
}

/// Restore the files captured by the journal. Assumes the exclusive lock is
/// already held.
///
/// Order matters, and the journal is what makes it recoverable:
///
/// 1. the hosts file is restored and verified (an expired previous session's
///    own managed section is dropped in the same write), then the DNS cache is
///    invalidated;
/// 2. only then is the previous session's metadata restored or removed;
/// 3. the public status is republished or removed;
/// 4. only then is the journal and its rollback material deleted.
///
/// A failure before step 4 keeps the journal, so the next privileged operation
/// can retry. Deleting metadata after a failed hosts restore would leave managed
/// entries installed with nothing able to lift them.
fn abort_transaction_locked() -> Result<RolledBack, RollbackFailure> {
    let journal = match load_journal() {
        Ok(Some(journal)) => journal,
        Ok(None) => {
            return Ok(RolledBack {
                state: RolledBackState::Nothing,
                warnings: Vec::new(),
            });
        }
        Err(error) => {
            return Err(RollbackFailure::Failed(format!(
                "transaction journal: {error}"
            )));
        }
    };
    // The commit point is one-way. This is defence in depth for the invariant
    // above: the internal abort must be unable to reverse a committed session
    // even if a future caller asks it to.
    if journal.stage == TxStage::Committed {
        return Err(RollbackFailure::Conflict(
            "The transaction is committed; a committed block is never rolled back.".to_string(),
        ));
    }
    if journal.stage == TxStage::RolledBack {
        // This rollback already restored everything; only file cleanup is left.
        let mut warnings = Vec::new();
        if let Err(error) = clear_transaction_files() {
            warnings.push(error.to_string());
        }
        return Ok(RolledBack {
            state: RolledBackState::Nothing,
            warnings,
        });
    }

    let now = now_secs();
    let previous = journal.previous_state.clone();
    let previous_expired = previous
        .as_ref()
        .is_some_and(|state| state.unlock_at <= now);
    let mut warnings: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

    // 1. Hosts file first: nothing else may be touched until it is verified.
    if journal.had_previous_hosts {
        match fs::read_to_string(paths::transaction_hosts_path()) {
            Ok(previous_hosts) => {
                match restore_hosts_conflict_aware(&previous_hosts, previous_expired) {
                    Ok(RestoreKind::Restored | RestoreKind::Unchanged) => {}
                    Ok(RestoreKind::ConflictReconciled(path)) => warnings.push(format!(
                        "The hosts file was edited outside Blocker during a failed block. Unrelated edits were preserved and a copy of the changed file was saved at {}.",
                        path.display()
                    )),
                    Err(RollbackFailure::Conflict(reason)) => {
                        record_recovery_error(&reason);
                        return Err(RollbackFailure::Conflict(reason));
                    }
                    Err(failure) => failures.push(failure.to_string()),
                }
            }
            Err(error) => failures.push(format!("hosts backup: {error}")),
        }
    } else {
        match fs::remove_file(paths::hosts_path()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => failures.push(format!("remove created hosts file: {error}")),
        }
    }
    if !failures.is_empty() {
        return Err(fail_rollback(
            &warnings,
            failures,
            "A failed block could not be rolled back; the transaction journal was kept for recovery",
        ));
    }
    crate::hosts::flush_dns_cache();

    // 2. Session metadata, only after the hosts file is verified clean.
    match &previous {
        Some(state) if !previous_expired => {
            if let Err(error) = state.write_atomic() {
                failures.push(format!("session state: {error}"));
            }
        }
        _ => {
            if let Err(error) = SessionState::remove_atomic() {
                failures.push(format!("remove committed state: {error}"));
            }
        }
    }

    // 3. Domain preferences.
    if journal.had_previous_domains {
        match fs::read(paths::transaction_domains_path()) {
            Ok(content) => {
                if let Err(error) =
                    crate::hosts::write_public_file(&paths::domains_path(), &content)
                {
                    failures.push(format!("domain preferences: {error}"));
                }
            }
            Err(error) => failures.push(format!("domain backup: {error}")),
        }
    } else {
        let _ = fs::remove_file(paths::domains_path());
    }

    // 4. Public status: it must never describe a session that no longer exists.
    let restored = match &previous {
        Some(state) if !previous_expired => RolledBackState::Restored(state.session_id.clone()),
        Some(_) => RolledBackState::ExpiredCleared,
        None => RolledBackState::Nothing,
    };
    let status_publication_failed = match (&restored, previous.as_ref()) {
        (RolledBackState::Restored(_), Some(state)) => {
            if let Err(error) = publish_status(state, false, watcher_is_ready(state.id()), false) {
                record_recovery_error(&format!(
                    "The session status could not be published ({error}); the block itself is unaffected."
                ));
                warnings.push(format!(
                    "The restored session's status could not be published ({error}); it needs display repair."
                ));
                true
            } else {
                false
            }
        }
        _ => {
            if let Err(error) = remove_published_status() {
                failures.push(format!("public status: {error}"));
                true
            } else {
                false
            }
        }
    };

    if !failures.is_empty() {
        return Err(fail_rollback(
            &warnings,
            failures,
            "A failed block could not be fully rolled back; the transaction journal was kept for recovery",
        ));
    }

    // The restoration above is complete and verified. Record that before any
    // file is deleted: if the cleanup then fails, the journal says "this
    // rollback is finished", and the next startup finishes the cleanup instead
    // of replaying the rollback over the state it just restored.
    if let Err(error) = update_journal_stage(TxStage::RolledBack) {
        failures.push(format!("rollback marker: {error}"));
        return Err(fail_rollback(
            &warnings,
            failures,
            "A failed block was restored, but the finished rollback could not be recorded; the transaction journal was kept",
        ));
    }

    // 5. Cleanup. The next session never owned the markers; only its own are
    // cleared. A journal that cannot be removed is reported but is no longer
    // needed to recover the block itself.
    clear_watcher_markers(journal.next_state.id());
    if let Err(error) = clear_transaction_files() {
        warnings.push(error.to_string());
    }
    // Preserve recovery information when status publication failed.
    if status_publication_failed {
        record_recovery_error(
            "Status publication failed during rollback; the restored session's status may need repair on the next recovery attempt.",
        );
    } else {
        // This rollback succeeded, so earlier failure text is stale. Any warnings
        // from this attempt replace it.
        clear_recovery_error();
        if !warnings.is_empty() {
            record_recovery_error(&warnings.join("; "));
        }
    }
    Ok(RolledBack {
        state: restored,
        warnings,
    })
}

/// Outcome of reconciling a journal left behind by a crash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Recovery {
    /// No journal was present.
    None,
    /// Nothing had been committed; the previous state was restored.
    RolledBack,
    /// The session is durable but its watcher never confirmed readiness. The
    /// journal is retained until that watcher takes ownership.
    AwaitingWatcher(String),
    /// The session reached its durable commit point; only cleanup was pending.
    Committed,
}

/// Reconcile a transaction left behind by a crash.
///
/// * `Prepared` / `HostsWritten`: the state was never committed, so restore the
///   previous session (or nothing) deterministically.
/// * `StateCommitted` / `AwaitingWatcher`: the new session is durable. Record
///   that its watcher still has to be started, but keep the journal and its
///   rollback material until that watcher actually proves it is running.
fn recover_interrupted_transaction_locked() -> io::Result<Recovery> {
    let Some(journal) = load_journal()? else {
        return Ok(Recovery::None);
    };
    match journal.stage {
        TxStage::Prepared | TxStage::HostsWritten => {
            abort_transaction_locked().map_err(io::Error::from)?;
            Ok(Recovery::RolledBack)
        }
        TxStage::StateCommitted | TxStage::AwaitingWatcher => {
            let session = journal.next_state.id().to_string();
            crate::hosts::write_private_file(&paths::watcher_pending_path(), session.as_bytes())?;
            publish_status(&journal.next_state, true, watcher_is_ready(&session), true)?;
            Ok(Recovery::AwaitingWatcher(session))
        }
        TxStage::RolledBack => {
            // The rollback already happened; only its cleanup is left, and it
            // must never run the abort again.
            if let Err(error) = clear_transaction_files() {
                record_recovery_error(&format!(
                    "A finished rollback could not be cleaned up: {error}"
                ));
            }
            Ok(Recovery::RolledBack)
        }
        TxStage::Committed => {
            // Past the commit point the session is authoritative: recovery only
            // finishes its cleanup and never rolls it back.
            let session = journal.next_state.id().to_string();
            if watcher_is_ready(&session) {
                publish_status(&journal.next_state, false, true, false)?;
                if let Err(error) = clear_transaction_files() {
                    record_recovery_error(&format!(
                        "The committed block was cleaned up incompletely: {error}"
                    ));
                } else {
                    // The cleanup that earlier reported a problem has now
                    // finished, so that stale text must not keep warning the
                    // user about a file that no longer exists.
                    clear_recovery_error();
                }
                Ok(Recovery::Committed)
            } else {
                crate::hosts::write_private_file(
                    &paths::watcher_pending_path(),
                    session.as_bytes(),
                )?;
                publish_status(&journal.next_state, true, false, true)?;
                Ok(Recovery::AwaitingWatcher(session))
            }
        }
    }
}

/// Recover an interrupted transaction. Public wrapper that takes the lock.
pub fn migrate_legacy_state() -> io::Result<bool> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    Ok(migrate_legacy_state_locked()?.is_some())
}

fn migrate_legacy_state_locked() -> io::Result<Option<SessionState>> {
    if SessionState::path().exists() {
        return Ok(None);
    }
    let Some(unlock_at) = read_trimmed_u64(&paths::unlock_at_path()) else {
        return Ok(None);
    };
    let mut domains = crate::hosts::load_domains();
    if domains.is_empty() {
        return Ok(None);
    }
    domains = canonicalize_domains(&domains)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    let session_id = fs::read_to_string(paths::session_id_path())
        .ok()
        .map(|raw| raw.trim().to_string())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(new_session_id);
    let state = SessionState::new(session_id, unlock_at, mode_from_file(), domains);
    state.write_atomic()?;
    // The migrated session must be visible to the unprivileged GUI immediately.
    publish_status(&state, false, false, false)?;

    // Retain legacy files until the new state is durably committed.
    let _ = fs::remove_file(paths::unlock_at_path());
    let _ = fs::remove_file(paths::session_id_path());
    let _ = fs::remove_file(paths::mode_path());
    Ok(Some(state))
}

fn read_trimmed_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
}

/// Finalise a transaction once its watcher has confirmed readiness.
///
/// Readiness and ownership are re-verified here, under the lock, rather than
/// trusted from the caller: a process that merely spawned a watcher, or a stale
/// helper acting for an older session, must not be able to commit.
///
/// The commit point is the `Committed` journal stage. Everything before it can
/// fail safely: the journal and its rollback material are still intact, so the
/// caller may roll back. Everything after it is idempotent cleanup, and a
/// cleanup failure is reported without ever rolling a committed session back.
/// Explicit result of finalising a transaction.
///
/// A yes/no answer forced callers to report success for "nothing was
/// committed". Every outcome is named here instead, so the CLI and the desktop
/// helper can tell a committed block, a block with a pending watcher, and a
/// request that was refused apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalizeOutcome {
    /// This call moved the transaction past its commit point.
    Committed {
        /// Cleanup problems that leave the block valid but need attention.
        cleanup_warnings: Vec<String>,
    },
    /// The transaction was already committed and the session is healthy.
    AlreadyCommitted { cleanup_warnings: Vec<String> },
    /// The session is durable but no live watcher owns it: the block is real and
    /// will not lift by itself until recovery restores its watcher.
    RecoveryPending { session: String, reason: String },
    /// Another session is authoritative; nothing belonging to it was touched.
    Superseded,
    /// The session had expired; the block was lifted before its records were
    /// removed.
    ExpiredCleared { session: String },
    /// Nothing was committed and nothing was rolled back.
    Rejected { reason: String },
}

impl FinalizeOutcome {
    /// True only when the requested session is committed and not pending.
    pub fn is_committed(&self) -> bool {
        matches!(self, Self::Committed { .. } | Self::AlreadyCommitted { .. })
    }

    /// Human-readable summary for the CLI, the GUI and the recovery record.
    pub fn describe(&self) -> String {
        match self {
            Self::Committed { cleanup_warnings } | Self::AlreadyCommitted { cleanup_warnings } => {
                let head = if matches!(self, Self::Committed { .. }) {
                    "the block was committed"
                } else {
                    "the block was already committed and is healthy"
                };
                if cleanup_warnings.is_empty() {
                    head.to_string()
                } else {
                    format!(
                        "{head} with cleanup warnings: {}",
                        cleanup_warnings.join("; ")
                    )
                }
            }
            Self::RecoveryPending { session, reason } => format!(
                "the block ({session}) is active but automatic recovery is pending: {reason}"
            ),
            Self::Superseded => "another block is authoritative; nothing was changed".to_string(),
            Self::ExpiredCleared { session } => {
                format!("the block ({session}) had expired and was lifted")
            }
            Self::Rejected { reason } => {
                format!("the transaction was not committed: {reason}")
            }
        }
    }
}

/// Finalise a transaction and say exactly what happened.
///
/// Readiness and ownership are re-verified here, under the lock, rather than
/// trusted from the caller: a process that merely spawned a watcher, or a stale
/// helper acting for an older session, must not be able to commit. A live
/// watcher is proved by its readiness record (session id plus a live process
/// instance), not by the session metadata alone.
///
/// The commit point is the `Committed` journal stage. Everything before it can
/// fail safely: the journal and its rollback material are still intact, so the
/// caller may roll back. Everything after it is idempotent cleanup, and a
/// cleanup failure is reported without ever rolling a committed session back.
pub fn finalize_transaction_detailed(session: &str) -> io::Result<FinalizeOutcome> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    let Some(journal) = load_journal()? else {
        return finalize_without_journal(session);
    };
    if journal.next_state.id() != session {
        // Never finalise somebody else's transaction.
        return Ok(FinalizeOutcome::Superseded);
    }
    match journal.stage {
        TxStage::Prepared | TxStage::HostsWritten => Ok(FinalizeOutcome::Rejected {
            reason: "the transaction has not reached its commit point".to_string(),
        }),
        TxStage::StateCommitted | TxStage::AwaitingWatcher => {
            finalize_before_commit(session, &journal)
        }
        TxStage::Committed => finalize_committed(session),
        TxStage::RolledBack => {
            let mut cleanup_warnings = Vec::new();
            if let Err(error) = clear_transaction_files() {
                cleanup_warnings.push(error.to_string());
            }
            record_cleanup_result(&cleanup_warnings);
            Ok(FinalizeOutcome::Rejected {
                reason: "the transaction was rolled back; only its cleanup remained".to_string(),
            })
        }
    }
}

/// Finalise an active session that has no journal left.
///
/// The block may well be healthy (the journal is gone after a good commit), so
/// this publishes its real health instead of inventing a transaction. It never
/// creates or deletes rollback material.
fn finalize_without_journal(session: &str) -> io::Result<FinalizeOutcome> {
    match SessionState::read_strict()? {
        Some(state) if state.session_id == session && state.unlock_at <= now_secs() => {
            // The deadline has passed: lift the block (hosts first) instead of
            // leaving it behind with nobody to restore it.
            if rollback_if_session_matches_inner(session)? {
                Ok(FinalizeOutcome::ExpiredCleared {
                    session: session.to_string(),
                })
            } else {
                Ok(FinalizeOutcome::Superseded)
            }
        }
        Some(state) if state.session_id == session && state.unlock_at > now_secs() => {
            let ready = watcher_is_ready(session);
            publish_status(&state, false, ready, !ready)?;
            if ready {
                Ok(FinalizeOutcome::AlreadyCommitted {
                    cleanup_warnings: Vec::new(),
                })
            } else {
                Ok(FinalizeOutcome::RecoveryPending {
                    session: session.to_string(),
                    reason: "the committed session has no live watcher".to_string(),
                })
            }
        }
        Some(_) => Ok(FinalizeOutcome::Superseded),
        None => Ok(FinalizeOutcome::Rejected {
            reason: "no session and no transaction journal".to_string(),
        }),
    }
}

fn finalize_before_commit(
    session: &str,
    journal: &TransactionJournal,
) -> io::Result<FinalizeOutcome> {
    if !watcher_is_ready(session) {
        return Ok(FinalizeOutcome::RecoveryPending {
            session: session.to_string(),
            reason: "no live watcher has claimed this session".to_string(),
        });
    }
    // The authoritative record must still be this session, and it must still be
    // worth committing: a newer block may have replaced it while this helper
    // waited for readiness.
    match SessionState::read_strict()? {
        Some(state) if state.session_id == session => {
            if state.unlock_at <= now_secs() {
                return Ok(FinalizeOutcome::Rejected {
                    reason: "the session expired before it could be committed".to_string(),
                });
            }
        }
        _ => return Ok(FinalizeOutcome::Superseded),
    }

    // Pre-commit: a failure here leaves every rollback file in place.
    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_FAIL_COMMIT_STATUS").is_some() {
        return Err(io::Error::other("injected status publication failure"));
    }
    publish_status(&journal.next_state, false, true, false)?;

    // Durable commit point.
    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_FAIL_COMMIT_MARKER").is_some() {
        return Err(io::Error::other("injected commit-marker failure"));
    }
    update_journal_stage(TxStage::Committed)?;

    let cleanup_warnings = finish_committed_cleanup(session);
    record_cleanup_result(&cleanup_warnings);
    Ok(FinalizeOutcome::Committed { cleanup_warnings })
}

/// Finish the idempotent cleanup of a committed transaction.
///
/// Never fails and never rolls anything back: the block is already durable. Each
/// problem is returned so the caller can keep it visible.
fn finish_committed_cleanup(session: &str) -> Vec<String> {
    let mut warnings: Vec<String> = Vec::new();
    if fs::read_to_string(paths::watcher_pending_path())
        .map(|value| value.trim() == session)
        .unwrap_or(false)
    {
        #[cfg(all(debug_assertions, feature = "test-overrides"))]
        let injected_marker_failure = std::env::var_os("BLOCKER_FAIL_PENDING_MARKER").is_some();
        #[cfg(not(all(debug_assertions, feature = "test-overrides")))]
        let injected_marker_failure = false;

        if injected_marker_failure {
            warnings.push("injected pending-watcher marker removal failure".to_string());
        } else {
            match fs::remove_file(paths::watcher_pending_path()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => warnings.push(format!(
                    "The pending-watcher marker could not be cleared: {error}"
                )),
            }
        }
    }

    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    let injected_cleanup_failure = std::env::var_os("BLOCKER_FAIL_JOURNAL_CLEANUP").is_some();
    #[cfg(not(all(debug_assertions, feature = "test-overrides")))]
    let injected_cleanup_failure = false;

    if injected_cleanup_failure {
        warnings.push("injected transaction-journal cleanup failure".to_string());
    } else if let Err(error) = clear_transaction_files() {
        warnings.push(error.to_string());
    }
    warnings
}

/// Keep a cleanup problem visible without claiming the block is unhealthy.
fn record_cleanup_result(warnings: &[String]) {
    if warnings.is_empty() {
        clear_recovery_error();
    } else {
        record_recovery_error(&warnings.join("; "));
    }
}

/// Finish an already-committed transaction: verify the watcher, lift an expired
/// block before deleting anything, and never roll the session back.
fn finalize_committed(session: &str) -> io::Result<FinalizeOutcome> {
    let state = match SessionState::read_strict()? {
        Some(state) if state.session_id == session => state,
        Some(_) => return Ok(FinalizeOutcome::Superseded),
        None => {
            // No authoritative session left: the journal is only leftover
            // material, so cleaning it up cannot undo a block.
            let cleanup_warnings = finish_committed_cleanup(session);
            record_cleanup_result(&cleanup_warnings);
            return Ok(FinalizeOutcome::ExpiredCleared {
                session: session.to_string(),
            });
        }
    };

    if state.unlock_at <= now_secs() {
        // The deadline passed. The hosts file is restored and verified before the
        // session, status and journal records are removed.
        let lifted = rollback_if_session_matches_inner(session)?;
        return Ok(if lifted {
            FinalizeOutcome::ExpiredCleared {
                session: session.to_string(),
            }
        } else {
            FinalizeOutcome::Superseded
        });
    }

    if !watcher_is_ready(session) {
        // The block is real but nothing will lift it: keep the journal and ask
        // for the watcher to be restored, instead of publishing ready=true.
        crate::hosts::write_private_file(&paths::watcher_pending_path(), session.as_bytes())?;
        publish_status(&state, true, false, true)?;
        return Ok(FinalizeOutcome::RecoveryPending {
            session: session.to_string(),
            reason: "the committed session has no live watcher".to_string(),
        });
    }

    // Status first: a display problem must not delete the record it describes.
    publish_status(&state, false, true, false)?;
    let cleanup_warnings = finish_committed_cleanup(session);
    record_cleanup_result(&cleanup_warnings);
    Ok(FinalizeOutcome::AlreadyCommitted { cleanup_warnings })
}

/// Boolean view of [`finalize_transaction_detailed`].
///
/// `true` means the requested session is committed and not pending. Callers that
/// must report pending recovery use the detailed form.
pub fn finalize_transaction(session: &str) -> io::Result<bool> {
    Ok(finalize_transaction_detailed(session)?.is_committed())
}

/// Detailed result of a rollback, so the caller can report exactly what state
/// the previous session was left in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackOutcome {
    pub rolled_back: bool,
    /// Previous session restored and still counting down, if any.
    pub previous_session: Option<String>,
    /// What the rollback achieved, including recovery that is still pending.
    pub recovery: RecoveryOutcome,
    /// Non-fatal cleanup problems that must stay visible as recovery
    /// information (for example an orphaned backup).
    pub warnings: Vec<String>,
}

/// The single decision about whether a retained journal may be rolled back for
/// `session`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RollbackPermission {
    /// The journal describes this session and has not passed the commit point.
    Allowed,
    /// The rollback already happened; only its file cleanup remains.
    CleanupOnly,
    /// Nothing may be mutated.
    Refused(RollbackRefusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RollbackRefusal {
    /// The journal belongs to another transaction.
    OtherTransaction,
    /// The transaction passed its durable commit point.
    AlreadyCommitted,
}

impl RollbackRefusal {
    fn reason(self, session: &str) -> String {
        match self {
            RollbackRefusal::OtherTransaction => format!(
                "The transaction journal belongs to a different session; {session} was not rolled back."
            ),
            RollbackRefusal::AlreadyCommitted => format!(
                "The transaction for session {session} reached its commit point; a committed block is never rolled back."
            ),
        }
    }
}

/// The only place that decides whether a journal may be rolled back.
///
/// The match over [`TxStage`] is exhaustive on purpose: a new stage must be
/// given an explicit decision here instead of inheriting one by accident. The
/// durable commit point is `Committed`; every earlier stage is still reversible.
fn rollback_permission(journal: &TransactionJournal, session: &str) -> RollbackPermission {
    match journal.stage {
        TxStage::Prepared
        | TxStage::HostsWritten
        | TxStage::StateCommitted
        | TxStage::AwaitingWatcher => {
            if journal.next_state.id() == session {
                RollbackPermission::Allowed
            } else {
                RollbackPermission::Refused(RollbackRefusal::OtherTransaction)
            }
        }
        TxStage::Committed => RollbackPermission::Refused(RollbackRefusal::AlreadyCommitted),
        TxStage::RolledBack => RollbackPermission::CleanupOnly,
    }
}

fn no_rollback(warnings: Vec<String>) -> RollbackOutcome {
    RollbackOutcome {
        rolled_back: false,
        previous_session: None,
        recovery: RecoveryOutcome::NothingToRollBack,
        warnings,
    }
}

fn rolled_back_outcome(result: Result<RolledBack, RollbackFailure>) -> RollbackOutcome {
    match result {
        Ok(rolled_back) => {
            let (previous_session, recovery) = match &rolled_back.state {
                RolledBackState::Restored(id) => (
                    Some(id.clone()),
                    RecoveryOutcome::RolledBack {
                        session: id.clone(),
                    },
                ),
                RolledBackState::ExpiredCleared => (None, RecoveryOutcome::ExpiredSessionCleared),
                RolledBackState::Nothing => (None, RecoveryOutcome::NothingToRollBack),
            };
            RollbackOutcome {
                rolled_back: true,
                previous_session,
                recovery,
                warnings: rolled_back.warnings,
            }
        }
        Err(RollbackFailure::Conflict(reason)) => RollbackOutcome {
            rolled_back: false,
            previous_session: None,
            recovery: RecoveryOutcome::RecoveryConflict { reason },
            warnings: Vec::new(),
        },
        Err(RollbackFailure::Failed(reason)) => RollbackOutcome {
            rolled_back: false,
            previous_session: None,
            recovery: RecoveryOutcome::RollbackFailed { reason },
            warnings: Vec::new(),
        },
    }
}

/// Roll back a transaction of `session` that never reached its commit point.
///
/// The journal is read once, under the exclusive lock, and a read error reaches
/// the caller: a journal that cannot be read is never treated as "no
/// transaction". Whether the journal may be rolled back is decided in exactly
/// one place, so a retained journal cannot undo a committed session.
pub fn rollback_transaction_for_session_detailed(session: &str) -> io::Result<RollbackOutcome> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    let Some(journal) = load_journal()? else {
        return Ok(no_rollback(Vec::new()));
    };
    match rollback_permission(&journal, session) {
        RollbackPermission::Allowed => Ok(rolled_back_outcome(abort_transaction_locked())),
        RollbackPermission::CleanupOnly => {
            let mut warnings = Vec::new();
            if let Err(error) = clear_transaction_files() {
                warnings.push(error.to_string());
            }
            Ok(no_rollback(warnings))
        }
        RollbackPermission::Refused(refusal) => Ok(no_rollback(vec![refusal.reason(session)])),
    }
}

/// Boolean convenience wrapper around
/// [`rollback_transaction_for_session_detailed`].
pub fn rollback_transaction_for_session(session: &str) -> io::Result<bool> {
    Ok(rollback_transaction_for_session_detailed(session)?.rolled_back)
}

/// Roll back a failed replacement and restore the previous session's ability to
/// expire automatically, including restarting its watcher if needed.
///
/// This is the shared watcher-aware rollback used by the CLI and the desktop
/// helper; nothing about it is test-specific. The caller injects the launcher
/// that starts *its own* watcher command line, and the result says exactly what
/// happened — "restored" is never reported unless the restored watcher is live.
pub fn rollback_and_restore_watcher(
    session: &str,
    launcher: &dyn WatcherLauncher,
) -> io::Result<RollbackOutcome> {
    rollback_and_restore_watcher_with_timeout(session, launcher, READY_TIMEOUT)
}

/// Same as [`rollback_and_restore_watcher`] with an explicit readiness bound.
///
/// Production uses [`READY_TIMEOUT`]; tests use a short bound to exercise the
/// timeout path without waiting ten seconds.
pub fn rollback_and_restore_watcher_with_timeout(
    session: &str,
    launcher: &dyn WatcherLauncher,
    ready_timeout: Duration,
) -> io::Result<RollbackOutcome> {
    let outcome = rollback_transaction_for_session_detailed(session)?;
    if !outcome.rolled_back {
        return Ok(outcome);
    }
    let Some(previous) = outcome.previous_session.clone() else {
        // No previous session to restore: there was none, or it had already
        // expired and was removed by the rollback.
        return Ok(outcome);
    };

    let warnings = outcome.warnings.clone();
    let watcher_restarted = if watcher_is_ready(&previous) {
        false
    } else {
        match launcher.spawn(&previous) {
            Ok(()) if wait_for_watcher_ready(&previous, ready_timeout) => true,
            Ok(()) => {
                return Ok(recovery_pending(
                    outcome,
                    &previous,
                    format!(
                        "its watcher did not confirm readiness within {}s (started {})",
                        ready_timeout.as_secs(),
                        describe_launcher(launcher, &previous)
                    ),
                ));
            }
            Err(error) => {
                return Ok(recovery_pending(
                    outcome,
                    &previous,
                    format!(
                        "its watcher could not be started ({error}; expected {})",
                        describe_launcher(launcher, &previous)
                    ),
                ));
            }
        }
    };

    // Republish the readable status. There is no transaction to finalise: the
    // rollback already removed the replacement's journal, and the restored
    // session has none of its own.
    match publish_restored_session_status(&previous, true, false, &warnings) {
        Ok(true) => {}
        Ok(false) => {
            // A newer session replaced the block while this rollback ran. Its
            // status is the correct one, so it is left untouched.
            record_recovery_error(&format!(
                "Session {previous} was restored by the rollback, but another session now owns the block; its status was left alone."
            ));
        }
        Err(error) => {
            return Ok(recovery_pending(
                outcome,
                &previous,
                format!("its status could not be published ({error})"),
            ));
        }
    }

    Ok(RollbackOutcome {
        recovery: RecoveryOutcome::Restored {
            session: previous,
            watcher_restarted,
        },
        ..outcome
    })
}

/// Describe the exact command that should have started a watcher.
fn describe_launcher(launcher: &dyn WatcherLauncher, session: &str) -> String {
    let (exe, args) = launcher.command_line(session);
    format!("{} {}", exe.display(), args.join(" "))
}

/// Report a rollback that left the previous session armed but without a verified
/// watcher: the session stays authoritative, the missing automatic expiry is
/// recorded, and the GUI is told recovery is required.
fn recovery_pending(
    mut outcome: RollbackOutcome,
    session: &str,
    reason: String,
) -> RollbackOutcome {
    let message = format!(
        "Session {session} is still armed, but its automatic unlock is not running: {reason}. Restart Blocker (or run its resume command) so the block lifts on time."
    );
    record_recovery_error(&message);
    if let Err(error) = publish_restored_session_status(session, false, true, &[]) {
        record_recovery_error(&format!(
            "Session {session} is still armed without automatic recovery, and its status could not be published ({error})."
        ));
    }
    outcome.recovery = RecoveryOutcome::RestoredRecoveryPending {
        session: session.to_string(),
        reason,
    };
    outcome
}

/// Republish the readable status for a session a rollback just restored.
///
/// Deliberately not `finalize_transaction`: rolling back deleted the
/// replacement's journal, and the restored session has no journal of its own.
/// Creating a fake transaction to reuse that path would make recovery treat a
/// completed rollback as an unfinished commit. This only touches `status.json`,
/// and only after confirming under the lock that `session` is still the
/// authoritative one — never a newer, unrelated session.
fn publish_restored_session_status(
    session: &str,
    watcher_ready: bool,
    recovery_required: bool,
    warnings: &[String],
) -> io::Result<bool> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    let Some(state) = SessionState::read_strict()? else {
        return Ok(false);
    };
    if state.session_id != session || state.unlock_at <= now_secs() {
        return Ok(false);
    }
    publish_status(&state, false, watcher_ready, recovery_required)?;
    if !recovery_required {
        clear_recovery_error();
        if !warnings.is_empty() {
            record_recovery_error(&warnings.join("; "));
        }
    }
    Ok(true)
}

/// Readiness record written by a watcher once it has proved it can reach the
/// privileged state and has entered its polling loop.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WatcherReadiness {
    session_id: String,
    pid: u32,
    started_at: u64,
    /// Unique per watcher run. A PID identifies a process, not a watcher: two
    /// watcher threads in one process must still be distinguishable, and a
    /// record left by our own process must not be mistaken for our own claim.
    #[serde(default)]
    token: String,
    /// Boot identity and process start time, so a recycled PID is rejected.
    #[serde(default)]
    boot_id: Option<String>,
    #[serde(default)]
    pid_start: Option<u64>,
}

impl WatcherReadiness {
    fn instance(&self) -> ProcessInstance {
        ProcessInstance {
            boot_id: self.boot_id.clone(),
            start: self.pid_start,
        }
    }

    /// True when the recorded watcher is this process instance and still alive.
    fn is_live(&self) -> bool {
        pid_alive(self.pid) && self.instance().same_instance(&process_instance(self.pid))
    }
}

/// Counter that keeps watcher tokens unique inside one process.
static WATCHER_TOKENS: AtomicU64 = AtomicU64::new(0);

/// A token identifying one watcher run, unique across processes and threads.
fn new_watcher_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let sequence = WATCHER_TOKENS.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{sequence}", std::process::id())
}

fn read_watcher_readiness() -> Option<WatcherReadiness> {
    let raw = fs::read_to_string(paths::watcher_ready_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let result = unsafe { libc::kill(pid as i32, 0) };
    if result == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return false;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let mut code: u32 = 0;
    let ok = unsafe { GetExitCodeProcess(handle, &mut code) };
    unsafe { CloseHandle(handle) };
    // STILL_ACTIVE (259) means the process has not exited.
    ok != 0 && code == 259
}

#[cfg(not(any(unix, windows)))]
fn pid_alive(_pid: u32) -> bool {
    false
}

/// True only when the readiness record was written for `session` by a process
/// instance that is still alive.
///
/// A marker left behind by a watcher that exited, by an earlier session, by a
/// previous boot, or by a PID that has since been recycled never satisfies a new
/// request.
pub fn watcher_is_ready(session: &str) -> bool {
    read_watcher_readiness()
        .map(|ready| ready.session_id == session && ready.is_live())
        .unwrap_or(false)
}

/// Result of trying to become the watcher for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ownership {
    /// This watcher now owns the session.
    Claimed,
    /// Another live watcher already owns it.
    AlreadyOwned,
}

/// Claim `session` for this watcher, atomically.
///
/// Must run while the exclusive lock is held: the duplicate check and the
/// readiness write then form one indivisible step, so two watchers starting at
/// the same moment cannot both read "nobody owns this session" — the second one
/// observes the first one's record and exits.
fn claim_watcher_ownership(session: &str, token: &str) -> io::Result<Ownership> {
    if let Some(existing) = read_watcher_readiness()
        && existing.session_id == session
        && existing.token != token
        && existing.is_live()
    {
        return Ok(Ownership::AlreadyOwned);
    }
    mark_watcher_ready_with(session, token)?;
    Ok(Ownership::Claimed)
}

/// Wait until a live watcher for `session` has proved readiness.
pub fn wait_for_watcher_ready(session: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if watcher_is_ready(session) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Test-support stand-in for a watcher's readiness proof.
///
/// Only compiled with `test-overrides`; production code has no way to write a
/// readiness record without running the watcher loop.
#[cfg(feature = "test-overrides")]
#[doc(hidden)]
pub fn mark_watcher_ready_for_tests(session: &str) {
    let _ = mark_watcher_ready(session);
}

#[cfg(feature = "test-overrides")]
fn mark_watcher_ready(session: &str) -> io::Result<()> {
    mark_watcher_ready_with(session, &new_watcher_token())
}

fn mark_watcher_ready_with(session: &str, token: &str) -> io::Result<()> {
    if session.is_empty() {
        return Ok(());
    }
    let instance = process_instance(std::process::id());
    let readiness = WatcherReadiness {
        session_id: session.to_string(),
        pid: std::process::id(),
        started_at: now_secs(),
        token: token.to_string(),
        boot_id: instance.boot_id,
        pid_start: instance.start,
    };
    let content = serde_json::to_vec(&readiness)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    crate::hosts::write_private_file(&paths::watcher_ready_path(), &content)
}

fn clear_watcher_ready(session: &str) -> io::Result<()> {
    let mine = read_watcher_readiness()
        .map(|ready| ready.session_id == session)
        .or_else(|| {
            // Legacy marker: plain session text.
            Some(
                fs::read_to_string(paths::watcher_ready_path())
                    .map(|value| value.trim() == session)
                    .unwrap_or(false),
            )
        })
        .unwrap_or(false);
    if mine {
        match fs::remove_file(paths::watcher_ready_path()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Arming / disarming
// ---------------------------------------------------------------------------

/// Result of an arm request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmOutcome {
    pub session_id: String,
    /// The running session already covered the request; nothing was rewritten.
    pub reused: bool,
}

/// Test-support commit path: arm a block and finalise it as though a watcher
/// had confirmed readiness.
///
/// This exists only under the `test-overrides` feature. Production callers must
/// use [`arm_block_with_deadline`] (or [`arm_block_reusing`]) and call
/// [`finalize_transaction`] only after a real watcher has confirmed readiness;
/// the readiness check inside `finalize_transaction` would reject this shortcut.
#[cfg(feature = "test-overrides")]
pub fn arm_block(seconds: u64, domains: &[String], mode: Mode) -> io::Result<String> {
    let session = arm_block_with_deadline(seconds, None, domains, mode)?;
    mark_watcher_ready(&session)?;
    let committed = finalize_transaction(&session);
    // No real watcher exists in this helper, so do not leave a readiness record
    // that would make a later test watcher look like a duplicate.
    let _ = clear_watcher_ready(&session);
    match committed {
        Ok(true) => Ok(session),
        Ok(false) => {
            let _ = rollback_transaction_for_session(&session);
            Err(io::Error::other(
                "The block transaction could not be committed.",
            ))
        }
        Err(error) => {
            let _ = rollback_transaction_for_session(&session);
            Err(error)
        }
    }
}

/// Arm a block with an optional absolute deadline (unix timestamp).
///
/// A delayed elevation prompt must not extend a scheduled window: the block
/// ends at the exact wall-clock deadline supplied by the scheduler. On success
/// a transaction journal remains until [`finalize_transaction`] is called after
/// the watcher confirms readiness.
pub fn arm_block_with_deadline(
    seconds: u64,
    absolute_deadline: Option<u64>,
    domains: &[String],
    mode: Mode,
) -> io::Result<String> {
    Ok(arm_block_outcome(seconds, absolute_deadline, domains, mode, false)?.session_id)
}

/// Arm a block, but first let the privileged backend decide — under the lock —
/// whether the running session already covers the request.
///
/// This is the only correct place for the reuse-or-replace decision: an
/// unprivileged reuse check is advisory, and another process may replace the
/// session between that check and the write.
pub fn arm_block_reusing(
    seconds: u64,
    absolute_deadline: Option<u64>,
    domains: &[String],
    mode: Mode,
) -> io::Result<ArmOutcome> {
    arm_block_outcome(seconds, absolute_deadline, domains, mode, true)
}

fn arm_block_outcome(
    seconds: u64,
    absolute_deadline: Option<u64>,
    domains: &[String],
    mode: Mode,
    allow_reuse: bool,
) -> io::Result<ArmOutcome> {
    let canonical = canonicalize_domains(domains)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

    if absolute_deadline.is_none() && seconds == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to start a zero-length block.",
        ));
    }

    // One process at a time may change the hosts file or the session state.
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    match recover_interrupted_transaction_locked()? {
        Recovery::AwaitingWatcher(session) => {
            // A committed session is still waiting for its watcher. Replacing it
            // now would destroy the only rollback material for that session.
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "A previous block ({session}) is still being recovered. Restart Blocker so its watcher can be restored, then try again."
                ),
            ));
        }
        Recovery::None | Recovery::RolledBack | Recovery::Committed => {}
    }
    let _ = migrate_legacy_state_locked()?;

    // Re-validate the deadline now that we hold the lock and may have waited.
    let now = now_secs();
    let unlock_at = match absolute_deadline {
        Some(deadline) => {
            if deadline <= now {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Absolute deadline is already in the past.",
                ));
            }
            if deadline > now + MAX_BLOCK_SECONDS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Absolute deadline exceeds the one-year maximum.",
                ));
            }
            deadline
        }
        None => {
            if seconds > MAX_BLOCK_SECONDS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Block duration exceeds the one-year maximum.",
                ));
            }
            now.checked_add(seconds).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Block duration exceeds the maximum allowed time.",
                )
            })?
        }
    };

    if allow_reuse
        && let Some(existing) = existing_block_satisfies_locked(
            unlock_at.saturating_sub(now),
            &canonical,
            mode,
            absolute_deadline,
        )?
    {
        return Ok(ArmOutcome {
            session_id: existing,
            reused: true,
        });
    }

    // Replacing the running session must not defeat the passphrase: otherwise
    // starting a weaker block would be an early stop without the passphrase.
    if let Some(protected) = protected_replacement_locked(unlock_at, &canonical, mode)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "The running block ({protected}) requires the passphrase to stop. A new block cannot shorten it or block less; stop that block first."
            ),
        ));
    }

    let previous = SessionState::read_strict()?;
    let session_id = new_session_id();
    let next_state = SessionState::new(session_id.clone(), unlock_at, mode, canonical.clone());

    begin_transaction(previous, next_state.clone())?;

    // Hosts first: if this fails nothing has been committed, and the journal can
    // restore the previous hosts file, state and domain preferences exactly.
    if let Err(error) = apply(mode, &canonical) {
        if let Err(rollback_error) = abort_transaction_locked() {
            record_recovery_error(&format!(
                "Block write failed ({error}) and rollback also failed: {rollback_error}"
            ));
        }
        return Err(error);
    }

    // Deterministic fault injection (test builds only): simulate another process
    // editing the hosts file between our write and a later rollback.
    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_INJECT_EXTERNAL_HOSTS_EDIT").is_some() {
        let current = fs::read_to_string(paths::hosts_path())?;
        fs::write(
            paths::hosts_path(),
            format!("{current}10.0.0.7 external.example\n"),
        )?;
    }

    if let Err(error) = update_journal_stage(TxStage::HostsWritten) {
        let _ = abort_transaction_locked();
        return Err(error);
    }

    // Deterministic fault injection for the failure paths, available only in
    // debug test builds behind `test-overrides`. This lets the regression suite
    // prove that a hosts write followed by a failed state commit restores the
    // previous session instead of leaving orphaned hosts entries.
    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_FAIL_SESSION_COMMIT").is_some() {
        let _ = abort_transaction_locked();
        return Err(io::Error::other("injected session-state commit failure"));
    }

    // Commit the session state. A failure here restores the previous hosts file
    // and session instead of leaving the previous metadata with no entries.
    if let Err(error) = next_state.write_atomic() {
        if let Err(rollback_error) = abort_transaction_locked() {
            record_recovery_error(&format!(
                "Session state write failed ({error}) and rollback also failed: {rollback_error}"
            ));
        }
        return Err(error);
    }

    if let Err(error) = update_journal_stage(TxStage::StateCommitted) {
        let _ = abort_transaction_locked();
        return Err(error);
    }
    if let Err(error) = update_journal_stage(TxStage::AwaitingWatcher) {
        let _ = abort_transaction_locked();
        return Err(error);
    }

    // The session is durable; publish it for the unprivileged GUI with the
    // pending flag set so a crash in this window is not mistaken for "idle".
    if let Err(error) = publish_status(&next_state, true, watcher_is_ready(&session_id), false) {
        let _ = abort_transaction_locked();
        return Err(io::Error::other(format!(
            "Could not publish the session status: {error}"
        )));
    }

    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_FAIL_BEFORE_WATCHER").is_some() {
        let _ = abort_transaction_locked();
        return Err(io::Error::other("injected watcher-startup failure"));
    }

    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_FAIL_WATCHER_SPAWN").is_some() {
        // This fault injection leaves the transaction journal intact so that
        // the previous watcher can observe the new session ID and terminate.
        // It does NOT call abort_transaction_locked.
        return Err(io::Error::other("injected watcher-spawn failure"));
    }

    clear_recovery_error();
    Ok(ArmOutcome {
        session_id,
        reused: false,
    })
}

/// Privileged reuse test: the running session must cover the request in mode,
/// canonical domain set and deadline.
///
/// For a schedule or a pomodoro phase the caller supplies the absolute deadline
/// of the window it is blocking for, and the session has to end with that
/// window. Reusing a session that ended earlier would shorten the window;
/// reusing one that ends later would keep blocking past it — into a break, or
/// past the end of a schedule — so only a session ending at the same instant is
/// reusable.
fn existing_block_satisfies_locked(
    requested_seconds: u64,
    requested_domains: &[String],
    requested_mode: Mode,
    absolute_deadline: Option<u64>,
) -> io::Result<Option<String>> {
    if !crate::hosts::is_blocked() {
        return Ok(None);
    }
    let Some(state) = SessionState::read_strict()? else {
        return Ok(None);
    };
    // A session is reusable only while it is healthy. Reusing a session whose
    // watcher died, or whose recovery is outstanding, would report success for a
    // block that nothing will lift — so let the caller replace it with a fresh
    // session (and a fresh watcher) instead.
    if !watcher_is_ready(&state.session_id) || recovery_error().is_some() {
        return Ok(None);
    }
    let now = now_secs();
    if state.unlock_at <= now || state.mode != requested_mode {
        return Ok(None);
    }
    let mut current_domains = state.domains.clone();
    current_domains.sort();
    current_domains.dedup();
    if current_domains != requested_domains {
        return Ok(None);
    }
    let covers = match absolute_deadline {
        // Two seconds of slack absorbs the rounding between the caller's
        // millisecond clock and the whole-second deadline stored here.
        Some(deadline) => state.unlock_at.abs_diff(deadline) <= 2,
        None => state.unlock_at.saturating_sub(now) >= requested_seconds,
    };
    if covers {
        Ok(Some(state.session_id))
    } else {
        Ok(None)
    }
}

/// Refuse to replace a session the user protected with the passphrase.
///
/// `require_passphrase` is what makes stopping a block early need the
/// passphrase. If a new request could replace that session, starting a weaker
/// block would lift the block without ever asking for the passphrase, so a
/// replacement is allowed only when it is at least as strict as what it
/// replaces: same mode, the whole remaining time covered, and at least the same
/// sites blocked.
fn protected_replacement_locked(
    unlock_at: u64,
    requested_domains: &[String],
    requested_mode: Mode,
) -> io::Result<Option<String>> {
    if !passphrase_required() {
        return Ok(None);
    }
    let Some(state) = SessionState::read_strict()? else {
        return Ok(None);
    };
    let now = now_secs();
    if state.unlock_at <= now {
        // Nothing is being protected any more; an expired session is not a
        // block to preserve.
        return Ok(None);
    }
    let mut current = state.domains.clone();
    current.sort();
    current.dedup();
    if state.mode == requested_mode && unlock_at >= state.unlock_at {
        let at_least_as_strict = match requested_mode {
            // Blacklist: the new block must still block every site blocked now.
            Mode::Blacklist => current
                .iter()
                .all(|domain| requested_domains.contains(domain)),
            // Whitelist: the new block must allow no site it does not allow now.
            Mode::Whitelist => requested_domains
                .iter()
                .all(|domain| current.contains(domain)),
        };
        if at_least_as_strict {
            return Ok(None);
        }
    }
    Ok(Some(state.session_id))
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
    // Resolve the session before deleting the records that name it, so only its
    // own watcher markers are cleared.
    let session = SessionState::read()
        .map(|state| state.session_id)
        .unwrap_or_else(|| session_view().session_id);

    clean_block()?;
    SessionState::remove_atomic()?;
    clear_transaction_files()?;
    clear_watcher_markers(&session);
    remove_published_status()?;
    clear_recovery_error();
    clear_focus_page_warning();
    Ok(())
}

/// Lift the block: restore hosts and forget the timestamp and session.
///
/// An interrupted transaction is completed by disarming: the user explicitly
/// asked for the block to end, so restoring the previous session would be the
/// wrong outcome.
pub fn disarm_block() -> io::Result<()> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    let _ = recover_interrupted_transaction_locked()?;
    disarm_locked()
}

/// Verify the passphrase and lift the block under a single lock acquisition, so
/// another process cannot change the session between the check and the act.
pub fn check_passphrase_and_disarm(typed: u64) -> Result<(), String> {
    check_passphrase_and_disarm_for(None, typed)
}

/// Same as [`check_passphrase_and_disarm`], but confined to the session the
/// caller was looking at. A stale elevation request therefore cannot clear a
/// different, newer block.
pub fn check_passphrase_and_disarm_for(
    expected_session: Option<&str>,
    typed: u64,
) -> Result<(), String> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT).map_err(|error| error.to_string())?;
    let _ = recover_interrupted_transaction_locked().map_err(|error| error.to_string())?;

    if let Some(expected) = expected_session {
        match SessionState::read_strict().map_err(|error| error.to_string())? {
            Some(state) if state.session_id == expected => {}
            Some(_) => {
                return Err(
                    "The running block changed while you were unlocking; nothing was stopped."
                        .to_string(),
                );
            }
            None => return Err("That block is no longer active.".to_string()),
        }
    }

    check_passphrase_locked(typed)?;
    disarm_locked().map_err(|error| error.to_string())
}

/// Rollback the block ONLY if the current session matches the expected session
/// ID. This prevents a stale watcher or failed replacement from disarming a
/// newer session. The session comparison and rollback execute under one lock.
fn rollback_if_session_matches_inner(expected_session_id: &str) -> io::Result<bool> {
    let current = SessionState::read_strict()?;

    match current {
        Some(state) if state.session_id == expected_session_id => {
            clean_block()?;
            SessionState::remove_atomic()?;
            clear_transaction_files()?;
            clear_watcher_markers(&state.session_id);
            remove_published_status()?;
            clear_recovery_error();
            Ok(true)
        }
        Some(_) => Ok(false),
        None => {
            // Missing metadata: this watcher's session is not the authoritative
            // one any more. It clears only its own marker.
            clear_watcher_ready(expected_session_id)?;
            Ok(false)
        }
    }
}

/// Rollback the block ONLY if the current session matches the expected session
/// ID. Public wrapper that takes the exclusive lock.
pub fn rollback_if_session_matches(expected_session_id: &str) -> io::Result<bool> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    rollback_if_session_matches_inner(expected_session_id)
}

/// Check if an existing active block satisfies the requested configuration.
/// Returns the remaining seconds if the existing block can be reused.
///
/// The comparison is strict: the actual hosts file must be blocked, and the
/// mode, canonical domain set and remaining duration must all cover the request.
/// Advisory reuse check for the unprivileged desktop process.
///
/// It reads only the public status snapshot and the (world-readable) hosts file:
/// it never opens the root-owned lock for writing, so asking this question does
/// not trigger an elevation prompt. The value returned is advisory — the
/// privileged backend repeats the comparison under the lock in
/// [`arm_block_reusing`] before it decides to reuse or replace.
///
/// An unreadable or corrupted status record is never reported as reusable.
pub fn existing_block_satisfies(
    requested_seconds: u64,
    requested_domains: &[String],
    requested_mode: Mode,
) -> Option<u64> {
    let view = session_view();
    if view.phase != SessionPhase::Active {
        return None;
    }
    // Reuse is only advertised for a healthy session; the privileged check
    // repeats this against the live watcher record.
    if !view.watcher_ready || view.recovery_required {
        return None;
    }
    if !crate::hosts::is_blocked() {
        return None;
    }
    if view.mode != requested_mode {
        return None;
    }

    let requested = canonicalize_domains(requested_domains).ok()?;
    let mut current_domains = view.domains.clone();
    current_domains.sort();
    current_domains.dedup();
    if current_domains != requested {
        return None;
    }

    if view.remaining >= requested_seconds {
        Some(view.remaining)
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

pub(crate) fn record_recovery_error(message: &str) {
    // The GUI must be able to show this: a recovery error written `0600` by the
    // root-owned helper is invisible to the desktop process, which is why
    // failures used to disappear. The message contains no secrets.
    let _ = paths::ensure_state_dir();
    let _ =
        crate::hosts::write_public_file(paths::recovery_error_path().as_path(), message.as_bytes());
}

pub(crate) fn clear_recovery_error() {
    let _ = fs::remove_file(paths::recovery_error_path());
}

/// Non-critical focus-page warning (e.g. port 80 is busy). Deliberately kept in
/// its own file: a failed listener must never hide a hosts-restoration error.
pub(crate) fn record_focus_page_warning(message: &str) {
    let _ = paths::ensure_state_dir();
    let _ = crate::hosts::write_public_file(
        paths::focus_page_error_path().as_path(),
        message.as_bytes(),
    );
}

pub(crate) fn clear_focus_page_warning() {
    let _ = fs::remove_file(paths::focus_page_error_path());
}

/// Last focus-page warning, if the listener could not start.
pub fn focus_page_error() -> Option<String> {
    fs::read_to_string(paths::focus_page_error_path())
        .ok()
        .map(|raw| raw.trim().to_string())
        .filter(|message| !message.is_empty())
}

/// Drop every record of the current session while the caller already holds the
/// exclusive lock.
///
/// Used by repair and backup restoration: an old transaction journal must not be
/// able to reapply a block that the user has just repaired away.
pub(crate) fn discard_session_state_locked() -> io::Result<()> {
    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_FAIL_RESTORE").is_some() {
        return Err(io::Error::other("injected session removal failure"));
    }
    let session = SessionState::read()
        .map(|state| state.session_id)
        .unwrap_or_else(|| session_view().session_id);
    SessionState::remove_atomic()?;
    clear_transaction_files()?;
    clear_watcher_markers(&session);
    remove_published_status()?;
    clear_recovery_error();
    clear_focus_page_warning();
    Ok(())
}

/// Emergency stop for when the app misbehaves: restore the hosts file first (so
/// nothing stays blocked even if the kill below misfires), then stop the desktop
/// app. The watcher sees the missing deadline and exits by itself.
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
    let Some(pgrep) = trusted_command("pgrep") else {
        return false;
    };
    let Some(kill) = trusted_command("kill") else {
        return false;
    };
    for name in ["blocker-desktop", "Blocker"] {
        let Ok(output) = Command::new(&pgrep).args(["-x", name]).output() else {
            continue;
        };
        for pid in String::from_utf8_lossy(&output.stdout).split_whitespace() {
            if pid == me {
                continue;
            }
            if matches!(Command::new(&kill).arg(pid).status(), Ok(status) if status.success()) {
                hit = true;
            }
        }
    }
    hit
}

/// Consolidated trusted command resolution. Delegates to the hosts module's
/// implementation which handles both Unix and Windows system directories.
pub(crate) fn trusted_command(name: &str) -> Option<PathBuf> {
    crate::hosts::trusted_command(name)
}

#[cfg(windows)]
fn stop_desktop_app() -> bool {
    let Some(taskkill) = trusted_command("taskkill") else {
        return false;
    };
    let mut hit = false;
    for image in ["Blocker.exe", "blocker-desktop.exe"] {
        let status = Command::new(&taskkill)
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

/// Start the standalone CLI's detached watcher, telling it exactly which session
/// it belongs to.
///
/// The desktop binary must not use this: its watcher command line is
/// `--elevated wait`, supplied through [`ProcessWatcherLauncher::desktop`].
pub fn spawn_watcher(session_id: &str) -> io::Result<()> {
    ProcessWatcherLauncher::cli().spawn(session_id)
}

/// Start a watcher, confirm it reached its polling loop, and commit.
///
/// Every outcome is handled explicitly: a spawn failure, a readiness timeout, a
/// rejected commit and a pre-commit error each roll the transaction back and
/// report what actually happened, including a rollback that itself failed.
fn start_and_confirm_watcher(session: &str, launcher: &dyn WatcherLauncher) -> io::Result<()> {
    if let Err(error) = launcher.spawn(session) {
        let outcome = rollback_and_restore_watcher(session, launcher)?;
        return Err(io::Error::other(format!(
            "Could not start the unlock watcher ({error}). Rollback: {}.",
            outcome.recovery.describe()
        )));
    }
    if !wait_for_watcher_ready(session, READY_TIMEOUT) {
        let outcome = rollback_and_restore_watcher(session, launcher)?;
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "The unlock watcher did not start. Rollback: {}.",
                outcome.recovery.describe()
            ),
        ));
    }
    match finalize_transaction_detailed(session) {
        Ok(outcome) if outcome.is_committed() => Ok(()),
        // The block is live; only its watcher is missing. Rolling back here would
        // destroy a committed session, so report the pending recovery instead.
        Ok(outcome @ FinalizeOutcome::RecoveryPending { .. }) => {
            Err(io::Error::other(outcome.describe()))
        }
        // Another session owns the block: leave it alone and say so.
        Ok(outcome @ FinalizeOutcome::Superseded) => Err(io::Error::other(outcome.describe())),
        Ok(rejected) => {
            let outcome = rollback_and_restore_watcher(session, launcher)?;
            Err(io::Error::other(format!(
                "{}. Rollback: {}.",
                rejected.describe(),
                outcome.recovery.describe()
            )))
        }
        Err(error) => {
            let outcome = rollback_and_restore_watcher(session, launcher)?;
            Err(io::Error::other(format!(
                "Could not commit the block ({error}). Rollback: {}.",
                outcome.recovery.describe()
            )))
        }
    }
}

/// CLI entry point: block for a duration and start the detached watcher.
pub fn set_block(amount: u64, unit: Unit, mode: Mode) {
    let seconds = match duration_seconds(amount, unit) {
        Ok(seconds) => seconds,
        Err(error) => {
            eprintln!("Could not start the block: {}", error);
            std::process::exit(1);
        }
    };

    let session = match arm_block_with_deadline(seconds, None, &crate::hosts::load_domains(), mode)
    {
        Ok(session) => session,
        Err(error) => {
            eprintln!("Could not start the block: {}", error);
            eprintln!("Try running this command with elevated rights (sudo on Linux/macOS).");
            std::process::exit(1);
        }
    };

    let launcher = ProcessWatcherLauncher::cli();
    if let Err(error) = start_and_confirm_watcher(&session, &launcher) {
        eprintln!("Could not start the auto-unlock watcher: {}", error);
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

/// Result of a controlled watcher run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchOutcome {
    /// The deadline passed and the block was lifted (or a newer session owns it).
    Finished,
    /// The caller asked the watcher to stop.
    Stopped,
    /// The caller's runtime bound elapsed.
    TimedOut,
}

/// Stop handle for a watcher (and its focus-page server).
#[derive(Clone)]
pub struct WatcherControl {
    pub stop: Arc<AtomicBool>,
    pub max_runtime: Option<Duration>,
    /// Whether this watcher should serve the focus page on port 80. Tests turn
    /// this off so no automated run can bind a real privileged port.
    pub serve_focus_page: bool,
}

impl WatcherControl {
    pub fn new(max_runtime: Option<Duration>) -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            max_runtime,
            serve_focus_page: true,
        }
    }

    /// A watcher that restores the block but does not open a listener.
    pub fn without_focus_page(max_runtime: Option<Duration>) -> Self {
        Self {
            serve_focus_page: false,
            ..Self::new(max_runtime)
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Background watcher that lifts the block at the wall-clock unlock time.
///
/// The session ID is passed in by whoever armed the block. The session check
/// and the restore both happen under the exclusive lock, so a delayed watcher
/// can never adopt a newer session or race a manual unblock. Corrupted state is
/// retried and reported instead of silently ending the watcher.
pub fn wait_unlock(expected_session: Option<String>) {
    let control = WatcherControl::new(None);
    let _ = wait_unlock_controlled(expected_session, control);
}

/// Controlled watcher used by tests: it is guaranteed to return once `stop` is
/// set or `max_runtime` elapses, so a test can prove termination deterministically.
pub fn wait_unlock_controlled(
    expected_session: Option<String>,
    control: WatcherControl,
) -> WatchOutcome {
    let my_session = expected_session
        .or_else(|| SessionState::read().map(|s| s.session_id))
        .unwrap_or_default();

    let started = Instant::now();
    let mut servers_started = false;
    // Ownership is claimed exactly once, while the exclusive lock is held. The
    // duplicate check cannot happen before the lock: two watchers starting
    // together would both observe "nobody owns this session".
    let token = new_watcher_token();
    let mut claimed = my_session.is_empty();
    let server_stop = Arc::new(AtomicBool::new(false));

    let outcome = loop {
        if control.stop.load(Ordering::SeqCst) {
            break WatchOutcome::Stopped;
        }
        if let Some(limit) = control.max_runtime
            && started.elapsed() >= limit
        {
            break WatchOutcome::TimedOut;
        }

        let mut finished = false;
        let mut retrying = false;

        match ExclusiveLock::acquire(LOCK_TIMEOUT) {
            Err(error) => {
                record_recovery_error(&format!("Could not lock the Blocker state: {error}"));
                retrying = true;
            }
            Ok(_guard) => {
                match SessionState::classify() {
                    SessionRead::Missing => {
                        if crate::hosts::is_blocked() {
                            // Never abandon an active hosts block just because its
                            // metadata vanished. Retry and say so until the user
                            // repairs or stops it.
                            record_recovery_error(
                                "The session metadata is missing while the hosts file is still blocked. Run `blocker repair` (or stop the block) to recover; the watcher is retrying.",
                            );
                            retrying = true;
                        } else {
                            // Legitimately disarmed: nothing left to lift.
                            finished = true;
                        }
                    }
                    SessionRead::Active(state) | SessionRead::Expired(state) => {
                        if !my_session.is_empty() && state.session_id != my_session {
                            // A newer session owns the block now; leave it alone.
                            finished = true;
                        } else {
                            if !claimed {
                                match claim_watcher_ownership(&my_session, &token) {
                                    Ok(Ownership::Claimed) => claimed = true,
                                    Ok(Ownership::AlreadyOwned) => {
                                        // Another live watcher owns this session;
                                        // a second one would race it on the
                                        // restore.
                                        break WatchOutcome::Stopped;
                                    }
                                    Err(error) => {
                                        record_recovery_error(&format!(
                                            "The watcher could not record its readiness: {error}"
                                        ));
                                        retrying = true;
                                    }
                                }
                            }
                            if state.unlock_at <= now_secs() {
                                match rollback_if_session_matches_inner(&my_session) {
                                    Ok(_) => finished = true,
                                    Err(error) => {
                                        record_recovery_error(&format!(
                                            "The block could not be lifted: {error}"
                                        ));
                                        retrying = true;
                                    }
                                }
                            }
                        }
                    }
                    SessionRead::Corrupted(reason) => {
                        record_recovery_error(&format!(
                            "Session state is corrupted ({reason}); blocking remains active and recovery is retrying."
                        ));
                        retrying = true;
                    }
                    SessionRead::UnsupportedVersion(version) => {
                        record_recovery_error(&format!(
                            "Session state version {version} is unsupported; recovery is retrying."
                        ));
                        retrying = true;
                    }
                    SessionRead::Unreadable(reason) => {
                        record_recovery_error(&format!(
                            "Session state is unreadable ({reason}); recovery is retrying."
                        ));
                        retrying = true;
                    }
                }
            }
        }

        if finished {
            break WatchOutcome::Finished;
        }

        if !servers_started && control.serve_focus_page {
            crate::server::ensure_certs();
            let stop = server_stop.clone();
            let session = my_session.clone();
            crate::server::start_block_servers_controlled(stop, session);
            servers_started = true;
        }

        let sleep_for = if retrying {
            RECOVERY_RETRY
        } else {
            WATCH_INTERVAL
        };
        let _ = sleep_interruptible(&control.stop, sleep_for);
    };

    server_stop.store(true, Ordering::SeqCst);
    // Only the owner clears the record: a rejected duplicate must not delete the
    // live watcher's marker.
    if claimed {
        let _ = clear_watcher_ready(&my_session);
    }
    outcome
}

fn sleep_interruptible(stop: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !stop.load(Ordering::SeqCst)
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
            if let Some(state) = SessionState::read() {
                println!("Session: {}", state.session_id);
                println!("Mode: {}", state.mode.as_str());
                println!("Domains: {}", state.domains.len());
            }
        }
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
            if let Err(error) = check_passphrase_and_disarm(u64::from(count)) {
                eprintln!("Could not unblock: {}", error);
            }
            break;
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
        assert!(!needs_more_keystrokes(false, true, 100, 0));
    }

    #[test]
    fn duration_arithmetic_is_checked() {
        assert_eq!(duration_seconds(2, Unit::Hour).unwrap(), 7200);
        assert_eq!(duration_seconds(30, Unit::Min).unwrap(), 1800);
        assert!(duration_seconds(0, Unit::Min).is_err());
        assert!(duration_seconds(u64::MAX, Unit::Hour).is_err());
        assert!(duration_seconds(365 * 24 + 1, Unit::Hour).is_err());
    }

    #[test]
    fn session_state_round_trips_and_classifies_expiry() {
        let state = SessionState::new(
            "test-session".to_string(),
            now_secs() + 60,
            Mode::Blacklist,
            vec!["example.com".to_string()],
        );
        let json = serde_json::to_string(&state).unwrap();
        let decoded: SessionState = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.session_id, "test-session");
        assert_eq!(decoded.mode, Mode::Blacklist);
        assert!(decoded.unlock_at > now_secs());

        let expired = SessionState::new("old".to_string(), 1, Mode::Whitelist, vec![]);
        assert!(expired.unlock_at <= now_secs());
    }

    #[test]
    fn snapshot_reports_authoritative_fields() {
        let state = SessionState::new(
            "snap".to_string(),
            now_secs() + 300,
            Mode::Whitelist,
            vec!["a.com".to_string()],
        );
        let published = PublicStatus::from_state(&state, false, true, false);
        assert_eq!(published.phase(), SessionPhase::Active);
        assert_eq!(published.mode, Mode::Whitelist);
        assert_eq!(published.domains, vec!["a.com".to_string()]);
        assert!(published.ends_at > now_secs());
        assert!(published.watcher_ready);

        let pending = PublicStatus::from_state(&state, true, false, false);
        assert_eq!(pending.phase(), SessionPhase::Pending);

        let expired = PublicStatus::from_state(
            &SessionState::new("old".to_string(), 1, Mode::Blacklist, vec![]),
            false,
            false,
            false,
        );
        assert_eq!(expired.phase(), SessionPhase::Expired);
    }
}
