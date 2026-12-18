mod cli;
mod doctor;
mod grid;
mod paths;
mod sandbox;
mod setup;
mod uninstall;
mod util;
mod vm;

use anyhow::Result;
use clap::Parser;

use crate::cli::{Cli, Command};
use crate::paths::LabPaths;

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let paths = LabPaths::resolve()?;

    match &cli.command {
        Command::Setup(args) => setup::run(&paths, args, cli.json),
        Command::Doctor => doctor::run(&paths, cli.json),
        Command::Sandbox { action } => sandbox::run(&paths, action, cli.json),
        Command::Vm { action } => vm::run(&paths, action, cli.json),
        Command::Uninstall(args) => uninstall::run(&paths, args, cli.json),
    }
}
