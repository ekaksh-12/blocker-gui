pub mod blocker;
pub mod cli;
pub mod hosts;
pub mod lock;
pub mod paths;
pub mod server;

pub use blocker::{
    PASSPHRASE_LEN, PASSPHRASE_LEN_MAX, PASSPHRASE_LEN_MIN, Pending, Unit, WatchOutcome,
    WatcherControl, arm_block, arm_block_with_deadline, armed_until, check_passphrase,
    check_passphrase_and_disarm, current_exe, current_session_id, disarm_block, duration_seconds,
    existing_block_satisfies, finalize_transaction, kill_all, load_mode, migrate_legacy_state,
    now_secs, passphrase_len, passphrase_required, pending_block, recovery_error,
    remaining_seconds, rollback_if_session_matches, rollback_transaction_for_session, save_mode,
    save_passphrase_len, save_passphrase_required, session_armed_at, session_domains, session_mode,
    session_snapshot, set_block, set_unblock, spawn_detached, spawn_watcher,
    wait_for_watcher_ready, wait_unlock, wait_unlock_controlled,
};
pub use hosts::{
    Mode, RepairOptions, add_domain, apply, canonicalize_domains, clean_block, hosts_fingerprint,
    is_blocked, latest_repair_backup, list_domains, load_domains, normalize_domain,
    normalize_idn_domain, preview_repair, preview_repair_with_fingerprint, remove_domain,
    render_blacklist_with_base, render_whitelist_with_base, repair_block,
    repair_block_if_unchanged, restore_repair_backup, save_domains, strip_block, validate_domain,
};
pub use lock::ExclusiveLock;
