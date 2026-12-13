use std::fs;
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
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

/// Extract the host portion of a user-supplied domain or URL.
///
/// This is deliberately strict about structure (control characters, malformed
/// ports, userinfo and IP literals are rejected) so that the privileged hosts
/// writer never receives ambiguous input. Unicode labels are preserved here and
/// converted by IDNA in the next step.
fn extract_host(input: &str) -> Option<String> {
    let raw = input.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }

    // Strip a scheme (`https://`, `http://`, or any valid `scheme://`).
    let mut value = raw;
    if let Some(index) = value.find("://") {
        let scheme = &value[..index];
        let valid_scheme = !scheme.is_empty()
            && scheme
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if !valid_scheme {
            return None;
        }
        value = &value[index + 3..];
    } else if let Some(rest) = value.strip_prefix("//") {
        value = rest;
    }

    // Strip path, query and fragment.
    let end = value.find(['/', '?', '#']).unwrap_or(value.len());
    value = &value[..end];
    if value.is_empty() {
        return None;
    }

    // Strip userinfo. Credentials are accepted syntactically but never used.
    if let Some((_, host)) = value.rsplit_once('@') {
        value = host;
    }

    // Reject bracketed IPv6 literals; literal addresses are not blockable
    // domains. This also stops `[::1]:80` style confusion.
    if value.starts_with('[') || value.contains(']') {
        return None;
    }

    // Strip and validate a port.
    if let Some((host, port)) = value.rsplit_once(':') {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) || port.len() > 5 {
            return None;
        }
        if port.parse::<u16>().is_err() {
            return None;
        }
        value = host;
    }

    // A bare colon anywhere else means an IPv6 literal or malformed input.
    if value.contains(':') {
        return None;
    }

    let value = value.trim_end_matches('.');
    if value.is_empty() {
        return None;
    }

    Some(value.to_lowercase())
}

/// Convert a hostname to its ASCII IDNA form and validate every label.
fn ascii_hostname(host: &str) -> Option<String> {
    // IDNA2008 conversion (idna 1.x exposes `domain_to_ascii`).
    let ascii = idna::domain_to_ascii(host).ok()?;
    let ascii = ascii.trim_end_matches('.').to_ascii_lowercase();

    if ascii.is_empty() || ascii.len() > MAX_HOSTNAME_LEN {
        return None;
    }
    if !ascii.is_ascii() {
        return None;
    }
    if ascii.parse::<IpAddr>().is_ok() {
        return None;
    }

    let labels: Vec<&str> = ascii.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    for label in &labels {
        if label.is_empty() || label.len() > MAX_LABEL_LEN {
            return None;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return None;
        }
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return None;
        }
    }

    // A purely numeric final label is an address, not a domain.
    if labels
        .last()
        .is_some_and(|label| label.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }

    Some(ascii)
}

/// Normalise user input such as `https://www.YouTube.com/watch?v=1` into
/// `youtube.com`, including Unicode domains via IDNA.
///
/// This is the single source of truth for domain validation. All entry points
/// (GUI, CLI, elevated helper, session recovery, whitelist data) must use this.
pub fn normalize_domain(input: &str) -> Option<String> {
    let mut host = extract_host(input)?;
    while let Some(rest) = host.strip_prefix("www.") {
        host = rest.to_string();
    }
    ascii_hostname(&host)
}

/// Convert an internationalized domain name (IDN) to ASCII using IDNA2008.
///
/// Kept as a distinct public name for callers that want to be explicit; it now
/// follows the same correct pipeline as [`normalize_domain`] (parse, extract the
/// host, then convert) instead of rejecting Unicode before IDNA runs.
pub fn normalize_idn_domain(input: &str) -> Option<String> {
    normalize_domain(input)
}

/// Validate a domain for use in blocking/allow lists.
pub fn validate_domain(input: &str) -> Result<String, String> {
    normalize_domain(input).ok_or_else(|| format!("Invalid domain: {}", input))
}

/// Canonicalise and de-duplicate a domain list. Any invalid entry is an error:
/// silently dropping entries would change the meaning of a whitelist.
pub fn canonicalize_domains(domains: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(domains.len());
    for domain in domains {
        out.push(validate_domain(domain)?);
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err("The domain list is empty.".to_string());
    }
    Ok(out)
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
    paths::ensure_state_dir()?;
    write_public_file(&paths::domains_path(), domains.join("\n").as_bytes())
}

