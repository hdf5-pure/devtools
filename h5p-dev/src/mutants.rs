use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use er::{Er, ErResult};
use regex::Regex;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::cli::{MutantsArgs, MutantsCommand};
use crate::util;

const PINNED_VERSION: &str = "27.1.0";
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Library packages the default `diff` run mutates.
const DIFF_PACKAGES: &[&str] = &[
    "hdf5-pure-core",
    "hdf5-pure-data",
    "hdf5-pure-engine",
    "hdf5-pure-filter",
    "hdf5-pure-format",
    "hdf5-pure-io",
    "hdf5-pure-metadata",
    "hdf5-pure-space",
];

/// Source globs the default `diff` run mutates.
const DIFF_FILES: &[&str] = &[
    "crates/hdf5-pure-core/src/**/*.rs",
    "crates/hdf5-pure-data/src/**/*.rs",
    "crates/hdf5-pure-filter/src/**/*.rs",
    "crates/hdf5-pure-format/src/**/*.rs",
    "crates/hdf5-pure-io/src/**/*.rs",
    "crates/hdf5-pure-metadata/src/**/*.rs",
    "crates/hdf5-pure-space/src/**/*.rs",
    "crates/hdf5-pure-engine/src/edit.rs",
    "crates/hdf5-pure-engine/src/edit/**/*.rs",
];

/// Core edit state-machine modules the `edit-core` run mutates.
const EDIT_CORE_FILES: &[&str] = &[
    "crates/hdf5-pure-engine/src/edit/commit/mod.rs",
    "crates/hdf5-pure-engine/src/edit/commit/publish.rs",
    "crates/hdf5-pure-engine/src/edit/commit/rollback.rs",
    "crates/hdf5-pure-engine/src/edit/paged_persistence.rs",
    "crates/hdf5-pure-engine/src/edit/paged_persistence/layout.rs",
    "crates/hdf5-pure-engine/src/edit/tail_recycling.rs",
    "crates/hdf5-pure-engine/src/edit/aggregation.rs",
    "crates/hdf5-pure-engine/src/edit/allocation.rs",
    "crates/hdf5-pure-engine/src/edit/reclaim.rs",
];

#[derive(Clone, Eq, Er, PartialEq)]
pub enum MutantsError {
    Failed { detail: String },
    Util,
}

