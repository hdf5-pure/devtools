use std::env;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use er::{Er, ErContextExt as _, ErErrorContextExt as _, ErResult, er_all, er_bail};
use regex::Regex;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::cargo_args::Selected;
use crate::cli::{MutantsArgs, MutantsCommand};
use crate::git;
use crate::suites::Suites;
use crate::util;

const PINNED_VERSION: &str = "27.1.0";
const POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Er)]
pub struct MutantsError;

pub fn run(args: MutantsArgs) -> ErResult<ExitCode, MutantsError> {
    let limit = parse_memory_max(&args.memory_max).er(())?;
    // Holds the diff file until `cargo-mutants` exits.
    let mut _diff = None;
    let (selection, extra) = match args.command {
        MutantsCommand::Diff { base, args } => {
            let root = util::repo_root().er(())?;
            let suites = Suites::load(&root).er(())?;
            let diff = git_diff(&root, &base).er(())?;
            if diff.as_file().metadata().er(())?.len() == 0 {
                eprintln!("No changes since {base}. Skipping mutation tests.");
                return Ok(ExitCode::SUCCESS);
            }

            let mut selection = suites
                .diff
                .arguments(&root, Selected::in_args(&args))
                .er(())?;
            selection.push("--in-diff".to_owned());
            selection.push(diff.path().display().to_string());
            _diff = Some(diff);

            (selection, args)
        }
        MutantsCommand::Suite { name, args } => {
            let root = util::repo_root().er(())?;
            let suites = Suites::load(&root).er(())?;
            let selection = suites
                .suite(&name)
                .er(())?
                .arguments(&root, Selected::in_args(&args))
                .er(())?;
            (selection, args)
        }
        MutantsCommand::Run { args } => (Vec::new(), args),
    };

    finish(&extra, selection, limit)
}

fn finish(
    extra: &[String],
    mut selection: Vec<String>,
    limit: Option<u64>,
) -> ErResult<ExitCode, MutantsError> {
    selection.extend(extra.iter().cloned());
    let binary = select_binary().er(())?;
    let mut command = Command::new(&binary);
    command.arg("mutants").arg("--in-place").args(&selection);
    supervise(command, limit).er(())
}

#[derive(Er)]
pub struct GitDiffError {
    pub base: String,
    pub msg: &'static str,
}

/// Write the diff of `base...HEAD` to a temporary file that `--in-diff` reads.
fn git_diff(root: &Path, base: &str) -> ErResult<tempfile::NamedTempFile, GitDiffError> {
    let diff = git::at(root).diff_from_base(base).er((base, "diff"))?;

    let mut file = tempfile::NamedTempFile::new().er((base, "create temporary file"))?;
    file.write_all(diff.as_bytes()).er((base, "write diff"))?;

    Ok(file)
}

#[derive(Er)]
pub struct MemoryMaxError {
    pub text: String,
    #[er(default = "8G, 512M or off")]
    pub usage: &'static str,
}

/// Parse `8G`, `512M`, `2048K`, a byte count, or `off` (no limit).
fn parse_memory_max(text: &str) -> ErResult<Option<u64>, MemoryMaxError> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(\d+)([KMGT]?)$").expect("valid regex"));

    if text == "off" {
        return Ok(None);
    }

    let upper = text.to_ascii_uppercase();
    let caps = re.captures(&upper).er(text)?;
    let count: u64 = caps[1].parse().er(text)?;
    let shift = match &caps[2] {
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => 0,
    };

    count.checked_mul(1 << shift).map(Some).er(text)
}

#[derive(Er)]
pub struct SelectBinaryError {
    pub msg: &'static str,
}

/// `CARGO_MUTANTS_BIN`, the binary beside `h5p-dev`, or `cargo-mutants` on `PATH`.
fn select_binary() -> ErResult<PathBuf, SelectBinaryError> {
    if let Ok(explicit) = env::var("CARGO_MUTANTS_BIN")
        && !explicit.is_empty()
    {
        return Ok(PathBuf::from(explicit));
    }

    let bin_name = if cfg!(windows) {
        "cargo-mutants.exe"
    } else {
        "cargo-mutants"
    };

    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let bundled = dir.join(bin_name);
        if bundled.is_file() {
            return Ok(bundled);
        }
    }

    if let Some(on_path) = util::find_in_path("cargo-mutants") {
        match util::reported_version(&on_path, &["mutants", "--version"]) {
            Ok(ver) if ver == PINNED_VERSION => {}
            Ok(ver) => {
                eprintln!("cargo-mutants {ver} on PATH differs from bundled {PINNED_VERSION}");
            }
            Err(error) => eprintln!("{}", error.er_report()),
        }

        return Ok(on_path);
    }

    er_bail!("cargo-mutants not found");
}

