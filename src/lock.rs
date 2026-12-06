use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::paths;

/// Interprocess exclusive lock held for the whole of every privileged mutation.
///
/// Session IDs alone cannot stop a check-then-act race: two processes can both
/// read the same session ID and both decide they are allowed to restore the
/// hosts file. The session check and the restore therefore both happen while
/// this lock is held. The OS releases it when the process dies.
pub struct ExclusiveLock {
    file: fs::File,
}

impl ExclusiveLock {
    /// Block until the lock is free, or fail once `timeout` has passed.
    pub fn acquire(timeout: Duration) -> io::Result<Self> {
        // The lock lives beside the authoritative state, so the directory is
        // validated (ownership, mode, symlink) before a file is created in it.
        paths::ensure_state_dir()?;
        let path = paths::lock_path();
        let file = open_lock_file(&path)?;
        validate_lock_file(&file, &path)?;

        let deadline = Instant::now() + timeout;
        loop {
            if try_lock(&file)? {
                return Ok(Self { file });
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Another Blocker process is changing the hosts file right now. Try again in a moment.",
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        let _ = unlock_file(&self.file);
    }
}

/// A lock file that is not the file this process is holding is not a lock: a
/// symlink lets another principal choose the inode, and a swapped-in regular
/// file makes two processes wait on different locks for the same state.
#[cfg(unix)]
fn open_lock_file(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(path)
}

#[cfg(windows)]
fn open_lock_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

#[cfg(unix)]
fn validate_lock_file(file: &fs::File, path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a regular file; refusing to lock it.",
                path.display()
            ),
        ));
    }
    // Only root may own the file that arbitrates privileged mutations.
    if unsafe { libc::geteuid() } == 0 && meta.uid() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is owned by uid {} instead of root; refusing to lock it.",
                path.display(),
                meta.uid()
            ),
        ));
    }
    // Anyone who can write the lock file can replace it and hand out a second
    // lock. Write access belongs to the owner alone; waiting processes only need
    // read access, which `flock` grants regardless of the mode.
    let mode = meta.permissions().mode() & 0o7777;
    if mode & 0o077 != 0 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        let tightened = file.metadata()?.permissions().mode() & 0o7777;
        if tightened & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is mode {mode:o} and could not be restricted to 0600; refusing to lock it.",
                    path.display()
                ),
            ));
        }
    }
    let on_disk = fs::symlink_metadata(path)?;
    if on_disk.file_type().is_symlink()
        || on_disk.dev() != meta.dev()
        || on_disk.ino() != meta.ino()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} changed while it was being opened; refusing to lock it.",
                path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn validate_lock_file(file: &fs::File, path: &Path) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;

    /// `FILE_ATTRIBUTE_REPARSE_POINT`: a symlink or junction at the lock path
    /// would redirect the lock, exactly as on Unix.
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a plain file; refusing to lock it.",
                path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn open_lock_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

#[cfg(not(any(unix, windows)))]
fn validate_lock_file(file: &fs::File, path: &Path) -> io::Result<()> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a regular file; refusing to lock it.",
                path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn try_lock(file: &fs::File) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN || code == libc::EINTR => {
            Ok(false)
        }
        _ => Err(error),
    }
}

#[cfg(unix)]
fn unlock_file(file: &fs::File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn try_lock(file: &fs::File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if locked != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Ok(false)
    } else {
        Err(error)
    }
}

#[cfg(windows)]
fn unlock_file(file: &fs::File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let unlocked = unsafe {
        UnlockFileEx(
            file.as_raw_handle() as HANDLE,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if unlocked != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
