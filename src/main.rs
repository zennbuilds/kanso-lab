use anyhow::Result;
use clap::Parser;

use kanso_lab::cli::{Cli, Command};
use kanso_lab::paths::LabPaths;
use kanso_lab::{doctor, sandbox, setup, status, uninstall, vm};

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
        Command::Status => status::run_status(&paths, cli.json),
        Command::Prune(args) => status::run_prune(&paths, args, cli.json),
        Command::Sandbox { action } => sandbox::run(&paths, action, cli.json),
        Command::Vm { action } => vm::run(&paths, action, cli.json),
        Command::Uninstall(args) => uninstall::run(&paths, args, cli.json),
    }
}
