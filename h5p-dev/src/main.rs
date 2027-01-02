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
use er::{ErContextExt as _, ErMain};

use crate::cli::{Cli, Command};

fn main() -> ErMain<ExitCode> {
    match Cli::parse().command {
        Command::Hdf5 { command } => hdf5::run(command).er(())?,
        Command::Prose { command } => return Ok(prose::run(command).er(())?),
        Command::Mutants(args) => return Ok(mutants::run(args).er(())?),
        Command::Semver(args) => semver::run(args).er(())?,
        Command::Release { command } => release::run(command).er(())?,
    }

    Ok(ExitCode::SUCCESS)
}
