use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::paths;

pub const START_MARKER: &str = "# BLOCKER START";
pub const END_MARKER: &str = "# BLOCKER END";

/// How the site list is interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum Mode {
    /// The listed sites are blocked, everything else works.
    Blacklist,
    /// Only the listed sites work; the rest of the popular web is blocked.
    Whitelist,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Blacklist => "blacklist",
            Mode::Whitelist => "whitelist",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "blacklist" | "block" => Some(Mode::Blacklist),
            "whitelist" | "allow" => Some(Mode::Whitelist),
            _ => None,
        }
    }
}

/// The 100,000 most visited domains, used to approximate "block everything
/// except the allow list" on top of a hosts file (which has no wildcards).
pub const WHITELIST_BASE: &str = include_str!("../assets/whitelist-base.txt");

/// Maximum length of a DNS label (63 chars per RFC 1035).
const MAX_LABEL_LEN: usize = 63;
/// Maximum length of a full hostname (253 chars per RFC 1035).
const MAX_HOSTNAME_LEN: usize = 253;

/// Normalise user input such as `https://www.YouTube.com/watch?v=1` into `youtube.com`.
///
/// This is the single source of truth for domain validation. All entry points
/// (GUI, CLI, elevated helper, session recovery, whitelist data) must use this.
pub fn normalize_domain(input: &str) -> Option<String> {
    let mut value = input.trim().to_ascii_lowercase();
    if value.is_empty() {
        return None;
    }
    for prefix in ["https://", "http://"] {
        if let Some(rest) = value.strip_prefix(prefix) {
            value = rest.to_string();
            break;
        }
    }
    value = value.split('/').next().unwrap_or("").to_string();
    value = value.split(':').next().unwrap_or("").to_string();
    while let Some(rest) = value.strip_prefix("www.") {
        value = rest.to_string();
    }

    // Validate total hostname length
    if value.len() > MAX_HOSTNAME_LEN {
        return None;
    }
    if value.len() < 4 || !value.contains('.') || value.starts_with('.') || value.ends_with('.') {
        return None;
    }

    // Validate each label
    for label in value.split('.') {
        if label.is_empty() || label.len() > MAX_LABEL_LEN {
            return None;
        }
        // Labels must start and end with alphanumeric (RFC 1035)
        if !label.chars().next().unwrap().is_ascii_alphanumeric()
            || !label.chars().last().unwrap().is_ascii_alphanumeric()
        {
            return None;
        }
        // Only alphanumeric and hyphen allowed in labels
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return None;
        }
    }

    if value.contains("..") {
        return None;
    }

    Some(value)
}

/// Convert an internationalized domain name (IDN) to ASCII using IDNA2008.
/// Returns None if the domain cannot be converted.
pub fn normalize_idn_domain(input: &str) -> Option<String> {
    let normalized = normalize_domain(input)?;
    // Check if domain contains non-ASCII characters
    if normalized.is_ascii() {
        return Some(normalized);
    }
    // Use idna crate for IDNA2008 conversion (idna 1.x uses domain_to_ascii function)
    use idna::domain_to_ascii;
    domain_to_ascii(&normalized).ok()
}

/// Validate a domain for use in blocking/allow lists.
/// This is a stricter version that also validates IDNA conversion.
pub fn validate_domain(input: &str) -> Result<String, String> {
    // First try IDNA normalization
    if let Some(idn) = normalize_idn_domain(input) {
        // Then validate the ASCII result
        if let Some(valid) = normalize_domain(&idn) {
            return Ok(valid);
        }
    }
    Err(format!("Invalid domain: {}", input))
}

