use clap::{Parser, Subcommand};

use crate::blocker::{Unit, kill_all, set_block, set_unblock, show_status, wait_unlock};
use crate::hosts::{Mode, add_domain, list_domains, normalize_domain, remove_domain};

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
    /// Show how long the current block has left
    Status,
    /// Internal: wait for the block to expire, then clean up
    #[command(hide = true)]
    WaitUnlock,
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
            Commands::Status => show_status(),
            Commands::WaitUnlock => wait_unlock(),
        }
    }
}

fn fail(error: std::io::Error) {
    eprintln!("Error: {}", error);
    eprintln!("This usually means the command needs elevated rights (sudo).");
    std::process::exit(1);
}