pub fn run(args: MutantsArgs) -> ErResult<ExitCode, MutantsError> {
    let limit = parse_memory_max(&args.memory_max)?;
    // Holds the diff file until `cargo-mutants` exits.
    let mut _diff = None;
    let (selection, extra) = match args.command {
        MutantsCommand::Diff { base, args } => {
            let root = util::repo_root().map_err(|_| MutantsError::util())?;
            let diff = git_diff(&root, &base)?;
            if diff.as_file().metadata().is_ok_and(|m| m.len() == 0) {
                eprintln!("No diff against {base}; skipping mutation tests.");
                return Ok(ExitCode::SUCCESS);
            }
            let mut selection = default_selection(&args, DIFF_PACKAGES, DIFF_FILES, true);
            selection.push("--in-diff".to_owned());
            selection.push(diff.path().display().to_string());
            _diff = Some(diff);
            (selection, args)
        }
        MutantsCommand::Space { args } => (
            default_selection(&args, &["hdf5-pure-space"], &[], false),
            args,
        ),
        MutantsCommand::EditCore { args } => {
            let mut selection = default_selection(&args, &["hdf5-pure-engine"], &[], false);
            if !selects_features(&args) {
                selection.extend(["--features".to_owned(), "fs,deflate".to_owned()]);
            }
            for file in EDIT_CORE_FILES {
                selection.extend(["-f".to_owned(), (*file).to_owned()]);
            }
            selection.extend([
                "--cargo-test-arg=--lib".to_owned(),
                "--cargo-test-arg=edit::".to_owned(),
            ]);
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
    let binary = select_binary()?;
    let mut command = Command::new(&binary);
    command.arg("mutants").arg("--in-place").args(&selection);
    supervise(command, limit)
}

/// Write the diff of `base...HEAD` to a temporary file that `--in-diff` reads.
fn git_diff(root: &Path, base: &str) -> ErResult<tempfile::NamedTempFile, MutantsError> {
    let output = Command::new("git")
        .current_dir(root)
        .args(["diff", &format!("{base}...HEAD")])
        .output()
        .map_err(|e| MutantsError::failed(format!("failed to run git: {e}")))?;
    if !output.status.success() {
        return Err(MutantsError::failed(format!(
            "git diff {base}...HEAD failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
        .into());
    }
    let mut file = tempfile::NamedTempFile::new()
        .map_err(|e| MutantsError::failed(format!("failed to create a temporary file: {e}")))?;
    std::io::Write::write_all(&mut file, &output.stdout)
        .map_err(|e| MutantsError::failed(format!("failed to write the diff: {e}")))?;
    Ok(file)
}

/// The default `-p`, `--all-features` and `-f` selection, each skipped when `args` selects its own.
fn default_selection(
    args: &[String],
    packages: &[&str],
    files: &[&str],
    all_features: bool,
) -> Vec<String> {
    let mut selection = Vec::new();
    if selects_packages(args) {
        return selection;
    }
    for package in packages {
        selection.extend(["-p".to_owned(), (*package).to_owned()]);
    }
    if all_features && !selects_features(args) {
        selection.push("--all-features".to_owned());
    }
    if !selects_files(args) {
        for file in files {
            selection.extend(["-f".to_owned(), (*file).to_owned()]);
        }
    }
    selection
}

fn any_arg(args: &[String], flags: &[&str]) -> bool {
    args.iter().any(|arg| {
        flags
            .iter()
            .any(|flag| arg == flag || arg.strip_prefix(flag).is_some_and(|r| r.starts_with('=')))
    })
}

fn selects_packages(args: &[String]) -> bool {
    any_arg(args, &["-p", "--package", "--workspace"])
}

fn selects_features(args: &[String]) -> bool {
    any_arg(
        args,
        &["--features", "--all-features", "--no-default-features"],
    )
}

fn selects_files(args: &[String]) -> bool {
    any_arg(args, &["-f", "--file"])
}

/// Parse `8G`, `512M`, `2048K`, a byte count, or `off` (no limit).
fn parse_memory_max(text: &str) -> ErResult<Option<u64>, MutantsError> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(\d+)([KMGT]?)$").expect("valid regex"));
    if text == "off" {
        return Ok(None);
    }
    let invalid = || {
        MutantsError::failed(format!(
            "invalid memory limit '{text}': use e.g. 8G, 512M or off"
        ))
    };
    let upper = text.to_ascii_uppercase();
    let caps = re.captures(&upper).ok_or_else(invalid)?;
    let count: u64 = caps[1].parse().map_err(|_| invalid())?;
    let shift = match &caps[2] {
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => 0,
    };
    count
        .checked_mul(1 << shift)
        .map(Some)
        .ok_or_else(|| invalid().into())
}

fn normalize_version(output: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\d+(?:\.\d+)+").expect("valid regex"));
    re.find(output).map(|m| m.as_str().to_owned())
}

fn reported_version(binary: &Path) -> Option<String> {
    let output = Command::new(binary).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    normalize_version(&String::from_utf8_lossy(&output.stdout))
}

/// `CARGO_MUTANTS_BIN`, the binary beside `h5p-dev`, or `cargo-mutants` on `PATH`.
fn select_binary() -> ErResult<PathBuf, MutantsError> {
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
        if let Some(ver) = reported_version(&on_path)
            && ver != PINNED_VERSION
        {
            eprintln!("cargo-mutants {ver} on PATH differs from bundled {PINNED_VERSION}");
        }
        return Ok(on_path);
    }

    Err(MutantsError::failed(
        "cargo-mutants not found beside h5p-dev or on PATH (set CARGO_MUTANTS_BIN or install the h5p-dev release archive)",
    )
    .into())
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

/// Run `command`, and when `limit` is set, kill the largest descendant whenever the
/// resident memory of the whole process tree exceeds it. `cargo-mutants` reports a killed
/// test as a caught mutant, so a run that killed anything fails at the end.
fn supervise(mut command: Command, limit: Option<u64>) -> ErResult<ExitCode, MutantsError> {
    let mut child = command
        .spawn()
        .map_err(|e| MutantsError::failed(format!("failed to spawn cargo-mutants: {e}")))?;
    let mut killed: Vec<String> = Vec::new();
    let mut system = System::new()
        .map_err(|e| MutantsError::failed(format!("failed to read process information: {e}")))?;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| MutantsError::failed(format!("failed to wait on cargo-mutants: {e}")))?
        {
            break status;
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
                let name = process.name().to_string_lossy().into_owned();
                eprintln!(
                    "h5p-dev: process tree uses {} MiB over the {} MiB limit, killing {name} (pid {}, {} MiB)",
                    total >> 20,
                    limit >> 20,
                    victim.pid,
                    victim.memory >> 20,
                );
                process.kill();
                killed.push(format!(
                    "{name} (pid {}, {} MiB)",
                    victim.pid,
                    victim.memory >> 20
                ));
            }
        }
        thread::sleep(POLL_INTERVAL);
    };

    if !killed.is_empty() {
        eprintln!(
            "error: killed {} process(es) for exceeding the memory limit: {}; cargo-mutants may \
             report them as caught mutants, inspect mutants.out/log/ and raise --memory-max if needed",
            killed.len(),
            killed.join(", "),
        );
        return Ok(ExitCode::FAILURE);
    }
    Ok(match status.code() {
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn memory_limit_parses_units_and_off() {
        assert_eq!(parse_memory_max("off").ok(), Some(None));
        assert_eq!(parse_memory_max("8G").ok(), Some(Some(8 << 30)));
        assert_eq!(parse_memory_max("512m").ok(), Some(Some(512 << 20)));
        assert_eq!(parse_memory_max("4096").ok(), Some(Some(4096)));
        assert!(parse_memory_max("8GB").is_err());
        assert!(parse_memory_max("").is_err());
        assert!(parse_memory_max("99999999999T").is_err());
    }

    #[test]
    fn selection_defaults_yield_to_explicit_arguments() {
        let none = strings(&[]);
        let defaults = default_selection(&none, &["a"], &["x.rs"], true);
        assert_eq!(
            defaults,
            strings(&["-p", "a", "--all-features", "-f", "x.rs"])
        );

        let own_package = strings(&["--package=b"]);
        assert!(default_selection(&own_package, &["a"], &["x.rs"], true).is_empty());

        let own_features = strings(&["--features", "f"]);
        assert_eq!(
            default_selection(&own_features, &["a"], &[], true),
            strings(&["-p", "a"])
        );

        let own_files = strings(&["-f", "y.rs"]);
        assert_eq!(
            default_selection(&own_files, &["a"], &["x.rs"], true),
            strings(&["-p", "a", "--all-features"])
        );
    }

    #[test]
    fn flags_match_exactly_or_with_equals() {
        assert!(selects_packages(&strings(&["-p", "a"])));
        assert!(selects_packages(&strings(&["--workspace"])));
        assert!(!selects_packages(&strings(&["-pa"])));
        assert!(!selects_features(&strings(&["--features-x"])));
    }

    #[test]
    fn version_is_read_from_the_first_dotted_number() {
        assert_eq!(
            normalize_version("cargo-mutants 27.1.0\n").as_deref(),
            Some("27.1.0")
        );
        assert_eq!(normalize_version("nothing"), None);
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