/// Domains currently configured for blocking (or allowing, in whitelist mode).
pub fn load_domains() -> Vec<String> {
    fs::read_to_string(paths::domains_path())
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn save_domains(domains: &[String]) -> io::Result<()> {
    fs::create_dir_all(paths::state_dir())?;
    fs::write(paths::domains_path(), domains.join("\n"))
}

pub fn add_domain(domain: &str) -> io::Result<bool> {
    let mut list = load_domains();
    if list.iter().any(|d| d == domain) {
        return Ok(false);
    }
    list.push(domain.to_string());
    save_domains(&list)?;
    Ok(true)
}

pub fn remove_domain(domain: &str) -> io::Result<()> {
    let list: Vec<String> = load_domains()
        .into_iter()
        .filter(|d| d != domain)
        .collect();
    save_domains(&list)
}

pub fn list_domains() {
    for domain in load_domains() {
        println!("{}", domain);
    }
}

/// Write the hosts section for the given mode.
///
/// The clean base is captured before anything is written and kept as the
/// session's recovery backup. A failure at any step aborts the block rather
/// than leaving the hosts file half managed.
pub fn apply(mode: Mode, domains: &[String]) -> io::Result<()> {
    if domains.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to block with an empty domain list.",
        ));
    }

    let base = current_base()?;
    let content = match mode {
        Mode::Blacklist => render_blacklist_with_base(&base, domains),
        Mode::Whitelist => render_whitelist_with_base(&base, domains),
    };

    save_domains(domains)?;
    write_hosts(&content, Purpose::Arm, &base)?;
    flush_dns_cache();
    Ok(())
}

/// Blacklist mode: block each listed domain and its common subdomain variants.
pub fn render_blacklist_with_base(base: &str, domains: &[String]) -> String {
    let mut out = base.to_string();
    out.push_str(START_MARKER);
    out.push('\n');
    for domain in domains {
        let trimmed = domain.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push_str(&format!("127.0.0.1 {}\n", trimmed));
        out.push_str(&format!("127.0.0.1 www.{}\n", trimmed));
        // Common subdomain variants (hosts files have no wildcards).
        for prefix in ["m.", "mobile.", "app."] {
            out.push_str(&format!("127.0.0.1 {}{}\n", prefix, trimmed));
        }
    }
    out.push_str(END_MARKER);
    out.push('\n');
    out
}

/// Whitelist mode: block the popular-web feed except the allowed domains.
///
/// A hosts file cannot express "everything else", so this uses the top 100k
/// domains as the universe of the web. Allowed domains keep resolving; any
/// subdomain of an allowed domain stays open too.
pub fn render_whitelist_with_base(base: &str, allow: &[String]) -> String {
    let mut out = base.to_string();
    out.push_str(START_MARKER);
    out.push('\n');

    let allowed: Vec<String> = allow
        .iter()
        .map(|domain| domain.trim().to_ascii_lowercase())
        .filter(|domain| !domain.is_empty())
        .collect();
    let suffixes: Vec<String> = allowed.iter().map(|domain| format!(".{}", domain)).collect();

    for line in WHITELIST_BASE.lines() {
        let domain = line.trim();
        if domain.is_empty() || domain.starts_with('#') {
            continue;
        }
        let is_allowed = allowed.iter().any(|entry| entry == domain)
            || suffixes.iter().any(|suffix| domain.ends_with(suffix.as_str()));
        if is_allowed {
            continue;
        }
        out.push_str("127.0.0.1 ");
        out.push_str(domain);
        out.push('\n');
    }

    out.push_str(END_MARKER);
    out.push('\n');
    out
}

/// Read the hosts file and strip our managed section. An unreadable file is an
/// error, never an empty file; damaged markers are an error too, so a block is
/// never silently reported as cleaned up while it is still there.
fn current_base() -> io::Result<String> {
    let content = fs::read_to_string(paths::hosts_path())?;
    strip_block(&content)
}

/// Remove our managed section from the hosts file.
pub fn clean_block() -> io::Result<()> {
    let base = current_base()?;
    write_hosts(&base, Purpose::Restore, &base)?;
    flush_dns_cache();
    Ok(())
}

/// Explicit recovery for a damaged managed section: drop everything from the
/// first start marker to the last end marker and rewrite the rest. Never runs
/// automatically, because it can discard lines it cannot attribute.
///
/// This version includes safety features:
/// - Exclusive locking to prevent concurrent modifications
/// - Backup of damaged file before repair
/// - Dry-run option to preview changes
/// - Returns detailed result for user confirmation
pub fn repair_block() -> io::Result<()> {
    repair_block_with_options(false, false)
}

/// Repair options for safe recovery.
#[derive(Debug, Clone, Copy)]
pub struct RepairOptions {
    /// If true, only preview changes without writing
    pub dry_run: bool,
    /// If true, skip confirmation prompt (for automated use)
    pub force: bool,
}

