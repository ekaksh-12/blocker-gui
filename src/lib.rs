pub mod blocker;
pub mod cli;
pub mod hosts;
pub mod lock;
pub mod paths;
pub mod server;

pub use blocker::{
    PASSPHRASE_LEN, PASSPHRASE_LEN_MAX, PASSPHRASE_LEN_MIN, Pending, Unit, arm_block, arm_block_with_deadline,
    armed_until, check_passphrase, current_exe, current_session_id, disarm_block, existing_block_satisfies,
    kill_all, load_mode, passphrase_len, passphrase_required, pending_block, recovery_error,
    remaining_seconds, rollback_if_session_matches, save_mode, save_passphrase_len, save_passphrase_required,
    session_armed_at, session_domains, session_mode, set_block, set_unblock, spawn_detached,
    spawn_watcher, wait_unlock,
};
pub use hosts::{
    Mode, add_domain, apply, clean_block, is_blocked, list_domains, load_domains, normalize_domain,
    normalize_idn_domain, validate_domain, remove_domain, render_blacklist_with_base, render_whitelist_with_base, repair_block, strip_block,
    preview_repair, RepairOptions,
};
pub use lock::ExclusiveLock;
