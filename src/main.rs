mod cli;
mod hosts;
mod blocker;
mod paths;
mod permissions;
mod server;

use cli::Cli;
use clap::Parser;

fn main() {
    Cli::parse().run();
}