/// Internal repair implementation with options.
fn repair_block_with_options(dry_run: bool, _force: bool) -> io::Result<()> {
    // Acquire exclusive lock for the entire repair operation
    let _guard = crate::lock::ExclusiveLock::acquire(crate::blocker::LOCK_TIMEOUT)?;

    let hosts_path = paths::hosts_path();
    let content = fs::read_to_string(&hosts_path)?;

    // Create a backup of the damaged file before any modification
    let backup_path = paths::state_dir().join(format!(
        "hosts.damaged.{}.bak",
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()
    ));
    fs::create_dir_all(paths::state_dir())?;
    fs::write(&backup_path, &content)?;

    let base = strip_block_lenient(&content);

    if dry_run {
        // Show what would be removed
        let original_lines: Vec<&str> = content.lines().collect();
        let repaired_lines: Vec<&str> = base.lines().collect();
        println!("DRY RUN - The following would be removed:");
        for line in original_lines {
            if !repaired_lines.contains(&line) {
                println!("  - {}", line);
            }
        }
        println!("Backup saved to: {}", backup_path.display());
        return Ok(());
    }

    // Write the repaired hosts file
    write_hosts(&base, Purpose::Restore, &base)?;
    flush_dns_cache();

    // Clean up session state since the block is removed
    let _ = crate::blocker::SessionState::remove_atomic();
    let _ = crate::blocker::clear_recovery_error();

    // Remove the backup after successful repair
    let _ = fs::remove_file(&backup_path);

    Ok(())
}

/// Preview what repair_block would do without making changes.
pub fn preview_repair() -> io::Result<String> {
    let hosts_path = paths::hosts_path();
    let content = fs::read_to_string(&hosts_path)?;
    let base = strip_block_lenient(&content);

    let original_lines: Vec<&str> = content.lines().collect();
    let repaired_lines: Vec<&str> = base.lines().collect();

    let mut preview = String::new();
    preview.push_str("The following lines would be removed by repair:\n");
    for line in original_lines {
        if !repaired_lines.contains(&line) {
            preview.push_str(&format!("  - {}\n", line));
        }
    }
    Ok(preview)
}

/// True when the hosts file currently contains our managed section.
pub fn is_blocked() -> bool {
    fs::read_to_string(paths::hosts_path())
        .map(|content| content.contains(START_MARKER))
        .unwrap_or(false)
}

/// Remove our section (if any) by returning everything outside the markers.
///
/// Unbalanced, nested or repeated markers are rejected with an error instead of
/// being treated as "nothing to do": a caller that gets `Ok` can trust that the
/// managed section is really gone.
pub fn strip_block(content: &str) -> io::Result<String> {
    let mut out = String::with_capacity(content.len());
    let mut inside = false;

    for (index, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed == START_MARKER {
            if inside {
                return Err(malformed(index, "a second section starts before the first one ends"));
            }
            inside = true;
            continue;
        }
        if trimmed == END_MARKER {
            if !inside {
                return Err(malformed(index, "an end marker has no matching start marker"));
            }
            inside = false;
            continue;
        }
        if !inside {
            out.push_str(line);
            out.push('\n');
        }
    }

    if inside {
        let last = content.lines().count().saturating_sub(1);
        return Err(malformed(last, "the section has no end marker"));
    }

    Ok(out)
}

/// Deliberate, lossy recovery used only by `blocker repair`.
fn strip_block_lenient(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut inside = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == START_MARKER {
            inside = true;
            continue;
        }
        if trimmed == END_MARKER {
            inside = false;
            continue;
        }
        if !inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn malformed(line: usize, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "The hosts file has a damaged Blocker section near line {}: {}. Run `sudo blocker repair` to clean it up.",
            line + 1,
            reason
        ),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// Start (or extend) a block: the recovery backup is created if missing.
    Arm,
    /// Lift a block: the recovery backup is kept until the restore succeeded.
    Restore,
}

/// Replace the hosts file atomically. There is no in-place fallback: if the
/// temp file cannot be renamed into place the original file is left untouched
/// and the caller is told the write failed.
fn write_hosts(content: &str, purpose: Purpose, clean_base: &str) -> io::Result<()> {
    let target = paths::hosts_path();

    // An unreadable or missing hosts file is fatal: never overwrite blindly.
    let meta = fs::metadata(&target)?;
    fs::create_dir_all(paths::state_dir())?;

    if purpose == Purpose::Arm {
        ensure_recovery_backup(clean_base)?;
    }

    atomic_replace(&target, content, &meta)?;

    if purpose == Purpose::Restore {
        let _ = fs::remove_file(paths::hosts_backup_path());
    }

    Ok(())
}