/// Add a domain to the saved list.
///
/// The read-modify-write runs under the process-wide privileged lock so two
/// concurrent edits (or an active session replacement) cannot lose an update.
/// The lock-free [`save_domains`] stays available for callers that already hold
/// it — taking it twice would nest the exclusive lock.
pub fn add_domain(domain: &str) -> io::Result<bool> {
    let _guard = crate::lock::ExclusiveLock::acquire(crate::blocker::LOCK_TIMEOUT)?;
    add_domain_locked(domain)
}

fn add_domain_locked(domain: &str) -> io::Result<bool> {
    let canonical = validate_domain(domain)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let mut list = load_domains();
    if list.iter().any(|d| d == &canonical) {
        return Ok(false);
    }
    list.push(canonical);
    list.sort();
    list.dedup();
    save_domains(&list)?;
    Ok(true)
}

/// Remove a domain from the saved list under the same lock.
pub fn remove_domain(domain: &str) -> io::Result<()> {
    let _guard = crate::lock::ExclusiveLock::acquire(crate::blocker::LOCK_TIMEOUT)?;
    remove_domain_locked(domain)
}

fn remove_domain_locked(domain: &str) -> io::Result<()> {
    let canonical = validate_domain(domain)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let list: Vec<String> = load_domains()
        .into_iter()
        .filter(|d| d != &canonical)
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
/// than leaving the hosts file half managed. Domain preferences are only saved
/// after the hosts write succeeds.
pub fn apply(mode: Mode, domains: &[String]) -> io::Result<()> {
    let domains = canonicalize_domains(domains)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

    let original = fs::read_to_string(paths::hosts_path())?;
    let base = strip_block(&original)?;
    let eol = detect_eol(&original);
    let content = match mode {
        Mode::Blacklist => render_blacklist_with_eol(&base, &domains, eol),
        Mode::Whitelist => render_whitelist_with_eol(&base, &domains, eol),
    };

    write_hosts_checked(&content, Purpose::Arm, &base, &original)?;
    save_domains(&domains)?;
    flush_dns_cache();
    Ok(())
}

pub(crate) fn detect_eol(content: &str) -> &'static str {
    if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn push_line(out: &mut String, eol: &str, line: &str) {
    out.push_str(line);
    out.push_str(eol);
}

fn push_marker_prefix(out: &mut String, base: &str, eol: &str) {
    if !base.is_empty() && !base.ends_with('\n') {
        out.push_str(eol);
    }
}

/// Blacklist mode: block each listed domain and its common subdomain variants.
pub fn render_blacklist_with_base(base: &str, domains: &[String]) -> String {
    render_blacklist_with_eol(base, domains, "\n")
}

fn render_blacklist_with_eol(base: &str, domains: &[String], eol: &str) -> String {
    let mut out = base.to_string();
    push_marker_prefix(&mut out, base, eol);
    push_line(&mut out, eol, START_MARKER);
    for domain in domains {
        let trimmed = domain.trim();
        if trimmed.is_empty() {
            continue;
        }
        push_line(&mut out, eol, &format!("127.0.0.1 {}", trimmed));
        push_line(&mut out, eol, &format!("127.0.0.1 www.{}", trimmed));
        // Common subdomain variants (hosts files have no wildcards).
        for prefix in ["m.", "mobile.", "app."] {
            push_line(&mut out, eol, &format!("127.0.0.1 {}{}", prefix, trimmed));
        }
    }
    push_line(&mut out, eol, END_MARKER);
    out
}

/// Whitelist mode: block the popular-web feed except the allowed domains.
///
/// A hosts file cannot express "everything else", so this uses the top 100k
/// domains as the universe of the web. Allowed domains keep resolving; any
/// subdomain of an allowed domain stays open too.
pub fn render_whitelist_with_base(base: &str, allow: &[String]) -> String {
    render_whitelist_with_eol(base, allow, "\n")
}

fn render_whitelist_with_eol(base: &str, allow: &[String], eol: &str) -> String {
    let mut out = base.to_string();
    push_marker_prefix(&mut out, base, eol);
    push_line(&mut out, eol, START_MARKER);

    let allowed: Vec<String> = allow
        .iter()
        .map(|domain| domain.trim().to_ascii_lowercase())
        .filter(|domain| !domain.is_empty())
        .collect();
    let suffixes: Vec<String> = allowed
        .iter()
        .map(|domain| format!(".{}", domain))
        .collect();

    for line in WHITELIST_BASE.lines() {
        let domain = line.trim();
        if domain.is_empty() || domain.starts_with('#') {
            continue;
        }
        let is_allowed = allowed.iter().any(|entry| entry == domain)
            || suffixes
                .iter()
                .any(|suffix| domain.ends_with(suffix.as_str()));
        if is_allowed {
            continue;
        }
        push_line(&mut out, eol, &format!("127.0.0.1 {}", domain));
    }

    push_line(&mut out, eol, END_MARKER);
    out
}

/// Remove our managed section from the hosts file.
pub fn clean_block() -> io::Result<()> {
    let original = fs::read_to_string(paths::hosts_path())?;
    let base = strip_block(&original)?;
    write_hosts_checked(&base, Purpose::Restore, &base, &original)?;
    flush_dns_cache();
    Ok(())
}

/// Result of parsing the managed section.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedBlock {
    /// The file with every managed section removed, byte-for-byte outside the
    /// markers (line endings included).
    base: String,
    /// Number of managed sections found. Zero means the file is clean.
    sections: usize,
}