/// A process as the watchdog sees it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Proc {
    pid: u32,
    parent: Option<u32>,
    memory: u64,
}

/// The resident memory of `root` and its descendants, and the largest of them.
fn tree_usage(procs: &[Proc], root: u32) -> (u64, Option<Proc>) {
    let mut members = vec![root];
    let mut grew = true;
    while grew {
        grew = false;
        for p in procs {
            if p.parent.is_some_and(|parent| members.contains(&parent)) && !members.contains(&p.pid)
            {
                members.push(p.pid);
                grew = true;
            }
        }
    }
    let tree = procs.iter().filter(|p| members.contains(&p.pid));
    let total = tree.clone().map(|p| p.memory).sum();
    // Spare the root: killing `cargo-mutants` itself would lose the whole run.
    let largest = tree
        .filter(|p| p.pid != root)
        .max_by_key(|p| p.memory)
        .copied();
    (total, largest)
}

#[derive(Er)]
pub struct MemoryLimitError {
    pub process: OsString,
    pub pid: u32,
    pub process_mib: u64,
    pub tree_mib: u64,
    pub limit_mib: u64,
    pub kill_sent: bool,
}

#[derive(Er)]
pub struct SuperviseError {
    pub msg: &'static str,
}

/// Run `command`, and when `limit` is set, kill the largest descendant whenever the
/// resident memory of the whole process tree exceeds it. `cargo-mutants` reports a killed
/// test as a caught mutant, so a run that killed anything fails at the end.
fn supervise(mut command: Command, limit: Option<u64>) -> ErResult<ExitCode, SuperviseError> {
    let mut system = System::new().er("read process information")?;
    let mut child = command.spawn().er("start cargo-mutants")?;
    let mut over_limit = Vec::new();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => er_bail!(error.er("wait for cargo-mutants"), over_limit),
        }

        if let Some(limit) = limit {
            system.refresh_processes_specifics(
                ProcessesToUpdate::All,
                true,
                ProcessRefreshKind::nothing().with_memory(),
            );
            let procs: Vec<Proc> = system
                .processes()
                .iter()
                .map(|(pid, p)| Proc {
                    pid: pid.as_u32(),
                    parent: p.parent().map(Pid::as_u32),
                    memory: p.memory(),
                })
                .collect();
            let (total, largest) = tree_usage(&procs, child.id());
            if total > limit
                && let Some(victim) = largest
                && let Some(process) = system.process(Pid::from_u32(victim.pid))
            {
                let name = process.name();
                eprintln!(
                    "h5p-dev: process tree uses {} MiB over the {} MiB limit, killing {} (pid {}, {} MiB)",
                    total >> 20,
                    limit >> 20,
                    name.to_string_lossy(),
                    victim.pid,
                    victim.memory >> 20,
                );
                let kill_sent = process.kill();
                over_limit.push(MemoryLimitError::new(
                    name,
                    victim.pid,
                    victim.memory >> 20,
                    total >> 20,
                    limit >> 20,
                    kill_sent,
                ));
            }
        }
        thread::sleep(POLL_INTERVAL);
    };

    er_all!(
        "memory limit exceeded, these may be reported as caught mutants, \
         inspect mutants.out/log/ and raise --memory-max if needed",
        over_limit
    )?;

    Ok(match status.code() {
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}

#[cfg(test)]
mod tests {
    use er::{ErTest, er_assert_err};

    use super::*;

    #[test]
    fn memory_limit_parses_units_and_off() -> ErTest {
        assert_eq!(parse_memory_max("off")?, None);
        assert_eq!(parse_memory_max("8G")?, Some(8 << 30));
        assert_eq!(parse_memory_max("512m")?, Some(512 << 20));
        assert_eq!(parse_memory_max("4096")?, Some(4096));

        for text in ["8GB", "", "99999999999T"] {
            er_assert_err!(parse_memory_max(text), MemoryMaxError { .. });
        }

        Ok(())
    }

    #[test]
    fn tree_usage_sums_descendants_and_spares_the_root() {
        let procs = [
            Proc {
                pid: 1,
                parent: None,
                memory: 1000,
            },
            Proc {
                pid: 10,
                parent: Some(1),
                memory: 300,
            },
            Proc {
                pid: 11,
                parent: Some(10),
                memory: 500,
            },
            Proc {
                pid: 12,
                parent: Some(10),
                memory: 100,
            },
            Proc {
                pid: 20,
                parent: Some(2),
                memory: 9000,
            },
        ];
        let (total, largest) = tree_usage(&procs, 10);
        assert_eq!(total, 900);
        assert_eq!(largest.map(|p| p.pid), Some(11));

        let (total, largest) = tree_usage(&procs, 12);
        assert_eq!(total, 100);
        assert_eq!(largest, None);
    }
}