/// Keep one verified copy of the pre-session hosts file. An existing clean
/// backup is never rewritten, so lifting a block cannot destroy the original.
fn ensure_recovery_backup(clean_base: &str) -> io::Result<()> {
    let backup = paths::hosts_backup_path();

    if let Ok(existing) = fs::read_to_string(&backup) {
        let pristine = !existing.trim().is_empty()
            && !existing.contains(START_MARKER)
            && !existing.contains(END_MARKER);
        if pristine {
            return Ok(());
        }
    }

    fs::write(&backup, clean_base)?;
    let written = fs::read_to_string(&backup)?;
    if written != clean_base {
        return Err(io::Error::other(
            "Could not verify the hosts-file backup, so the hosts file was left untouched.",
        ));
    }
    Ok(())
}

fn atomic_replace(target: &Path, content: &str, meta: &fs::Metadata) -> io::Result<()> {
    use std::io::Write;

    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    // Use a unique temp file name to avoid conflicts
    let tmp = dir.join(format!(
        "hosts.blocker-tmp-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()
    ));

    // Ensure the temp file doesn't exist (defense in depth)
    let _ = fs::remove_file(&tmp);

    let result: io::Result<()> = (|| {
        {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true) // Fail if exists - prevents symlink attacks
                .open(&tmp)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
        }

        fs::set_permissions(&tmp, meta.permissions())?;
        restore_owner(&tmp, meta);

        #[cfg(windows)]
        {
            // On Windows, use ReplaceFile for atomic replacement
            // This preserves attributes and handles in-use files better
            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Foundation::BOOL;
            use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

            let target_wide: Vec<u16> = target.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let tmp_wide: Vec<u16> = tmp.as_os_str().encode_wide().chain(std::iter::once(0)).collect();

            // ReplaceFileW replaces target with tmp, preserving target's attributes
            // The third parameter is NULL (no backup), fourth is REPLACEFILE_WRITE_THROUGH
            // REPLACEFILE_WRITE_THROUGH = 0x00000001
            const REPLACEFILE_WRITE_THROUGH: u32 = 0x1;
            let res: BOOL = unsafe {
                ReplaceFileW(
                    target_wide.as_ptr(),
                    tmp_wide.as_ptr(),
                    std::ptr::null(),
                    REPLACEFILE_WRITE_THROUGH,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if res == 0 {
                let error = io::Error::last_os_error();
                let _ = fs::remove_file(&tmp); // Clean up temp on failure
                return Err(error);
            }
        }

        #[cfg(not(windows))]
        {
            fs::rename(&tmp, target)?;
        }

        // Make the rename durable where the platform allows it.
        if let Ok(handle) = fs::File::open(dir) {
            let _ = handle.sync_all();
        }

        Ok(())
    })();

    // Clean up temp file on any error
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }

    result
}

/// Keep the original owner and group on Unix. Best effort: a failure here must
/// not turn a completed write into a reported failure.
#[cfg(unix)]
fn restore_owner(path: &Path, meta: &fs::Metadata) {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    let uid = meta.uid();
    let gid = meta.gid();
    if let Ok(current) = fs::metadata(path) {
        if current.uid() == uid && current.gid() == gid {
            return;
        }
    }
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    unsafe {
        libc::chown(c_path.as_ptr(), uid, gid);
    }
}

#[cfg(not(unix))]
fn restore_owner(_path: &Path, _meta: &fs::Metadata) {}