/// Single authoritative parser used for detection, validation and removal.
///
/// It rejects nested, unbalanced, duplicated (including two consecutive
/// balanced sections) and otherwise ambiguous marker layouts. Marker text inside
/// an unrelated comment is not a marker because only whole trimmed lines count.
fn parse_managed(content: &str) -> io::Result<ParsedBlock> {
    let mut base = String::with_capacity(content.len());
    let mut inside = false;
    let mut sections = 0usize;

    for (index, line) in content.split_inclusive('\n').enumerate() {
        let trimmed = line.trim();
        if trimmed == START_MARKER {
            if inside {
                return Err(malformed(
                    index,
                    "a second section starts before the first one ends",
                ));
            }
            if sections > 0 {
                return Err(malformed(index, "more than one managed section is present"));
            }
            inside = true;
            sections += 1;
            continue;
        }
        if trimmed == END_MARKER {
            if !inside {
                return Err(malformed(
                    index,
                    "an end marker has no matching start marker",
                ));
            }
            inside = false;
            continue;
        }
        if !inside {
            base.push_str(line);
        }
    }

    if inside {
        let last = content.lines().count().saturating_sub(1);
        return Err(malformed(last, "the section has no end marker"));
    }

    Ok(ParsedBlock { base, sections })
}

/// True when the hosts file currently contains our managed section.
///
/// Detection uses the same parser as removal. If the markers are damaged we
/// report `true` (the file still contains managed-looking entries) rather than
/// falsely claiming the machine is unblocked.
pub fn is_blocked() -> bool {
    let Ok(content) = fs::read_to_string(paths::hosts_path()) else {
        return false;
    };
    match parse_managed(&content) {
        Ok(parsed) => parsed.sections > 0,
        Err(_) => contains_marker(&content),
    }
}

fn contains_marker(content: &str) -> bool {
    content
        .lines()
        .map(str::trim)
        .any(|line| line == START_MARKER || line == END_MARKER)
}

/// Remove our section (if any) by returning everything outside the markers.
pub fn strip_block(content: &str) -> io::Result<String> {
    Ok(parse_managed(content)?.base)
}

/// Remove the Blocker managed section from the hosts file if present.
///
/// This runs during automatic recovery, so it uses exactly the same strict
/// parser and checked atomic writer as arming and lifting a block: ownership,
/// group, permissions, symbolic-link checks, external-change detection and the
/// recovery backup are all handled by [`write_hosts_checked`]. It is not a
/// generic metadata write, and it never repairs damaged markers — that is
/// `blocker repair`'s job, and doing it automatically could discard lines it
/// cannot attribute.
pub fn strip_managed_section() -> io::Result<()> {
    let target = paths::hosts_path();
    let content = fs::read_to_string(&target)?;
    let base = strip_block(&content)?;
    if base == content {
        return Ok(());
    }
    write_hosts_checked(&base, Purpose::Restore, &base, &content)?;
    flush_dns_cache();
    Ok(())
}

