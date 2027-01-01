mod cargo_args;
mod cli;
mod git;
mod hdf5;
mod mutants;
mod prose;
mod release;
mod semver;
mod suites;
mod util;

use std::process::ExitCode;

use clap::Parser as _;

use crate::cli::{Cli, Command};

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Command::Hdf5 { command } => {
            hdf5::run(command).map_err(|e| e.er_report())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Prose { command } => prose::run(command).map_err(|e| e.er_report()),
        Command::Mutants(args) => mutants::run(args).map_err(|e| e.er_report()),
        Command::Semver(args) => {
            semver::run(args).map_err(|e| e.er_report())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Release { command } => {
            release::run(command).map_err(|e| e.er_report())?;
            Ok(ExitCode::SUCCESS)
        }
    }
}
