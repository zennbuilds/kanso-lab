use clap::Parser;

use kanso_lab::try_vm::{self, TryCli};

fn main() {
    let cli = TryCli::parse();
    if let Err(err) = try_vm::run(&cli) {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}