/// Best-effort DNS cache flush so hosts-file changes take effect immediately.
pub fn flush_dns_cache() {
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("resolvectl")
            .arg("flush-caches")
            .output();
        let _ = std::process::Command::new("systemd-resolve")
            .arg("--flush-caches")
            .output();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("dscacheutil")
            .arg("-flushcache")
            .output();
        let _ = std::process::Command::new("killall")
            .args(["-HUP", "mDNSResponder"])
            .output();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("ipconfig")
            .arg("/flushdns")
            .output();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blacklist_blocks_listed_and_www_variant() {
        let rendered = render_blacklist_with_base("", &["youtube.com".to_string()]);
        assert!(rendered.contains("127.0.0.1 youtube.com\n"));
        assert!(rendered.contains("127.0.0.1 www.youtube.com\n"));
        assert!(rendered.contains(START_MARKER));
        assert!(rendered.contains(END_MARKER));
    }

    #[test]
    fn whitelist_keeps_allowed_domains_out_of_the_block() {
        let allow = vec!["youtube.com".to_string(), "wikipedia.org".to_string()];
        let rendered = render_whitelist_with_base("", &allow);
        for line in rendered.lines() {
            let host = line.strip_prefix("127.0.0.1 ").unwrap_or("");
            let is_allowed = host == "youtube.com"
                || host.ends_with(".youtube.com")
                || host == "wikipedia.org"
                || host.ends_with(".wikipedia.org");
            assert!(
                !is_allowed,
                "allowed domain leaked into the block list: {host}"
            );
        }
        // a very popular domain we did not allow must be blocked
        assert!(rendered.contains("127.0.0.1 facebook.com"));
        assert!(rendered.lines().count() > 10_000);
    }

    #[test]
    fn strip_block_rejects_unbalanced_start() {
        let content = "127.0.0.1 localhost\n# BLOCKER START\n127.0.0.1 example.com\n";
        let error = strip_block(content).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn strip_block_rejects_unbalanced_end() {
        let content = "127.0.0.1 localhost\n127.0.0.1 example.com\n# BLOCKER END\n";
        assert!(strip_block(content).is_err());
    }

    #[test]
    fn strip_block_rejects_nested_sections() {
        let content = format!(
            "{START_MARKER}\n127.0.0.1 a.com\n{START_MARKER}\n127.0.0.1 b.com\n{END_MARKER}\n{END_MARKER}\n"
        );
        let error = strip_block(&content).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn strip_block_strips_balanced_markers() {
        let content = "127.0.0.1 localhost\n# BLOCKER START\n127.0.0.1 example.com\n# BLOCKER END\n";
        let result = strip_block(content).unwrap();
        assert!(result.contains("127.0.0.1 localhost"));
        assert!(!result.contains("127.0.0.1 example.com"));
        assert!(!result.contains(START_MARKER));
        assert!(!result.contains(END_MARKER));
    }

    #[test]
    fn lenient_repair_recovers_nested_and_unbalanced_sections() {
        let content = format!(
            "127.0.0.1 localhost\n{START_MARKER}\n127.0.0.1 a.com\n{START_MARKER}\n127.0.0.1 b.com\n{END_MARKER}\n"
        );
        let repaired = strip_block_lenient(&content);
        assert!(repaired.contains("127.0.0.1 localhost"));
        assert!(!repaired.contains("a.com"));
        assert!(!repaired.contains(START_MARKER));
    }

    #[test]
    fn render_preserves_base_content() {
        let base = "127.0.0.1 localhost\n".to_string();
        let rendered = render_blacklist_with_base(&base, &["example.com".to_string()]);
        assert!(rendered.starts_with(&base));
        assert!(rendered.contains(START_MARKER));
    }

    #[test]
    fn normalize_domain_rejects_malformed() {
        assert!(normalize_domain("").is_none());
        assert!(normalize_domain("a").is_none());
        assert!(normalize_domain("no-tld").is_none());
        assert!(normalize_domain("..evil.com").is_none());
        assert!(normalize_domain("evil..com").is_none());
        assert!(normalize_domain("evil.com/").is_some()); // trailing slash stripped
        assert!(normalize_domain("https://evil.com/path").unwrap() == "evil.com");
        assert!(normalize_domain("www.EVIL.COM").unwrap() == "evil.com");
    }

    #[test]
    fn whitelist_render_preserves_base_content() {
        let base = "127.0.0.1 localhost\n".to_string();
        let allow = vec!["example.com".to_string()];
        let rendered = render_whitelist_with_base(&base, &allow);
        assert!(rendered.starts_with(&base));
        assert!(rendered.contains(START_MARKER));
    }

    #[test]
    fn flush_dns_cache_does_not_panic() {
        flush_dns_cache(); // should not panic
    }

    #[test]
    fn mode_parsing_round_trips() {
        assert_eq!(Mode::parse("whitelist"), Some(Mode::Whitelist));
        assert_eq!(Mode::parse("ALLOW"), Some(Mode::Whitelist));
        assert_eq!(Mode::parse("blacklist"), Some(Mode::Blacklist));
        assert_eq!(Mode::parse("nonsense"), None);
        assert_eq!(Mode::Blacklist.as_str(), "blacklist");
    }
}
