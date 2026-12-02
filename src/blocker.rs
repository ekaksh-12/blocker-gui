use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::ValueEnum;

use crate::hosts::{Mode, apply, clean_block};
use crate::paths;
use crate::permissions::{lock, unlock};

/// Default keystrokes needed to lift a block early, shared by the CLI and the GUI.
pub const PASSPHRASE_LEN: u16 = 10000;
/// Bounds for a custom passphrase length.
pub const PASSPHRASE_LEN_MIN: u16 = 1;
pub const PASSPHRASE_LEN_MAX: u16 = 50_000;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Unit {
    Min,
    Hour,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read the armed unlock timestamp, if any.
pub fn armed_until() -> Option<u64> {
    fs::read_to_string(paths::unlock_at_path())
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

/// Seconds left until the block lifts. `None` when nothing is armed.
pub fn remaining_seconds() -> Option<u64> {
    armed_until().map(|at| at.saturating_sub(now_secs()))
}

/// State of a block found on disk at startup, before anything has reconciled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pending {
    /// Nothing blocked in the hosts file.
    None,
    /// Hosts blocked and the deadline is still in the future.
    Active,
    /// Hosts blocked but the deadline is gone or already passed, so nothing
    /// would lift it any more (the watcher died with a reboot or a crash).
    Expired,
}

/// A reboot keeps `/etc/hosts` and the deadline but kills the watcher, so the
/// app reconciles this on launch.
pub fn pending_block() -> Pending {
    classify(crate::hosts::is_blocked(), remaining_seconds())
}

fn classify(blocked: bool, remaining: Option<u64>) -> Pending {
    if !blocked {
        return Pending::None;
    }
    match remaining {
        Some(left) if left > 0 => Pending::Active,
        _ => Pending::Expired,
    }
}

/// Persisted mode, so the CLI follows whatever the desktop app last used.
pub fn save_mode(mode: Mode) -> io::Result<()> {
    fs::create_dir_all(paths::state_dir())?;
    fs::write(paths::mode_path(), mode.as_str())
}

pub fn load_mode() -> Mode {
    fs::read_to_string(paths::mode_path())
        .ok()
        .and_then(|raw| Mode::parse(&raw))
        .unwrap_or(Mode::Blacklist)
}

/// Remember whether an early stop needs the keystroke passphrase.
pub fn save_passphrase_required(required: bool) -> io::Result<()> {
    // Prevent passphrase changes while a block is active so an armed session
    // cannot be weakened mid-block.
    if remaining_seconds().map(|left| left > 0).unwrap_or(false) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Passphrase settings cannot be changed while a block is active.",
        ));
    }
    fs::create_dir_all(paths::state_dir())?;
    fs::write(paths::passphrase_path(), if required { "1" } else { "0" })
}

pub fn passphrase_required() -> bool {
    fs::read_to_string(paths::passphrase_path())
        .map(|raw| raw.trim() == "1")
        .unwrap_or(false)
}

/// Remember how many keystrokes the passphrase needs.
pub fn save_passphrase_len(len: u16) -> io::Result<()> {
    // Prevent passphrase changes while a block is active.
    if remaining_seconds().map(|left| left > 0).unwrap_or(false) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Passphrase length cannot be changed while a block is active.",
        ));
    }
    fs::create_dir_all(paths::state_dir())?;
    let len = len.clamp(PASSPHRASE_LEN_MIN, PASSPHRASE_LEN_MAX);
    fs::write(paths::passphrase_len_path(), len.to_string())
}

/// Configured passphrase length, falling back to the default when unset.
pub fn passphrase_len() -> u16 {
    fs::read_to_string(paths::passphrase_len_path())
        .ok()
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .map(|len| len.clamp(PASSPHRASE_LEN_MIN, PASSPHRASE_LEN_MAX))
        .unwrap_or(PASSPHRASE_LEN)
}

/// Refuse an early exit that has not collected the whole passphrase. Used by the
/// desktop app both before elevating and again inside the elevated helper, so the
/// GUI cannot skip the check. Once the deadline has passed (or is missing after a
/// reboot) nothing is being cut short, so cleaning up is always allowed.
pub fn check_passphrase(typed: u64) -> Result<(), String> {
    let armed = remaining_seconds().map(|left| left > 0).unwrap_or(false);
    let needed = passphrase_len();
    if needs_more_keystrokes(armed, passphrase_required(), needed, typed) {
        return Err(format!(
            "Type the whole passphrase first: {} keystrokes ({} typed).",
            needed, typed
        ));
    }
    Ok(())
}

