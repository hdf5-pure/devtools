mod cli;
mod config;
mod corpus;
mod manifest;
mod native;
mod process;
mod sweep;
mod yaml;

use std::env;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser as _;
use er::{Er, ErBorrowedPresentationExt as _, ErContextExt as _, ErMain, ErResult, er_bail};

use crate::cli::{Cli, Command};
use crate::config::{CorpusConfig, LoadConfigError};
use crate::manifest::ProbeLimits;
use crate::native::Libhdf5Oracle;
use crate::process::ProcessBounds;
use crate::sweep::{ManifestOracle, SubprocessOracle};

fn main() -> ErMain<ExitCode> {
    let cli = Cli::parse();
    match cli.command {
        Command::Fetch { clean } => {
            corpus::fetch_corpus(&cli.work_dir, &cli.config, clean).er(())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Corpus { hdf5_bindir, force } => {
            corpus::generate_corpus(&cli.work_dir, &cli.config, hdf5_bindir.as_deref(), force)
                .er(())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Sweep {
            probe,
            hdf5_bindir,
            no_diff,
            skip_setup,
        } => {
            if !skip_setup {
                corpus::generate_corpus(&cli.work_dir, &cli.config, hdf5_bindir.as_deref(), false)
                    .er(())?;
            }
            let oracle_inst = Libhdf5Oracle::default();
            let oracle: Option<&dyn ManifestOracle> =
                if no_diff { None } else { Some(&oracle_inst) };
            sweep::run_sweep(&cli.work_dir, &cli.config, &probe, oracle).er(())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Compare { probe, file } => {
            let ok = compare(&cli.work_dir, &cli.config, &probe, &file).er(())?;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Info { query } => {
            corpus::ensure_checkout(&cli.work_dir, &cli.config).er(())?;
            let output = corpus::format_info(&cli.work_dir, &query).er(())?;
            print!("{output}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Markers { file, args } => {
            let code = corpus::run_markers(&cli.work_dir, &cli.config, &file, &args).er(())?;
            Ok(exit_code_from_i32(code))
        }
        Command::Policy { file, args } => {
            let code = corpus::run_policy(&cli.work_dir, &cli.config, &file, &args).er(())?;
            Ok(exit_code_from_i32(code))
        }
        Command::Explain { file, args } => {
            let code = corpus::run_explain(&cli.work_dir, &cli.config, &file, &args).er(())?;
            Ok(exit_code_from_i32(code))
        }
        Command::Libhdf5Probe {
            file,
            hdf5_bindir,
            args,
        } => {
            let code = corpus::run_libhdf5_probe(
                &cli.work_dir,
                &cli.config,
                &file,
                hdf5_bindir.as_deref(),
                &args,
            )
            .er(())?;
            Ok(exit_code_from_i32(code))
        }
        Command::Diff { args } => {
            let code = corpus::run_diff(&cli.work_dir, &cli.config, &args).er(())?;
            Ok(exit_code_from_i32(code))
        }
        Command::Mutate { args } => {
            let code = corpus::run_mutate(&cli.work_dir, &cli.config, &args).er(())?;
            Ok(exit_code_from_i32(code))
        }
        Command::NativeManifest { file } => {
            print_native_manifest(&file).er(())?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[derive(Er)]
pub struct CompareCommandError {
    pub file: PathBuf,
}

fn compare(
    work_dir: &Path,
    config: &Path,
    probe: &Path,
    file: &Path,
) -> ErResult<bool, CompareCommandError> {
    let resolved = if file.try_exists().er(file)? {
        file.to_path_buf()
    } else {
        corpus::fetch_corpus(work_dir, config, false).er(file)?;
        corpus::resolve_file(work_dir, file).er(file)?
    };

    let bounds = load_bounds(config).er(file)?;
    let exe = env::current_exe().er(file)?;
    let oracle = SubprocessOracle::new(exe, &["_native-manifest", "--"], bounds);
    let mut stdout = io::stdout().lock();
    sweep::compare_file(
        &resolved,
        probe,
        Some(work_dir),
        bounds,
        &oracle,
        &mut stdout,
    )
    .er(file)
}

#[derive(Er)]
pub struct PrintNativeManifestError;

fn print_native_manifest(file: &Path) -> ErResult<(), PrintNativeManifestError> {
    let manifest = native::collect_manifest(file, ProbeLimits::default());
    let mut stdout = io::stdout().lock();

    if let Err(error) = serde_json::to_writer(&mut stdout, &manifest.as_ref().er_report()) {
        er_bail!((), [error, manifest]);
    }
    if let Err(error) = writeln!(stdout) {
        er_bail!((), [error, manifest]);
    }

    Ok(())
}

fn exit_code_from_i32(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

fn load_bounds(config_path: &Path) -> ErResult<ProcessBounds, LoadConfigError> {
    if !config_path.try_exists().er(config_path)? {
        return Ok(ProcessBounds::default());
    }

    let corpus = CorpusConfig::load(config_path)?.corpus;
    Ok(ProcessBounds {
        timeout_seconds: corpus.timeout_seconds,
        virtual_memory_kib: corpus.virtual_memory_kib,
    })
}
