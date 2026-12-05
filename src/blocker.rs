use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::hosts::{Mode, apply, canonicalize_domains, clean_block};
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

    fn into_snapshot(self) -> SessionSnapshot {
        let remaining = self.unlock_at.saturating_sub(now_secs());
        SessionSnapshot {
            session_id: self.session_id,
            mode: self.mode,
            domains: self.domains,
            armed_at: self.armed_at,
            ends_at: self.unlock_at,
            remaining,
            active: remaining > 0,
        }
    }

    /// Atomically remove session state and any legacy backup.
    pub(crate) fn remove_atomic() -> io::Result<()> {
        let _ = fs::remove_file(Self::path());
        let _ = fs::remove_file(Self::backup_path());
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

/// Authoritative snapshot of the running session, for the desktop status view.
#[derive(Debug, Clone, Serialize)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub mode: Mode,
    pub domains: Vec<String>,
    pub armed_at: u64,
    pub ends_at: u64,
    pub remaining: u64,
    pub active: bool,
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

/// Read the armed unlock timestamp from the session state, if any.
pub fn armed_until() -> Option<u64> {
    SessionState::read().map(|s| s.unlock_at)
}

/// Seconds left until the block lifts. `None` when nothing is armed.
pub fn remaining_seconds() -> Option<u64> {
    armed_until().map(|at| at.saturating_sub(now_secs()))
}

/// Authoritative snapshot of the current session, if one exists.
pub fn session_snapshot() -> Option<SessionSnapshot> {
    SessionState::read().map(SessionState::into_snapshot)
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
    let _ = migrate_legacy_state();
    let blocked = crate::hosts::is_blocked();

    match SessionState::classify() {
        SessionRead::Active(state) if blocked => {
            let _ = state;
            Pending::Active
        }
        SessionRead::Expired(_) | SessionRead::Corrupted(_) if blocked => Pending::Expired,
        _ => {
            let remaining = remaining_seconds();
            classify(blocked, remaining)
        }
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

/// Persisted mode, so the CLI follows whatever the desktop app last used.
pub fn save_mode(mode: Mode) -> io::Result<()> {
    fs::create_dir_all(paths::state_dir())?;
    crate::hosts::write_private_file(&paths::mode_path(), mode.as_str().as_bytes())
}

pub fn load_mode() -> Mode {
    // If there's an active session, use its mode (authoritative).
    if let Some(state) = SessionState::read()
        && state.unlock_at > now_secs()
    {
        return state.mode;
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
    // cannot be weakened mid-block.
    if remaining_seconds().map(|left| left > 0).unwrap_or(false) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Passphrase settings cannot be changed while a block is active.",
        ));
    }
    fs::create_dir_all(paths::state_dir())?;
    crate::hosts::write_private_file(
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
    if remaining_seconds().map(|left| left > 0).unwrap_or(false) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Passphrase length cannot be changed while a block is active.",
        ));
    }
    fs::create_dir_all(paths::state_dir())?;
    let len = len.clamp(PASSPHRASE_LEN_MIN, PASSPHRASE_LEN_MAX);
    crate::hosts::write_private_file(&paths::passphrase_len_path(), len.to_string().as_bytes())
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

fn clear_transaction_files() {
    for path in [
        paths::transaction_path(),
        paths::transaction_hosts_path(),
        paths::transaction_domains_path(),
    ] {
        let _ = fs::remove_file(path);
    }
}