/// Deliberate, lossy recovery used only by `blocker repair`. It removes every
/// marker-delimited region and preserves unrelated lines and their endings.
///
/// Also used when rolling back a transaction whose hosts file was edited by
/// someone else: their unrelated lines must survive.
pub(crate) fn strip_block_lenient(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut inside = false;
    for line in content.split_inclusive('\n') {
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
        }
    }
    out
}

/// Render the managed section exactly as [`apply`] would for the same base and
/// mode. Used to prove whether the file still holds the transaction's own write
/// before a full-file restore is allowed.
pub(crate) fn render_managed(base: &str, mode: Mode, domains: &[String], eol: &str) -> String {
    match mode {
        Mode::Blacklist => render_blacklist_with_eol(base, domains, eol),
        Mode::Whitelist => render_whitelist_with_eol(base, domains, eol),
    }
}

/// Return the marker-delimited Blocker section (markers included), if the file
/// has one. Used to carry the previous session's block over a concurrent edit.
///
/// The layout is validated with the strict parser first: recovery must refuse to
/// guess which lines belonged to Blocker when the markers are damaged.
pub(crate) fn extract_managed_section(content: &str) -> io::Result<Option<String>> {
    if parse_managed(content)?.sections == 0 {
        return Ok(None);
    }
    let mut out = String::new();
    let mut inside = false;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == START_MARKER {
            inside = true;
        }
        if inside {
            out.push_str(line);
        }
        if inside && trimmed == END_MARKER {
            return Ok(Some(out));
        }
    }
    Ok(None)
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
fn write_hosts_checked(
    content: &str,
    purpose: Purpose,
    clean_base: &str,
    expected_current: &str,
) -> io::Result<()> {
    let target = paths::hosts_path();

    // An unreadable or missing hosts file is fatal: never overwrite blindly.
    let meta = fs::metadata(&target)?;
    if fs::symlink_metadata(&target)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to replace a symbolic link, which could redirect a privileged write.",
        ));
    }
    fs::create_dir_all(paths::state_dir())?;

    // Detect an external edit between the caller's read and this replacement.
    let current = fs::read_to_string(&target)?;
    if current != expected_current {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The hosts file changed while the operation was prepared; nothing was written. Try again.",
        ));
    }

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

    write_private_file(&backup, clean_base.as_bytes())?;
    let written = fs::read_to_string(&backup)?;
    if written != clean_base {
        return Err(io::Error::other(
            "Could not verify the hosts-file backup, so the hosts file was left untouched.",
        ));
    }
    Ok(())
}

/// Write a file with private permissions through a unique, exclusively-created
/// temporary file. Used for privileged state so a predictable `*.tmp` name can
/// never be pre-created as a symlink.
pub(crate) fn write_private_file(target: &Path, content: &[u8]) -> io::Result<()> {
    write_file_with_mode(target, content, 0o600)
}

/// Write non-secret metadata that the unprivileged GUI must be able to read.
/// Only the elevated helper can write it because the directory is root-owned.
pub(crate) fn write_public_file(target: &Path, content: &[u8]) -> io::Result<()> {
    write_file_with_mode(target, content, 0o644)
}

