use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::ValueEnum;

use crate::hosts::{Mode, apply, clean_block};
use crate::permissions::{lock, unlock};
use crate::paths;

const PASSPHRASE_LEN: u16 = 10000;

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

/// Arm a block for `seconds`, writing the domain list, hosts section and the
/// unlock timestamp. Must run with elevated rights.
pub fn arm_block(seconds: u64, domains: &[String], mode: Mode) -> io::Result<()> {
    fs::create_dir_all(paths::state_dir())?;
    fs::write(paths::unlock_at_path(), (now_secs() + seconds).to_string())?;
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
    Ok(())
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
        eprintln!("warning: could not start the auto-unlock watcher: {}", error);
    }

    let label = match unit {
        Unit::Min => "minute(s)",
        Unit::Hour => "hour(s)",
    };
    println!("Blocked for {} {}. You can safely close this terminal.", amount, label);
}

/// Background watcher that lifts the block at the wall-clock unlock time.
pub fn wait_unlock() {
    let mut servers_started = false;

    loop {
        let Some(unlock_at) = armed_until() else {
            break;
        };

        if now_secs() >= unlock_at {
            let _ = disarm_block();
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

/// Interactive emergency unblock: type the passphrase, then lift the block.
pub fn set_unblock() {
    use crossterm::event::{read, Event, KeyCode};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

    if !io::stdin().is_terminal() {
        println!("This command needs an interactive terminal.");
        return;
    }

    println!("Type {} keystrokes to unblock...", PASSPHRASE_LEN);
    if enable_raw_mode().is_err() {
        eprintln!("Could not enter raw terminal mode.");
        return;
    }

    let mut count = 0u16;
    loop {
        if let Ok(Event::Key(event)) = read() {
            match event.code {
                KeyCode::Enter => {}
                KeyCode::Char(_) => {
                    count += 1;
                    print!("\rProgress: {}/{}", count, PASSPHRASE_LEN);
                    let _ = io::stdout().flush();
                }
                _ => {}
            }
        }

        if count >= PASSPHRASE_LEN {
            let _ = disable_raw_mode();
            println!("\r\nUnblocked");
            if let Err(error) = disarm_block() {
                eprintln!("Could not unblock: {} (are you root?)", error);
            }
            break;
        }
    }
}
