use std::path::PathBuf;

/// Location of the system hosts file for the current platform.
#[cfg(windows)]
pub fn hosts_path() -> PathBuf {
    let windir = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    windir.join(r"System32\drivers\etc\hosts")
}

#[cfg(not(windows))]
pub fn hosts_path() -> PathBuf {
    PathBuf::from("/etc/hosts")
}

/// Directory holding the domain list, unlock timestamp and TLS material.
/// Requires elevated rights to write, which is why every mutation happens
/// inside the elevated helper process.
#[cfg(windows)]
pub fn state_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("Blocker")
}

#[cfg(not(windows))]
pub fn state_dir() -> PathBuf {
    PathBuf::from("/etc/blocker")
}

pub fn domains_path() -> PathBuf {
    state_dir().join("domains.txt")
}

pub fn unlock_at_path() -> PathBuf {
    state_dir().join("unlock_at")
}

/// Unique identifier for the currently armed session. Used to prevent an older
/// watcher from disarming a newer block.
pub fn session_id_path() -> PathBuf {
    state_dir().join("session_id")
}

pub fn mode_path() -> PathBuf {
    state_dir().join("mode")
}

/// "1" when stopping a block early needs the keystroke passphrase.
pub fn passphrase_path() -> PathBuf {
    state_dir().join("require_passphrase")
}

/// How many keystrokes that passphrase needs.
pub fn passphrase_len_path() -> PathBuf {
    state_dir().join("passphrase_len")
}

pub fn ca_cert_path() -> PathBuf {
    state_dir().join("ca.crt")
}

pub fn ca_key_path() -> PathBuf {
    state_dir().join("ca.key")
}

pub fn server_cert_path() -> PathBuf {
    state_dir().join("server.crt")
}

pub fn server_key_path() -> PathBuf {
    state_dir().join("server.key")
}

pub fn san_conf_path() -> PathBuf {
    state_dir().join("san.cnf")
}