fn needs_more_keystrokes(armed: bool, required: bool, needed: u16, typed: u64) -> bool {
    armed && required && typed < u64::from(needed)
}

/// Arm a block for `seconds`, writing the domain list, hosts section and the
/// unlock timestamp. Must run with elevated rights.
pub fn arm_block(seconds: u64, domains: &[String], mode: Mode) -> io::Result<()> {
    fs::create_dir_all(paths::state_dir())?;
    fs::write(paths::unlock_at_path(), (now_secs() + seconds).to_string())?;
    // Generate a unique session ID so an older watcher can never disarm a newer block.
    let session_id = format!("{}-{}", now_secs(), std::process::id());
    fs::write(paths::session_id_path(), &session_id)?;
    save_mode(mode)?;
    apply(mode, domains)?;
    lock()?;
    crate::server::ensure_certs();
    Ok(())
}

/// Lift the block: restore hosts, unlock the file and forget the timestamp.
pub fn disarm_block() -> io::Result<()> {
    unlock()?;
    clean_block()?;
    let _ = fs::remove_file(paths::unlock_at_path());
    let _ = fs::remove_file(paths::session_id_path());
    Ok(())
}

/// Emergency stop for when the app misbehaves: restore the hosts file first (so
/// nothing stays blocked even if the kill below misfires), then stop the desktop
/// app. The watcher sees the missing deadline and exits by itself, which also
/// closes its focus-page servers. No passphrase: this is the way out.
pub fn kill_all() {
    match disarm_block() {
        Ok(()) => println!("Hosts file restored and the block lifted."),
        Err(error) => {
            eprintln!("Could not restore the hosts file: {}", error);
            eprintln!(
                "Run this with elevated rights (sudo on Linux/macOS, an administrator prompt on Windows)."
            );
            std::process::exit(1);
        }
    }

    // Say it before stopping anything: when this very process is the desktop
    // binary, the kill below may take it down too.
    println!("Blocker is stopped. Nothing is being blocked.");
    let _ = io::stdout().flush();
    let _ = stop_desktop_app();
}

/// Kill the GUI by exact process name — never by pattern, so unrelated processes
/// are left alone. Returns true when something was actually stopped.
#[cfg(unix)]
fn stop_desktop_app() -> bool {
    let me = std::process::id().to_string();
    let mut hit = false;
    for name in ["blocker-desktop", "Blocker"] {
        let Ok(output) = Command::new("pgrep").args(["-x", name]).output() else {
            continue;
        };
        for pid in String::from_utf8_lossy(&output.stdout).split_whitespace() {
            if pid == me {
                continue;
            }
            if matches!(Command::new("kill").arg(pid).status(), Ok(status) if status.success()) {
                hit = true;
            }
        }
    }
    hit
}

#[cfg(windows)]
fn stop_desktop_app() -> bool {
    let mut hit = false;
    for image in ["Blocker.exe", "blocker-desktop.exe"] {
        let status = Command::new("taskkill")
            .args(["/IM", image, "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if matches!(status, Ok(status) if status.success()) {
            hit = true;
        }
    }
    hit
}

#[cfg(not(any(unix, windows)))]
fn stop_desktop_app() -> bool {
    false
}

/// Spawn a process that outlives the caller, so the auto-unlock watcher keeps
/// running after the terminal or GUI exits.
pub fn spawn_detached(exe: &Path, args: &[&str]) -> io::Result<()> {
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    command.spawn().map(|_| ())
}

/// Path of the currently running executable, used to re-launch ourselves as the
/// elevation helper and as the unlock watcher.
pub fn current_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("blocker"))
}

