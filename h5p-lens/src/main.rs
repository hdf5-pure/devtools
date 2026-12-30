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
use std::path::Path;
use std::process::ExitCode;

use clap::Parser as _;

use crate::cli::{Cli, Command};
use crate::config::CorpusConfig;
use crate::manifest::{NativeManifestReport, ProbeLimits};
use crate::native::Libhdf5Oracle;
use crate::process::ProcessBounds;
use crate::sweep::{ManifestOracle, SubprocessOracle};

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
        Command::Fetch { clean } => {
            corpus::fetch_corpus(&cli.work_dir, &cli.config, clean).map_err(|e| e.er_report())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Corpus { hdf5_bindir, force } => {
            corpus::generate_corpus(&cli.work_dir, &cli.config, hdf5_bindir.as_deref(), force)
                .map_err(|e| e.er_report())?;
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
                    .map_err(|e| e.er_report())?;
            }
            let oracle_inst = Libhdf5Oracle::default();
            let oracle: Option<&dyn ManifestOracle> =
                if no_diff { None } else { Some(&oracle_inst) };
            let report = sweep::run_sweep(&cli.work_dir, &cli.config, &probe, oracle)
                .map_err(|e| e.er_report())?;
            println!("{}", report.summary.format_line());
            for failure in &report.failures {
                eprintln!("FAIL: {failure}");
            }
            Ok(if report.failures.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Compare { probe, file } => {
            let resolved = if file.exists() {
                file
            } else {
                corpus::fetch_corpus(&cli.work_dir, &cli.config, false)
                    .map_err(|e| e.er_report())?;
                corpus::resolve_file(&cli.work_dir, &file).map_err(|e| e.er_report())?
            };
            let bounds = load_bounds(&cli.config);
            let exe = env::current_exe().map_err(|e| format!("cannot locate current exe: {e}"))?;
            let oracle = SubprocessOracle::new(exe, &["_native-manifest", "--"], bounds);
            let mut stdout = io::stdout().lock();
            let ok = sweep::compare_file(
                &resolved,
                &probe,
                Some(&cli.work_dir),
                bounds,
                &oracle,
                &mut stdout,
            )
            .map_err(|e| e.er_report())?;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Info { query } => {
            corpus::ensure_checkout(&cli.work_dir, &cli.config).map_err(|e| e.er_report())?;
            let output = corpus::format_info(&cli.work_dir, &query).map_err(|e| e.er_report())?;
            print!("{output}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Markers { file, args } => {
            let code = corpus::run_markers(&cli.work_dir, &cli.config, &file, &args)
                .map_err(|e| e.er_report())?;
            Ok(exit_code_from_i32(code))
        }
        Command::Policy { file, args } => {
            let code = corpus::run_policy(&cli.work_dir, &cli.config, &file, &args)
                .map_err(|e| e.er_report())?;
            Ok(exit_code_from_i32(code))
        }
        Command::Explain { file, args } => {
            let code = corpus::run_explain(&cli.work_dir, &cli.config, &file, &args)
                .map_err(|e| e.er_report())?;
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
            .map_err(|e| e.er_report())?;
            Ok(exit_code_from_i32(code))
        }
        Command::Diff { args } => {
            let code =
                corpus::run_diff(&cli.work_dir, &cli.config, &args).map_err(|e| e.er_report())?;
            Ok(exit_code_from_i32(code))
        }
        Command::Mutate { args } => {
            let code =
                corpus::run_mutate(&cli.work_dir, &cli.config, &args).map_err(|e| e.er_report())?;
            Ok(exit_code_from_i32(code))
        }
        Command::NativeManifest { file } => {
            let report = match native::collect_manifest(&file, ProbeLimits::default()) {
                Ok(manifest) => NativeManifestReport::Ok(manifest),
                Err(err) => NativeManifestReport::Error(err.er_report()),
            };
            let mut stdout = io::stdout().lock();
            serde_json::to_writer(&mut stdout, &report)
                .map_err(|e| format!("failed to serialize native manifest: {e}"))?;
            writeln!(stdout).map_err(|e| format!("failed to write stdout: {e}"))?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn exit_code_from_i32(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

fn load_bounds(config_path: &Path) -> ProcessBounds {
    CorpusConfig::load(config_path)
        .map(|c| ProcessBounds {
            timeout_seconds: c.corpus.timeout_seconds,
            virtual_memory_kib: c.corpus.virtual_memory_kib,
        })
        .unwrap_or_default()
}
