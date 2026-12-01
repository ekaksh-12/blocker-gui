use std::fs;
use std::io;

use crate::paths;

pub const START_MARKER: &str = "# BLOCKER START";
pub const END_MARKER: &str = "# BLOCKER END";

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

/// Domains currently configured for blocking.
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

/// The hosts content with our managed section appended.
pub fn render_block(domains: &[String]) -> String {
    let mut out = strip_block(&fs::read_to_string(paths::hosts_path()).unwrap_or_default());
    out.push_str(START_MARKER);
    out.push('\n');
    for domain in domains {
        out.push_str(&format!("127.0.0.1 {}\n", domain));
        out.push_str(&format!("127.0.0.1 www.{}\n", domain));
    }
    out.push_str(END_MARKER);
    out.push('\n');
    out
}

/// Block every configured domain (reads the state directory list).
pub fn apply_block() -> io::Result<()> {
    let domains = load_domains();
    write_hosts(&render_block(&domains))
}

/// Block an explicit list of domains, persisting it as the configured list.
pub fn apply_domains(domains: &[String]) -> io::Result<()> {
    save_domains(domains)?;
    write_hosts(&render_block(domains))
}

/// Remove our managed section from the hosts file.
pub fn clean_block() -> io::Result<()> {
    let current = fs::read_to_string(paths::hosts_path()).unwrap_or_default();
    write_hosts(&strip_block(&current))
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
