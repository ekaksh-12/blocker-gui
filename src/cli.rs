use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::blocker::{Unit, kill_all, set_block, set_unblock, show_status, wait_unlock};
use crate::hosts::{
    Mode, add_domain, list_domains, normalize_domain, preview_repair_with_fingerprint,
    remove_domain, repair_block, repair_block_if_unchanged, restore_repair_backup,
};

#[derive(Parser)]
#[command(
    name = "blocker",
    version,
    about = "Block distracting sites by editing the system hosts file",
    long_about = None
)]
pub struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Add a domain to the block list
    Add { domain: String },
    /// Remove a domain from the block list
    Remove { domain: String },
    /// Print the domains in the block list
    List,
    /// Block for a duration. In whitelist mode the listed domains are the only
    /// ones that stay reachable.
    Block {
        amount: u64,
        unit: Unit,
        #[arg(long, value_enum, default_value_t = Mode::Blacklist)]
        mode: Mode,
    },
    /// Lift the current block (requires the keystroke passphrase)
    Unblock,
    /// Emergency stop: stop Blocker and lift any block, without the passphrase
    Kill,
    /// Repair a damaged Blocker section in the hosts file
    Repair {
        /// Preview changes without modifying the hosts file
        #[arg(long)]
        dry_run: bool,
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },
    /// Preview what repair would do without making changes
    RepairPreview,
    /// Restore a pre-repair hosts-file backup (latest by default)
    Restore {
        /// Explicit backup file inside the Blocker repair-backup directory
        path: Option<PathBuf>,
    },
    /// Show how long the current block has left
    Status,
    /// Internal: wait for the block to expire, then clean up
    #[command(hide = true)]
    WaitUnlock {
        /// Session that armed the block; a stale watcher refuses to disarm it
        session: Option<String>,
    },
}

impl Cli {
    pub fn run(self) {
        match self.command {
            Commands::Add { domain } => match normalize_domain(&domain) {
                Some(clean) => match add_domain(&clean) {
                    Ok(true) => println!("Added {}", clean),
                    Ok(false) => println!("{} is already in the list", clean),
                    Err(error) => fail(error),
                },
                None => {
                    eprintln!("'{}' does not look like a domain", domain);
                    std::process::exit(1);
                }
            },
            Commands::Remove { domain } => match normalize_domain(&domain) {
                Some(clean) => match remove_domain(&clean) {
                    Ok(()) => println!("Removed {}", clean),
                    Err(error) => fail(error),
                },
                None => {
                    eprintln!("'{}' does not look like a domain", domain);
                    std::process::exit(1);
                }
            },
            Commands::List => list_domains(),
            Commands::Block { amount, unit, mode } => set_block(amount, unit, mode),
            Commands::Unblock => set_unblock(),
            Commands::Kill => kill_all(),
            Commands::Repair { dry_run, force } => {
                if dry_run {
                    match preview_repair_with_fingerprint() {
                        Ok((preview, _)) => print!("{}", preview),
                        Err(error) => fail(error),
                    }
                } else if force {
                    match repair_block() {
                        Ok(()) => println!("Removed the Blocker section from the hosts file."),
                        Err(error) => fail(error),
                    }
                } else {
                    // Show preview and ask for confirmation. The fingerprint
                    // captured here is re-checked before writing, so an external
                    // edit between preview and confirmation aborts the repair.
                    match preview_repair_with_fingerprint() {
                        Ok((preview, fingerprint)) => {
                            print!("{}", preview);
                            println!("\nThis will modify the hosts file. Continue? [y/N] ");
                            use std::io::{self, Write};
                            io::stdout().flush().ok();
                            let mut input = String::new();
                            io::stdin().read_line(&mut input).ok();
                            if input.trim().eq_ignore_ascii_case("y") {
                                match repair_block_if_unchanged(fingerprint) {
                                    Ok(()) => {
                                        println!("Removed the Blocker section from the hosts file.")
                                    }
                                    Err(error) => fail(error),
                                }
                            } else {
                                println!("Aborted.");
                            }
                        }
                        Err(error) => fail(error),
                    }
                }
            }
            Commands::RepairPreview => match preview_repair_with_fingerprint() {
                Ok((preview, _)) => print!("{}", preview),
                Err(error) => fail(error),
            },
            Commands::Restore { path } => match restore_repair_backup(path.as_deref()) {
                Ok(restored) => println!("Restored {}", restored.display()),
                Err(error) => fail(error),
            },
            Commands::Status => show_status(),
            Commands::WaitUnlock { session } => wait_unlock(session),
        }
    }
}

fn fail(error: std::io::Error) {
    eprintln!("Error: {}", error);
    eprintln!("This usually means the command needs elevated rights (sudo).");
    std::process::exit(1);
}
