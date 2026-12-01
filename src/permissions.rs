use std::io;

/// Drop the hosts file to read-only so it cannot be edited casually while a
/// block is running. Windows has no equivalent bit, so this is a no-op there.
#[cfg(unix)]
pub fn lock() -> io::Result<()> {
    set_mode(0o444)
}

#[cfg(unix)]
pub fn unlock() -> io::Result<()> {
    set_mode(0o644)
}

#[cfg(unix)]
fn set_mode(mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(crate::paths::hosts_path(), perms)
}

#[cfg(not(unix))]
pub fn lock() -> io::Result<()> {
    Ok(())
}

#[cfg(not(unix))]
pub fn unlock() -> io::Result<()> {
    Ok(())
}