fn write_file_with_mode(target: &Path, content: &[u8], mode: u32) -> io::Result<()> {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = unique_temp_path(dir, "blocker-state");

    let result = (|| -> io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        {
            let _ = mode;
        }
        let mut file = options.open(&tmp)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The process umask must not make GUI-readable metadata unreadable.
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        }
        fs::rename(&tmp, target)?;
        sync_dir(dir);
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn unique_temp_path(dir: &Path, prefix: &str) -> PathBuf {
    dir.join(format!(
        "{}-{}-{}",
        prefix,
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ))
}

fn sync_dir(dir: &Path) {
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
}

fn atomic_replace(target: &Path, content: &str, meta: &fs::Metadata) -> io::Result<()> {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let tmp = unique_temp_path(dir, "hosts.blocker-tmp");

    let result: io::Result<()> = (|| {
        {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true); // Fail if it exists: no symlink swap.
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
        }

        fs::set_permissions(&tmp, meta.permissions())?;
        restore_owner(&tmp, meta);

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Foundation::BOOL;
            use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

            let target_wide: Vec<u16> = target
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let tmp_wide: Vec<u16> = tmp
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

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
                let _ = fs::remove_file(&tmp);
                return Err(error);
            }
        }

        #[cfg(not(windows))]
        {
            fs::rename(&tmp, target)?;
        }

        sync_dir(dir);
        Ok(())
    })();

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
    if let Ok(current) = fs::metadata(path)
        && current.uid() == uid
        && current.gid() == gid
    {
        return;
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

/// Resolve a system tool through trusted absolute directories instead of the
/// inherited `PATH`, so a hostile `PATH` entry cannot hijack a privileged
/// operation.
pub(crate) fn trusted_command(name: &str) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        for dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
            let candidate = PathBuf::from(dir).join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let candidate = root.join("System32").join(format!("{name}.exe"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Run a system tool with a bounded wait, using its trusted absolute path.
#[allow(dead_code)]
fn run_trusted(name: &str, args: &[&str]) {
    #[cfg(any(unix, windows))]
    {
        use std::process::Stdio;

        let Some(cmd) = trusted_command(name) else {
            return;
        };
        let mut child = match std::process::Command::new(cmd)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => return,
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (name, args);
    }
}

/// Function pointer type for a custom DNS flush implementation.
/// When null, the default trusted-command flush is used.
type DnsFlushFn = fn();
static DNS_FLUSH_OVERRIDE: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

static DNS_FLUSH_REQUESTS: AtomicUsize = AtomicUsize::new(0);
static DNS_FLUSH_REQUESTS_SKIPPED: AtomicUsize = AtomicUsize::new(0);
static DNS_FLUSH_OVERRIDE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// How many DNS flushes were requested, skipped, and overridden.
/// Exposed so the lifecycle suite can prove that a block never shells out
/// to the resolver under test while still asking for the flush that
/// production performs.
#[cfg(feature = "test-overrides")]
pub fn dns_flush_counters_for_tests() -> (usize, usize, usize) {
    (
        DNS_FLUSH_REQUESTS.load(Ordering::SeqCst),
        DNS_FLUSH_REQUESTS_SKIPPED.load(Ordering::SeqCst),
        DNS_FLUSH_OVERRIDE_COUNT.load(Ordering::SeqCst),
    )
}

/// Install a custom DNS flush function for testing.
/// The function must be a `fn()` with `'static` lifetime.
/// Returns the previous override, if any.
///
/// # Safety
/// The caller must ensure the function pointer remains valid for the
/// lifetime of the override. The override is process-wide.
#[cfg(feature = "test-overrides")]
pub unsafe fn set_dns_flush_override(flush_fn: DnsFlushFn) -> Option<DnsFlushFn> {
    let new_ptr = flush_fn as *const () as *mut ();
    let old_ptr = DNS_FLUSH_OVERRIDE.swap(new_ptr, Ordering::SeqCst);
    DNS_FLUSH_OVERRIDE_COUNT.fetch_add(1, Ordering::SeqCst);
    if old_ptr.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute::<*mut (), DnsFlushFn>(old_ptr) })
    }
}

/// Clear any DNS flush override, restoring the default trusted-command flush.
/// Returns the previous override, if any.
///
/// # Safety
/// This function modifies a global static. It is safe to call only when no
/// other thread is concurrently installing or using a DNS flush override.
/// The caller must ensure the returned function pointer (if any) remains
/// valid for its lifetime.
#[cfg(feature = "test-overrides")]
pub unsafe fn clear_dns_flush_override() -> Option<DnsFlushFn> {
    let old_ptr = DNS_FLUSH_OVERRIDE.swap(std::ptr::null_mut(), Ordering::SeqCst);
    if old_ptr.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute::<*mut (), DnsFlushFn>(old_ptr) })
    }
}

/// Best-effort DNS cache flush so hosts-file changes take effect immediately.
///
/// If a test (or integration harness) calls `set_dns_flush_override` with a
/// custom function, that function is used instead of the default
/// trusted-command flush. The override is process-wide and not thread-local;
/// tests must not run in parallel with different overrides.
#[allow(clippy::needless_return)]
pub fn flush_dns_cache() {
    DNS_FLUSH_REQUESTS.fetch_add(1, Ordering::SeqCst);

    // If an override is installed, call it and return.
    let override_ptr = DNS_FLUSH_OVERRIDE.load(Ordering::SeqCst);
    if !override_ptr.is_null() {
        let flush_fn: DnsFlushFn = unsafe { std::mem::transmute(override_ptr) };
        flush_fn();
        return;
    }

    // Default: production trusted-command flush.
    #[cfg(any(test, feature = "test-overrides"))]
    {
        #[cfg(feature = "test-overrides")]
        DNS_FLUSH_REQUESTS_SKIPPED.fetch_add(1, Ordering::SeqCst);
        return;
    }

    #[cfg(not(any(test, feature = "test-overrides")))]
    {
        #[cfg(target_os = "linux")]
        {
            run_trusted("resolvectl", &["flush-caches"]);
            run_trusted("systemd-resolve", &["--flush-caches"]);
        }
        #[cfg(target_os = "macos")]
        {
            run_trusted("dscacheutil", &["-flushcache"]);
            run_trusted("killall", &["-HUP", "mDNSResponder"]);
        }
        #[cfg(target_os = "windows")]
        {
            run_trusted("ipconfig", &["/flushdns"]);
        }
    }
}

