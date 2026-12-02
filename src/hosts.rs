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
    let content = match mode {
        Mode::Blacklist => render_blacklist(domains),
        Mode::Whitelist => render_whitelist(domains),
    };
    write_hosts(&content)
}

/// Block every configured domain (reads the state directory list).
pub fn apply_block() -> io::Result<()> {
    apply(Mode::Blacklist, &load_domains())
}

/// Block an explicit list of domains, persisting it as the configured list.
pub fn apply_domains(domains: &[String]) -> io::Result<()> {
    apply(Mode::Blacklist, domains)
}

/// Blacklist mode: block each listed domain and its `www.` variant.
pub fn render_blacklist(domains: &[String]) -> String {
    let mut out = current_base();
    out.push_str(START_MARKER);
    out.push('\n');
    for domain in domains {
        let trimmed = domain.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push_str(&format!("127.0.0.1 {}\n", trimmed));
        out.push_str(&format!("127.0.0.1 www.{}\n", trimmed));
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
pub fn render_whitelist(allow: &[String]) -> String {
    let mut out = current_base();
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

fn current_base() -> String {
    strip_block(&fs::read_to_string(paths::hosts_path()).unwrap_or_default())
}

/// Remove our managed section from the hosts file.
pub fn clean_block() -> io::Result<()> {
    write_hosts(&current_base())
}

/// True when the hosts file currently contains our managed section.
pub fn is_blocked() -> bool {
    fs::read_to_string(paths::hosts_path())
        .map(|content| content.contains(START_MARKER))
        .unwrap_or(false)
}

/// Replace our section (if any) by everything outside the markers.
fn strip_block(content: &str) -> String {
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
/// half-written file behind.
fn write_hosts(content: &str) -> io::Result<()> {
    let target = paths::hosts_path();
    let tmp = target.with_file_name("hosts.blocker-tmp");

    if fs::write(&tmp, content).is_err() {
        // Some platforms refuse a temp file next to hosts when only the file
        // itself is writable; fall back to writing in place.
        return fs::write(&target, content);
    }

    match fs::rename(&tmp, &target) {
        Ok(()) => Ok(()),
        Err(_) => {
            let result = fs::write(&target, content);
            let _ = fs::remove_file(&tmp);
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blacklist_blocks_listed_and_www_variant() {
        let rendered = render_blacklist(&["youtube.com".to_string()]);
        assert!(rendered.contains("127.0.0.1 youtube.com\n"));
        assert!(rendered.contains("127.0.0.1 www.youtube.com\n"));
        assert!(rendered.contains(START_MARKER));
        assert!(rendered.contains(END_MARKER));
    }

    #[test]
    fn whitelist_keeps_allowed_domains_out_of_the_block() {
        let allow = vec!["youtube.com".to_string(), "wikipedia.org".to_string()];
        let rendered = render_whitelist(&allow);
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
    fn mode_parsing_round_trips() {
        assert_eq!(Mode::parse("whitelist"), Some(Mode::Whitelist));
        assert_eq!(Mode::parse("ALLOW"), Some(Mode::Whitelist));
        assert_eq!(Mode::parse("blacklist"), Some(Mode::Blacklist));
        assert_eq!(Mode::parse("nonsense"), None);
        assert_eq!(Mode::Blacklist.as_str(), "blacklist");
    }
}