/// CLI entry point: block for a duration and start the detached watcher.
pub fn set_block(amount: u64, unit: Unit, mode: Mode) {
    let seconds = match unit {
        Unit::Min => amount * 60,
        Unit::Hour => amount * 3600,
    };

    if let Err(error) = arm_block(seconds, &crate::hosts::load_domains(), mode) {
        eprintln!("Could not start the block: {}", error);
        eprintln!("Try running this command with elevated rights (sudo on Linux/macOS).");
        std::process::exit(1);
    }

    let exe = current_exe();
    if let Err(error) = spawn_detached(&exe, &["wait-unlock"]) {
        eprintln!(
            "warning: could not start the auto-unlock watcher: {}",
            error
        );
        eprintln!("Rolling back the block since the watcher could not start.");
        let _ = disarm_block();
        std::process::exit(1);
    }

    let label = match unit {
        Unit::Min => "minute(s)",
        Unit::Hour => "hour(s)",
    };
    println!(
        "Blocked for {} {}. You can safely close this terminal.",
        amount, label
    );
}

/// Background watcher that lifts the block at the wall-clock unlock time.
pub fn wait_unlock() {
    // Capture our session ID at startup so we never disarm a newer block.
    let my_session = std::fs::read_to_string(paths::session_id_path()).unwrap_or_default();

    let mut servers_started = false;

    loop {
        // If a newer block has been armed, our session is stale — exit without disarming.
        if !my_session.is_empty() {
            let current = std::fs::read_to_string(paths::session_id_path()).unwrap_or_default();
            if current != my_session {
                break;
            }
        }
        let Some(unlock_at) = armed_until() else {
            break;
        };

        if now_secs() >= unlock_at {
            // Retry disarm on failure instead of silently giving up.
            for attempt in 0..5 {
                if disarm_block().is_ok() {
                    break;
                }
                if attempt < 4 {
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
            break;
        }

        if !servers_started {
            crate::server::ensure_certs();
            crate::server::start_block_servers();
            servers_started = true;
        }

        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Human readable status, printed by `blocker status`.
pub fn show_status() {
    match remaining_seconds() {
        None => println!("No active block."),
        Some(0) => println!("Block timer has expired (unlocking shortly)."),
        Some(remaining) => {
            let hours = remaining / 3600;
            let mins = (remaining % 3600) / 60;
            let secs = remaining % 60;
            if hours > 0 {
                println!("Time remaining: {}h {}m {}s", hours, mins, secs);
            } else if mins > 0 {
                println!("Time remaining: {}m {}s", mins, secs);
            } else {
                println!("Time remaining: {}s", secs);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_state_covers_reboot_leftovers() {
        assert_eq!(classify(false, Some(300)), Pending::None);
        assert_eq!(classify(true, Some(300)), Pending::Active);
        assert_eq!(classify(true, Some(0)), Pending::Expired);
        assert_eq!(classify(true, None), Pending::Expired);
    }

    #[test]
    fn passphrase_only_guards_an_armed_block() {
        assert!(needs_more_keystrokes(true, true, 100, 99));
        assert!(!needs_more_keystrokes(true, true, 100, 100));
        assert!(!needs_more_keystrokes(true, false, 100, 0));
        // A leftover block from before a reboot is cleaned up without typing.
        assert!(!needs_more_keystrokes(false, true, 100, 0));
    }
}

/// Interactive emergency unblock: type the passphrase, then lift the block.
pub fn set_unblock() {
    use crossterm::event::{Event, KeyCode, read};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

    if !io::stdin().is_terminal() {
        println!("This command needs an interactive terminal.");
        return;
    }

    let needed = passphrase_len();
    println!("Type {} keystrokes to unblock...", needed);
    if enable_raw_mode().is_err() {
        eprintln!("Could not enter raw terminal mode.");
        return;
    }

    let mut count = 0u16;
    loop {
        if let Ok(Event::Key(event)) = read() {
            // Only count genuine key presses, not OS key-repeat events.
            if event.kind != crossterm::event::KeyEventKind::Press {
                continue;
            }
            match event.code {
                KeyCode::Enter => {}
                KeyCode::Char(_) => {
                    count += 1;
                    print!("\rProgress: {}/{}", count, needed);
                    let _ = io::stdout().flush();
                }
                _ => {}
            }
        }

        if count >= needed {
            let _ = disable_raw_mode();
            println!("\r\nUnblocked");
            if let Err(error) = disarm_block() {
                eprintln!("Could not unblock: {} (are you root?)", error);
            }
            break;
        }
    }
}