/// Restore exact hosts-file bytes captured by a transaction journal, bypassing
/// marker parsing. The caller already holds the exclusive lock.
pub(crate) fn restore_hosts_content(expected_current: &str, content: &str) -> io::Result<()> {
    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_FAIL_HOSTS_RESTORE").is_some() {
        return Err(io::Error::other("injected hosts-restore failure"));
    }
    let target = paths::hosts_path();
    if fs::symlink_metadata(&target)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to restore over a symbolic link, which could redirect a privileged write.",
        ));
    }
    // Re-read the file content immediately before replacing to avoid a
    // race where an external editor changed the file between our initial read
    // and the atomic replacement. Test builds may inject a failure instead of
    // reading; a production build ignores the variable entirely.
    #[cfg(all(debug_assertions, feature = "test-overrides"))]
    if std::env::var_os("BLOCKER_FAIL_HOSTS_READ").is_some() {
        return Err(io::Error::other("injected hosts-read failure"));
    }
    let current = fs::read_to_string(&target).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("hosts file changed during restore: {error}"),
        )
    })?;
    // Validate that the current file still matches the expected content from
    // the reconciliation operation before performing the atomic replacement.
    if current != expected_current {
        return Err(io::Error::other(
            "The hosts file was edited outside Blocker during reconciliation; refusing to overwrite external changes.",
        ));
    }
    let meta = fs::metadata(&target)?;
    atomic_replace(&target, content, &meta)?;
    Ok(())
}

/// Repair options for safe recovery.
#[derive(Debug, Clone, Copy)]
pub struct RepairOptions {
    /// If true, only preview changes without writing.
    pub dry_run: bool,
    /// If true, skip confirmation prompt (for automated use).
    pub force: bool,
}

/// Cheap, dependency-free fingerprint used to detect hosts-file changes between
/// a repair preview and its confirmation.
pub fn hosts_fingerprint() -> io::Result<u64> {
    Ok(fingerprint(&fs::read_to_string(paths::hosts_path())?))
}

fn fingerprint(content: &str) -> u64 {
    // FNV-1a, 64-bit.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in content.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Explicit recovery for a damaged managed section: drop everything inside
/// marker pairs and rewrite the rest. Never runs automatically, because it can
/// discard lines it cannot attribute. A durable, verified copy of the damaged
/// file is kept in `state_dir/repair-backups/`.
pub fn repair_block() -> io::Result<()> {
    repair_block_with_expected(None)
}

/// Preview what repair would do, plus the fingerprint of the current file.
pub fn preview_repair_with_fingerprint() -> io::Result<(String, u64)> {
    let content = fs::read_to_string(paths::hosts_path())?;
    let base = strip_block_lenient(&content);
    let original_lines: Vec<&str> = content.lines().collect();
    let repaired_lines: Vec<&str> = base.lines().collect();

    let mut preview = String::from("The following lines would be removed by repair:\n");
    for line in original_lines {
        if !repaired_lines.contains(&line) {
            preview.push_str(&format!("  - {}\n", line));
        }
    }
    Ok((preview, fingerprint(&content)))
}

/// Preview what repair_block would do without making changes.
pub fn preview_repair() -> io::Result<String> {
    Ok(preview_repair_with_fingerprint()?.0)
}

/// Repair, refusing to act if the file changed since `expected` was captured.
pub fn repair_block_if_unchanged(expected: u64) -> io::Result<()> {
    repair_block_with_expected(Some(expected))
}

fn repair_block_with_expected(expected: Option<u64>) -> io::Result<()> {
    let _guard = crate::lock::ExclusiveLock::acquire(crate::blocker::LOCK_TIMEOUT)?;

    let hosts_path = paths::hosts_path();
    let content = fs::read_to_string(&hosts_path)?;
    if let Some(expected) = expected
        && fingerprint(&content) != expected
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The hosts file changed after the preview; nothing was repaired. Review it again.",
        ));
    }

    // Durable pre-repair backup: unique name, exclusive creation, verified.
    let dir = paths::repair_backup_dir();
    fs::create_dir_all(&dir)?;
    let backup_path = dir.join(format!(
        "hosts.damaged.{}.bak",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    write_private_file(&backup_path, content.as_bytes())?;
    let written = fs::read_to_string(&backup_path)?;
    if written != content {
        return Err(io::Error::other(
            "Could not verify the pre-repair backup; the hosts file was left untouched.",
        ));
    }

    let base = strip_block_lenient(&content);
    write_hosts_checked(&base, Purpose::Restore, &base, &content)?;
    flush_dns_cache();

    // Clean up session state (and any unfinished transaction journal, so an old
    // transaction cannot reapply what was just repaired) while keeping the
    // backup for unrelated lines this lossy repair discarded.
    crate::blocker::discard_session_state_locked()?;
    Ok(())
}

/// Path of the most recent pre-repair backup, if any.
pub fn latest_repair_backup() -> Option<PathBuf> {
    let dir = paths::repair_backup_dir();
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".bak"))
        })
        .collect();
    entries.sort();
    entries.pop()
}

