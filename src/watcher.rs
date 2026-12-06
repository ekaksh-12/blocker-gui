//! Watcher launch and explicit rollback recovery outcomes.
//!
//! The watcher is the detached process that lifts a block when its deadline
//! passes. Which command line starts one depends on the executable, and getting
//! it wrong is dangerous: the desktop binary only recognises
//! `--elevated wait <session>`, so any other argument starts the GUI instead of
//! a watcher (`tauri::Builder` would run its ordinary initialisation). The
//! recovery algorithm therefore never guesses a command line — every caller
//! injects a [`WatcherLauncher`], and the regression suite injects its own.
//!
//! Readiness records live in `blocker` next to the code that writes them.

use std::io;
use std::path::{Path, PathBuf};

/// How long a caller waits for a freshly started watcher to prove readiness.
pub const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How to start the watcher belonging to a specific executable.
///
/// The rollback algorithm depends on this instead of hard-coding a command
/// line, so the CLI, the desktop helper and the regression suite all run the
/// same recovery code while starting the process each of them actually has.
pub trait WatcherLauncher {
    /// Program and full argument list used to start a watcher for `session`.
    ///
    /// Exposed so callers and tests can assert the exact command line without
    /// launching anything.
    fn command_line(&self, session: &str) -> (PathBuf, Vec<String>);

    /// Start the watcher. Production detaches a child process; tests substitute
    /// a controlled worker that the test must join.
    fn spawn(&self, session: &str) -> io::Result<()>;
}

/// Launch a watcher as a detached child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessWatcherLauncher {
    exe: PathBuf,
    /// Arguments placed before the session id: `wait-unlock` for the CLI,
    /// `--elevated wait` for the desktop binary.
    prefix: Vec<String>,
}

impl ProcessWatcherLauncher {
    pub fn new(exe: impl Into<PathBuf>, prefix: &[&str]) -> Self {
        Self {
            exe: exe.into(),
            prefix: prefix.iter().map(|value| value.to_string()).collect(),
        }
    }

    /// The standalone CLI understands `blocker wait-unlock <session>`.
    pub fn cli() -> Self {
        Self::new(crate::blocker::current_exe(), &["wait-unlock"])
    }

    /// The desktop binary starts a watcher only behind `--elevated`, which is
    /// handled before Tauri initialises.
    pub fn desktop() -> Self {
        Self::new(crate::blocker::current_exe(), &["--elevated", "wait"])
    }

    pub fn exe(&self) -> &Path {
        &self.exe
    }
}

impl WatcherLauncher for ProcessWatcherLauncher {
    fn command_line(&self, session: &str) -> (PathBuf, Vec<String>) {
        let mut args = self.prefix.clone();
        args.push(session.to_string());
        (self.exe.clone(), args)
    }

    fn spawn(&self, session: &str) -> io::Result<()> {
        let (exe, args) = self.command_line(session);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        crate::blocker::spawn_detached(&exe, &refs)
    }
}

/// What a rollback did to the previous session's records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RolledBackState {
    /// The journal belonged to another session, or there was no journal.
    Nothing,
    /// A still-active previous session was restored (watcher not yet verified).
    Restored(String),
    /// The previous session had expired; its records were removed.
    ExpiredCleared,
}

/// Result of `abort_transaction_locked`, including non-fatal cleanup warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RolledBack {
    pub state: RolledBackState,
    /// Problems that did not stop the rollback (for example an orphaned backup)
    /// but must stay visible as recovery information.
    pub warnings: Vec<String>,
}

/// Why a rollback could not complete. Everything needed for recovery is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RollbackFailure {
    /// The hosts file was edited outside Blocker and cannot be reconciled
    /// automatically. Nothing was rewritten; a human must intervene.
    Conflict(String),
    /// Any other failure. The journal and its rollback material were retained.
    Failed(String),
}

impl std::fmt::Display for RollbackFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict(reason) | Self::Failed(reason) => formatter.write_str(reason),
        }
    }
}

impl From<RollbackFailure> for io::Error {
    fn from(failure: RollbackFailure) -> Self {
        match failure {
            RollbackFailure::Conflict(reason) => io::Error::new(io::ErrorKind::InvalidData, reason),
            RollbackFailure::Failed(reason) => io::Error::other(reason),
        }
    }
}

/// Explicit result of a watcher-aware rollback, so no caller can report a
/// recovery that did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// Nothing belonging to that session had to be rolled back.
    NothingToRollBack,
    /// The previous session was restored; its watcher state is not verified yet.
    RolledBack { session: String },
    /// The previous session was restored and its watcher is live.
    Restored {
        session: String,
        /// `true` when this rollback had to start a new watcher.
        watcher_restarted: bool,
    },
    /// The previous session had expired and was safely removed.
    ExpiredSessionCleared,
    /// The block was rolled back, but the restored session has no live watcher.
    RestoredRecoveryPending { session: String, reason: String },
    /// The block could not be rolled back; recovery material was retained.
    RollbackFailed { reason: String },
    /// External hosts edits made automatic reconciliation unsafe.
    RecoveryConflict { reason: String },
}

impl RecoveryOutcome {
    /// True only when the previous session is fully accounted for.
    pub fn is_healthy(&self) -> bool {
        matches!(
            self,
            Self::NothingToRollBack | Self::Restored { .. } | Self::ExpiredSessionCleared
        )
    }

    /// Human-readable summary for the CLI, the GUI and the recovery record.
    pub fn describe(&self) -> String {
        match self {
            Self::NothingToRollBack => "there was nothing to roll back".to_string(),
            Self::RolledBack { session } => {
                format!("the previous session ({session}) was restored")
            }
            Self::Restored {
                session,
                watcher_restarted: true,
            } => format!("the previous session ({session}) was restored and its watcher restarted"),
            Self::Restored {
                session,
                watcher_restarted: false,
            } => format!("the previous session ({session}) was restored"),
            Self::ExpiredSessionCleared => {
                "the previous session had already expired and was safely removed".to_string()
            }
            Self::RestoredRecoveryPending { session, reason } => format!(
                "the previous session ({session}) was restored, but automatic recovery is not running: {reason}"
            ),
            Self::RollbackFailed { reason } => {
                format!("the block could not be rolled back: {reason}")
            }
            Self::RecoveryConflict { reason } => {
                format!("recovery needs manual intervention: {reason}")
            }
        }
    }
}
