use std::fs;
use std::io;

use clap::ValueEnum;

use crate::paths;

pub const START_MARKER: &str = "# BLOCKER START";
pub const END_MARKER: &str = "# BLOCKER END";

/// How the site list is interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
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

/// Normalise user input such as `https://www.YouTube.com/watch?v=1` into `youtube.com`.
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
    if value.len() < 4 || !value.contains('.') || value.starts_with('.') || value.ends_with('.') {
        return None;
    }
    let valid = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    if !valid || value.contains("..") {
        return None;
    }
    Some(value)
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
    let list: Vec<String> = load_domains().into_iter().filter(|d| d != domain).collect();
    save_domains(&list)
}

pub fn list_domains() {
    for domain in load_domains() {
        println!("{}", domain);
    }
}

/// Write the hosts section for the given mode.
pub fn apply(mode: Mode, domains: &[String]) -> io::Result<()> {
    save_domains(domains)?;
    let base = current_base()?;
        let content = match mode {
        Mode::Blacklist => render_blacklist_with_base(&base, domains),
        Mode::Whitelist => render_whitelist_with_base(&base, domains),
    };

    let result = write_hosts(&content);
    flush_dns_cache();
    result
}

/// Blacklist mode: block each listed domain and its `www.` variant.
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

/// Read the hosts file and strip our managed section. Returns an error if the
/// file cannot be read, so we never silently treat an unreadable file as empty.
fn current_base() -> io::Result<String> {
    let content = fs::read_to_string(paths::hosts_path())?;
    Ok(strip_block(&content))
}

/// Remove our managed section from the hosts file.
pub fn clean_block() -> io::Result<()> {
    let base = current_base()?;
    let result = write_hosts(&base);
    flush_dns_cache();
    result
}

/// True when the hosts file currently contains our managed section.
pub fn is_blocked() -> bool {
    fs::read_to_string(paths::hosts_path())
        .map(|content| content.contains(START_MARKER))
        .unwrap_or(false)
}

/// Replace our section (if any) by everything outside the markers.
///
/// If markers are unbalanced (a START without a matching END, or vice versa),
/// the content is returned unchanged so we never silently discard data.
fn strip_block(content: &str) -> String {
    // First pass: check that every START has a matching END.
    let mut depth = 0i32;
    let mut balanced = true;
    for line in content.lines() {
        match line.trim() {
            START_MARKER => depth += 1,
            END_MARKER => {
                depth -= 1;
                if depth < 0 {
                    balanced = false;
                    break;
                }
            }
            _ => {}
        }
    }
    if !balanced || depth != 0 {
        // Unbalanced markers — return content unchanged to avoid data loss.
        return content.to_string();
    }

    // Second pass: strip the managed section.
    let mut out = String::new();
    let mut skip = false;

    for line in content.lines() {
        match line.trim() {
            START_MARKER => {
                skip = true;
                continue;
            }
            END_MARKER => {
                skip = false;
                continue;
            }
            _ => {}
        }
        if !skip {
            out.push_str(line);
            out.push('\n');
        }
    }

    out
}

/// Write the hosts file via a temporary file so a failure never leaves a
/// half-written file behind. Preserves the original file's permissions.
fn write_hosts(content: &str) -> io::Result<()> {
    let target = paths::hosts_path();

    // Create a backup of the current hosts file before overwriting.
    let backup = paths::state_dir().join("hosts.backup");
    let _ = fs::create_dir_all(paths::state_dir());
    if target.exists() {
        let _ = fs::copy(&target, &backup);
    }

    // Preserve original file metadata.
    let original_perms = fs::metadata(&target).ok().map(|m| m.permissions());

    let tmp = target.with_file_name("hosts.blocker-tmp");

    fs::write(&tmp, content)?;

    // Apply original permissions to the temp file before renaming.
    if let Some(ref perms) = original_perms {
        let _ = fs::set_permissions(&tmp, perms.clone());
    }

    match fs::rename(&tmp, &target) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Rename failed (e.g., cross-device); fall back to in-place write.
            let result = fs::write(&target, content);
            let _ = fs::remove_file(&tmp);
            if let Some(ref perms) = original_perms {
                let _ = fs::set_permissions(&target, perms.clone());
            }
            result
        }
    }
}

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
            assert!(!is_allowed, "allowed domain leaked into the block list: {host}");
        }
        // a very popular domain we did not allow must be blocked
        assert!(rendered.contains("127.0.0.1 facebook.com"));
        assert!(rendered.lines().count() > 10_000);
    }

    #[test]
    fn strip_block_returns_unchanged_on_unbalanced_start() {
        let content = "127.0.0.1 localhost\n# BLOCKER START\n127.0.0.1 example.com\n";
        assert_eq!(strip_block(content), content);
    }

    #[test]
    fn strip_block_returns_unchanged_on_unbalanced_end() {
        let content = "127.0.0.1 localhost\n127.0.0.1 example.com\n# BLOCKER END\n";
        assert_eq!(strip_block(content), content);
    }

    #[test]
    fn strip_block_strips_balanced_markers() {
        let content = "127.0.0.1 localhost\n# BLOCKER START\n127.0.0.1 example.com\n# BLOCKER END\n";
        let result = strip_block(content);
        assert!(result.contains("127.0.0.1 localhost"));
        assert!(!result.contains("127.0.0.1 example.com"));
        assert!(!result.contains(START_MARKER));
        assert!(!result.contains(END_MARKER));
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