/// Restore a pre-repair backup. Without an argument the latest backup is used.
/// Only files inside the repair-backup directory are accepted, so this cannot be
/// turned into an arbitrary file write by a crafted path.
pub fn restore_repair_backup(path: Option<&Path>) -> io::Result<PathBuf> {
    let _guard = crate::lock::ExclusiveLock::acquire(crate::blocker::LOCK_TIMEOUT)?;

    let dir = paths::repair_backup_dir();
    let canonical_dir = fs::canonicalize(&dir)?;
    let chosen = match path {
        Some(path) => path.to_path_buf(),
        None => latest_repair_backup().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "No repair backup is available.")
        })?,
    };
    let canonical = fs::canonicalize(&chosen)?;
    if !canonical.starts_with(&canonical_dir) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Refusing to restore a file outside the Blocker repair-backup directory.",
        ));
    }

    let content = fs::read_to_string(&canonical)?;

    // A pre-repair backup can contain an active Blocker section. Writing it back
    // and then deleting the session would recreate a block with no deadline and
    // no watcher, so only the unrelated entries are restored in that case. The
    // original backup is never modified, so the exact historical file is still
    // available for inspection.
    let has_managed_section = content
        .lines()
        .any(|line| line.trim() == START_MARKER || line.trim() == END_MARKER);
    let (restored, stripped) = if has_managed_section {
        let base = strip_block_lenient(&content);
        if base.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "That backup contains only a Blocker section; restoring it would recreate a block with no end time. The file was left untouched.",
            ));
        }
        (base, true)
    } else {
        (content, false)
    };

    let target = paths::hosts_path();
    let meta = fs::metadata(&target)?;
    atomic_replace(&target, &restored, &meta)?;
    sync_dir(target.parent().unwrap_or_else(|| Path::new(".")));
    flush_dns_cache();

    crate::blocker::discard_session_state_locked()?;

    if stripped {
        crate::blocker::record_recovery_error(&format!(
            "That repair backup contained a Blocker block. Only its unrelated entries were restored; the original backup is still at {}.",
            canonical.display()
        ));
    }
    Ok(canonical)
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
    fn strip_block_rejects_two_consecutive_balanced_sections() {
        let content = format!(
            "{START_MARKER}\n127.0.0.1 a.com\n{END_MARKER}\n{START_MARKER}\n127.0.0.1 b.com\n{END_MARKER}\n"
        );
        assert!(strip_block(&content).is_err());
    }

    #[test]
    fn strip_block_strips_balanced_markers() {
        let content =
            "127.0.0.1 localhost\n# BLOCKER START\n127.0.0.1 example.com\n# BLOCKER END\n";
        let result = strip_block(content).unwrap();
        assert!(result.contains("127.0.0.1 localhost"));
        assert!(!result.contains("127.0.0.1 example.com"));
        assert!(!result.contains(START_MARKER));
        assert!(!result.contains(END_MARKER));
    }

    #[test]
    fn strip_block_preserves_crlf_and_missing_final_newline() {
        let content =
            "127.0.0.1 localhost\r\n# BLOCKER START\r\n127.0.0.1 a.com\r\n# BLOCKER END\r\n# tail";
        let base = strip_block(content).unwrap();
        assert_eq!(base, "127.0.0.1 localhost\r\n# tail");
    }

    #[test]
    fn marker_text_inside_a_comment_is_not_a_marker() {
        let content = "127.0.0.1 localhost\n# mention # BLOCKER START here\n";
        let parsed = parse_managed(content).unwrap();
        assert_eq!(parsed.sections, 0);
        assert_eq!(parsed.base, content);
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
        assert!(normalize_domain("evil.com/").is_some());
        assert_eq!(
            normalize_domain("https://evil.com/path").as_deref(),
            Some("evil.com")
        );
        assert_eq!(
            normalize_domain("www.EVIL.COM").as_deref(),
            Some("evil.com")
        );
    }

    #[test]
    fn normalize_domain_handles_urls_and_ports() {
        assert_eq!(
            normalize_domain("https://user:pass@news.example.com:8443/a?b=1#c").as_deref(),
            Some("news.example.com")
        );
        assert!(normalize_domain("example.com:notaport").is_none());
        assert!(normalize_domain("example.com:99999").is_none());
        assert!(normalize_domain("127.0.0.1").is_none());
        assert!(normalize_domain("[::1]:80").is_none());
        assert!(normalize_domain("-bad.example.com").is_none());
        assert!(normalize_domain("bad-.example.com").is_none());
        assert!(normalize_domain("exa mple.com").is_none());
        assert!(normalize_domain("example.com/\u{0000}").is_none());
    }

    #[test]
    fn normalize_domain_converts_unicode_via_idna() {
        assert_eq!(
            normalize_domain("bücher.de").as_deref(),
            Some("xn--bcher-kva.de")
        );
        assert_eq!(
            normalize_domain("https://例え.jp/path").as_deref(),
            Some("xn--r8jz45g.jp")
        );
        assert_eq!(validate_domain("bücher.de").unwrap(), "xn--bcher-kva.de");
        assert!(validate_domain("not a domain").is_err());
    }

    #[test]
    fn overlong_labels_are_rejected() {
        let label = "a".repeat(64);
        assert!(normalize_domain(&format!("{label}.com")).is_none());
    }

    #[test]
    fn canonicalize_rejects_invalid_entries_instead_of_dropping_them() {
        let ok = canonicalize_domains(&["b.com".into(), "a.com".into(), "A.com".into()]).unwrap();
        assert_eq!(ok, vec!["a.com".to_string(), "b.com".to_string()]);
        assert!(canonicalize_domains(&["good.com".into(), "bad entry".into()]).is_err());
        assert!(canonicalize_domains(&[]).is_err());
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
    fn crlf_content_is_rendered_with_crlf() {
        let base = "127.0.0.1 localhost\r\n";
        let rendered = render_blacklist_with_eol(base, &["example.com".to_string()], "\r\n");
        assert!(rendered.contains("127.0.0.1 example.com\r\n"));
        assert!(!rendered.contains("example.com\n"));
    }

    #[test]
    fn flush_dns_cache_does_not_panic() {
        // Ensure tests never touch the real resolver cache.
        unsafe {
            std::env::set_var("BLOCKER_SKIP_DNS_FLUSH", "1");
        }
        flush_dns_cache();
        unsafe {
            std::env::remove_var("BLOCKER_SKIP_DNS_FLUSH");
        }
    }

    #[test]
    fn mode_parsing_round_trips() {
        assert_eq!(Mode::parse("whitelist"), Some(Mode::Whitelist));
        assert_eq!(Mode::parse("ALLOW"), Some(Mode::Whitelist));
        assert_eq!(Mode::parse("blacklist"), Some(Mode::Blacklist));
        assert_eq!(Mode::parse("nonsense"), None);
        assert_eq!(Mode::Blacklist.as_str(), "blacklist");
    }

    #[test]
    fn fingerprint_changes_when_content_changes() {
        assert_eq!(fingerprint("abc"), fingerprint("abc"));
        assert_ne!(fingerprint("abc"), fingerprint("abd"));
    }
}
