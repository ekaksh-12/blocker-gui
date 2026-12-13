pub mod blocker;
pub mod cli;
pub mod hosts;
pub mod lock;
pub mod paths;
pub mod server;
pub mod watcher;

pub use blocker::{
    ArmOutcome, FinalizeOutcome, PASSPHRASE_LEN, PASSPHRASE_LEN_MAX, PASSPHRASE_LEN_MIN, Pending,
    PublicStatus, RollbackOutcome, SessionPhase, SessionSnapshot, StartupState, Unit, WatchOutcome,
    WatcherControl, arm_block_reusing, arm_block_with_deadline, armed_until, check_passphrase,
    check_passphrase_and_disarm, check_passphrase_and_disarm_for, current_exe, current_session_id,
    disarm_block, duration_seconds, existing_block_satisfies, finalize_transaction,
    finalize_transaction_detailed, focus_page_error, kill_all, load_mode, migrate_legacy_state,
    now_secs, passphrase_len, passphrase_required, pending_block, reconcile_startup,
    recovery_error, remaining_seconds, rollback_and_restore_watcher,
    rollback_and_restore_watcher_with_timeout, rollback_if_session_matches,
    rollback_transaction_for_session, rollback_transaction_for_session_detailed, save_mode,
    save_passphrase_len, save_passphrase_required, session_armed_at, session_domains, session_mode,
    session_snapshot, session_view, set_block, set_unblock, spawn_detached, spawn_watcher,
    wait_for_watcher_ready, wait_unlock, wait_unlock_controlled, watcher_is_ready,
};
// Test-support commit path; production callers must confirm a real watcher.
#[cfg(feature = "test-overrides")]
pub use blocker::{arm_block, mark_watcher_ready_for_tests};
// Test support that must never be reachable from a production build.
#[cfg(all(debug_assertions, feature = "test-overrides"))]
pub use blocker::load_journal_for_tests;
pub use hosts::{
    Mode, RepairOptions, add_domain, apply, canonicalize_domains, clean_block, flush_dns_cache,
    hosts_fingerprint, is_blocked, latest_repair_backup, list_domains, load_domains,
    normalize_domain, normalize_idn_domain, preview_repair, preview_repair_with_fingerprint,
    remove_domain, render_blacklist_with_base, render_whitelist_with_base, repair_block,
    repair_block_if_unchanged, restore_repair_backup, save_domains, strip_block,
    strip_managed_section, validate_domain,
};
#[cfg(feature = "test-overrides")]
pub use hosts::{clear_dns_flush_override, dns_flush_counters_for_tests, set_dns_flush_override};
pub use lock::ExclusiveLock;
pub use watcher::{ProcessWatcherLauncher, READY_TIMEOUT, RecoveryOutcome, WatcherLauncher};