fn clear_watcher_markers() {
    let _ = fs::remove_file(paths::watcher_ready_path());
    let _ = fs::remove_file(paths::watcher_pending_path());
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

/// Restore the files captured by the journal. Assumes the exclusive lock is
/// already held. On partial failure the journal is kept so the next privileged
/// operation can retry or surface an explicit recovery-required state.
fn abort_transaction_locked() -> io::Result<()> {
    let Some(journal) = load_journal()? else {
        return Ok(());
    };

    let mut failures: Vec<String> = Vec::new();

    if journal.had_previous_hosts {
        match fs::read_to_string(paths::transaction_hosts_path()) {
            Ok(content) => {
                if let Err(error) = crate::hosts::restore_hosts_content(&content) {
                    failures.push(format!("hosts file: {error}"));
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

    match &journal.previous_state {
        Some(previous) => {
            if let Err(error) = previous.write_atomic() {
                failures.push(format!("session state: {error}"));
            }
        }
        None => {
            if let Err(error) = SessionState::remove_atomic() {
                failures.push(format!("remove committed state: {error}"));
            }
        }
    }

    if journal.had_previous_domains {
        match fs::read(paths::transaction_domains_path()) {
            Ok(content) => {
                if let Err(error) =
                    crate::hosts::write_private_file(&paths::domains_path(), &content)
                {
                    failures.push(format!("domain preferences: {error}"));
                }
            }
            Err(error) => failures.push(format!("domain backup: {error}")),
        }
    } else {
        let _ = fs::remove_file(paths::domains_path());
    }

    if failures.is_empty() {
        clear_transaction_files();
        clear_watcher_markers();
        Ok(())
    } else {
        let message = format!(
            "A failed block could not be fully rolled back ({}). The transaction journal was kept for recovery.",
            failures.join("; ")
        );
        record_recovery_error(&message);
        Err(io::Error::other(message))
    }
}

/// Reconcile a transaction left behind by a crash.
///
/// * `Prepared` / `HostsWritten`: the state was never committed, so restore the
///   previous session (or nothing) deterministically.
/// * `StateCommitted` / `AwaitingWatcher`: the new session is durable. Keep it
///   and record that its watcher still needs to be restarted rather than
///   silently discarding the user's active block.
fn recover_interrupted_transaction_locked() -> io::Result<()> {
    let Some(journal) = load_journal()? else {
        return Ok(());
    };
    match journal.stage {
        TxStage::Prepared | TxStage::HostsWritten => abort_transaction_locked(),
        TxStage::StateCommitted | TxStage::AwaitingWatcher => {
            crate::hosts::write_private_file(
                &paths::watcher_pending_path(),
                journal.next_state.id().as_bytes(),
            )?;
            clear_transaction_files();
            Ok(())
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
pub fn finalize_transaction(session: &str) -> io::Result<bool> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    let Some(journal) = load_journal()? else {
        return Ok(false);
    };
    if journal.next_state.id() != session {
        return Ok(false);
    }
    if !matches!(
        journal.stage,
        TxStage::StateCommitted | TxStage::AwaitingWatcher
    ) {
        return Ok(false);
    }
    clear_transaction_files();
    // Only one session can be active, and this one now has a ready watcher, so
    // any older pending-restart marker is obsolete.
    let _ = fs::remove_file(paths::watcher_pending_path());
    clear_recovery_error();
    Ok(true)
}

/// Roll back a replacement whose watcher never became ready, restoring the
/// previous valid session when one existed.
pub fn rollback_transaction_for_session(session: &str) -> io::Result<bool> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    if let Some(journal) = load_journal()?
        && journal.next_state.id() == session
        && matches!(
            journal.stage,
            TxStage::Prepared
                | TxStage::HostsWritten
                | TxStage::StateCommitted
                | TxStage::AwaitingWatcher
        )
    {
        abort_transaction_locked()?;
        return Ok(true);
    }
    rollback_if_session_matches_inner(session)
}

/// Wait until the watcher for `session` has written its readiness marker.
pub fn wait_for_watcher_ready(session: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if fs::read_to_string(paths::watcher_ready_path())
            .map(|value| value.trim() == session)
            .unwrap_or(false)
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn mark_watcher_ready(session: &str) {
    if session.is_empty() {
        return;
    }
    let _ = crate::hosts::write_private_file(&paths::watcher_ready_path(), session.as_bytes());
}

fn clear_watcher_ready(session: &str) {
    if fs::read_to_string(paths::watcher_ready_path())
        .map(|value| value.trim() == session)
        .unwrap_or(false)
    {
        let _ = fs::remove_file(paths::watcher_ready_path());
    }
}

// ---------------------------------------------------------------------------
// Arming / disarming
// ---------------------------------------------------------------------------

/// Arm a block for `seconds`, writing the domain list, hosts section and the
/// unlock timestamp. Must run with elevated rights. Returns the session ID the
/// watcher must be started with.
///
/// This is the committed form used by the CLI and tests: it finalises the
/// transaction immediately. Callers that start a watcher should use
/// [`arm_block_with_deadline`] and finalise only after readiness is confirmed.
pub fn arm_block(seconds: u64, domains: &[String], mode: Mode) -> io::Result<String> {
    let session = arm_block_with_deadline(seconds, None, domains, mode)?;
    match finalize_transaction(&session) {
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
    recover_interrupted_transaction_locked()?;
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

    let previous = SessionState::read_strict()?;
    let session_id = new_session_id();
    let next_state = SessionState::new(session_id.clone(), unlock_at, mode, canonical.clone());

    begin_transaction(previous, next_state.clone())?;

    // Hosts first: if this fails nothing has been committed, and the journal can
    // restore the previous hosts file, state and domain preferences exactly.
    if let Err(error) = apply(mode, &canonical) {
        let rollback = abort_transaction_locked();
        if let Err(rollback_error) = rollback {
            record_recovery_error(&format!(
                "Block write failed ({error}) and rollback also failed: {rollback_error}"
            ));
        }
        return Err(error);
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
        let rollback = abort_transaction_locked();
        if let Err(rollback_error) = rollback {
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

    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_FAIL_BEFORE_WATCHER").is_some() {
        let _ = abort_transaction_locked();
        return Err(io::Error::other("injected watcher-startup failure"));
    }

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
    clear_transaction_files();
    clear_watcher_markers();
    clear_recovery_error();
    Ok(())
}

/// Lift the block: restore hosts and forget the timestamp and session.
pub fn disarm_block() -> io::Result<()> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT)?;
    recover_interrupted_transaction_locked()?;
    disarm_locked()
}

/// Verify the passphrase and lift the block under a single lock acquisition, so
/// another process cannot change the session between the check and the act.
pub fn check_passphrase_and_disarm(typed: u64) -> Result<(), String> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT).map_err(|error| error.to_string())?;
    let _ = recover_interrupted_transaction_locked();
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
            clear_transaction_files();
            clear_watcher_markers();
            clear_recovery_error();
            Ok(true)
        }
        Some(_) => Ok(false),
        None => {
            clear_watcher_ready(expected_session_id);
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
pub fn existing_block_satisfies(
    requested_seconds: u64,
    requested_domains: &[String],
    requested_mode: Mode,
) -> Option<u64> {
    let _guard = ExclusiveLock::acquire(LOCK_TIMEOUT).ok()?;
    if !crate::hosts::is_blocked() {
        return None;
    }
    let state = SessionState::read()?;
    let now = now_secs();
    if state.unlock_at <= now {
        return None;
    }
    if state.mode != requested_mode {
        return None;
    }

    let requested = canonicalize_domains(requested_domains).ok()?;
    let mut current_domains = state.domains.clone();
    current_domains.sort();
    current_domains.dedup();
    if current_domains != requested {
        return None;
    }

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

pub(crate) fn record_recovery_error(message: &str) {
    let _ = fs::create_dir_all(paths::state_dir());
    let _ = crate::hosts::write_private_file(
        paths::recovery_error_path().as_path(),
        message.as_bytes(),
    );
}

pub(crate) fn clear_recovery_error() {
    let _ = fs::remove_file(paths::recovery_error_path());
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
    let pgrep = trusted_command("pgrep");
    let kill = trusted_command("kill");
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

/// Prefer absolute system paths over whatever an inherited `PATH` points at.
#[cfg(unix)]
fn trusted_command(name: &str) -> PathBuf {
    for dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        let candidate = PathBuf::from(dir).join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(name)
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

/// Start a watcher, confirm it reached its polling loop, and commit. A failed
/// watcher restores the previous session (when there was one).
fn start_and_confirm_watcher(session: &str) -> io::Result<()> {
    if let Err(error) = spawn_watcher(session) {
        let _ = rollback_transaction_for_session(session);
        return Err(error);
    }
    if !wait_for_watcher_ready(session, Duration::from_secs(10)) {
        let _ = rollback_transaction_for_session(session);
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "The unlock watcher did not start; the previous session was restored.",
        ));
    }
    if !finalize_transaction(session)? {
        let _ = rollback_transaction_for_session(session);
        return Err(io::Error::other(
            "The block transaction could not be committed; the previous session was restored.",
        ));
    }
    Ok(())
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

    if let Err(error) = start_and_confirm_watcher(&session) {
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
}

impl WatcherControl {
    pub fn new(max_runtime: Option<Duration>) -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            max_runtime,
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

    if !my_session.is_empty() {
        mark_watcher_ready(&my_session);
    }

    let started = Instant::now();
    let mut servers_started = false;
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
                        // The session was disarmed (or never armed): stop.
                        finished = true;
                    }
                    SessionRead::Active(state) | SessionRead::Expired(state) => {
                        if !my_session.is_empty() && state.session_id != my_session {
                            // A newer session owns the block now; leave it alone.
                            finished = true;
                        } else if state.unlock_at <= now_secs() {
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

        if !servers_started {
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
    clear_watcher_ready(&my_session);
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
        let snapshot = state.into_snapshot();
        assert!(snapshot.active);
        assert_eq!(snapshot.mode, Mode::Whitelist);
        assert_eq!(snapshot.domains, vec!["a.com".to_string()]);
        assert!(snapshot.remaining > 0);
    }
}
