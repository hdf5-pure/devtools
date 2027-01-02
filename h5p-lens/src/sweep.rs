use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use er::{
    Er, ErContextExt as _, ErErrorContextExt as _, ErResult, ErResultExt as _, ErTree, er_all,
    er_bail, er_new,
};

use crate::config::CorpusConfig;
use crate::manifest::{self, Manifest, ProbeOutput, ProbeReport, SCHEMA_VERSION};
use crate::process::{self, ProcessBounds, RunBoundedError};
use crate::yaml::{CorpusMetadata, FixtureClass};

#[derive(Er)]
pub enum OracleError {
    Crash,
    Reject,
}

pub trait ManifestOracle {
    fn probe_manifest(&self, path: &Path) -> ErResult<Manifest, OracleError>;
}

pub struct SubprocessOracle {
    program: PathBuf,
    prefix_args: Vec<OsString>,
    bounds: ProcessBounds,
}

impl SubprocessOracle {
    pub fn new(program: PathBuf, prefix_args: &[&str], bounds: ProcessBounds) -> Self {
        Self {
            program,
            prefix_args: prefix_args.iter().map(OsString::from).collect(),
            bounds,
        }
    }
}

impl ManifestOracle for SubprocessOracle {
    fn probe_manifest(&self, path: &Path) -> ErResult<Manifest, OracleError> {
        let mut args = self.prefix_args.clone();
        args.push(path.as_os_str().to_owned());

        let manifest: Result<Manifest, String> =
            process::run_bounded_json(&self.program, &args, self.bounds).er(OracleError::crash)?;
        manifest.er(OracleError::reject)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SweepSummary {
    pub total: usize,
    pub checked: usize,
    pub ignored: usize,
    pub ok: usize,
    pub err_open: usize,
    pub err_walk: usize,
    pub valid_ok: usize,
    pub expected_error: usize,
    pub corrupt_rejected: usize,
    pub corrupt_accepted: usize,
    pub diff_checked: usize,
    pub failed: usize,
}

impl SweepSummary {
    pub fn format_line(&self) -> String {
        let Self {
            total,
            checked,
            ignored,
            ok,
            err_open,
            err_walk,
            valid_ok,
            expected_error,
            corrupt_rejected,
            corrupt_accepted,
            diff_checked,
            failed,
        } = self;
        format!(
            "total={total} checked={checked} ignored={ignored} ok={ok} err:open={err_open} \
             err:walk={err_walk} valid_ok={valid_ok} expected_error={expected_error} \
             corrupt_rejected={corrupt_rejected} corrupt_accepted={corrupt_accepted} \
             diff_checked={diff_checked} failed={failed}"
        )
    }
}

#[derive(Er)]
pub struct FixtureError {
    pub path: String,
    pub msg: &'static str,
    pub expectation: Option<String>,
}

#[derive(Er)]
pub struct SweepError {
    pub work_dir: PathBuf,
    pub msg: &'static str,
}

pub fn run_sweep(
    work_dir: &Path,
    config_path: &Path,
    probe_bin: &Path,
    oracle: Option<&dyn ManifestOracle>,
) -> ErResult<(), SweepError> {
    let e = |msg| (work_dir, msg);

    let config = CorpusConfig::load(config_path).er(e("load config"))?;
    let meta = CorpusMetadata::load(work_dir).er(e("load expectations"))?;
    let files = discover_h5_files(work_dir).er(e("list corpus"))?;
    if files.is_empty() {
        er_bail!(e("no .h5 files"));
    }

    let bounds = ProcessBounds {
        timeout_seconds: config.corpus.timeout_seconds,
        virtual_memory_kib: config.corpus.virtual_memory_kib,
    };

    let mut summary = SweepSummary {
        total: files.len(),
        ..SweepSummary::default()
    };

    let mut failures = Vec::new();
    for (rel, abs) in &files {
        let failure = |msg| FixtureError::new(rel, msg, meta.format_diagnostic(rel));

        let class = meta.classify(rel);
        let ignored = config.ignore.contains_key(rel);
        let with_manifest = class == FixtureClass::Valid && oracle.is_some();

        let report = match run_probe(probe_bin, abs, bounds, with_manifest) {
            Ok(report) => report,
            Err(error) => {
                match error.top {
                    RunProbeError::Launch { .. } => er_bail!(error.er(e("run probe")), failures),
                    RunProbeError::File if ignored => summary.ignored += 1,
                    RunProbeError::File => failures.push(er_new!(failure("probe failed"), error)),
                }
                continue;
            }
        };

        if ignored {
            failures.push(er_new!(failure("stale [[ignore]], probe succeeded")));
        }

        let expected_err = config.expected_error.contains_key(rel);

        let (detail, msg) = match report {
            ProbeReport::Ok { manifest, .. } => {
                summary.ok += 1;
                if class == FixtureClass::Corrupt {
                    summary.corrupt_accepted += 1;
                }
                if class != FixtureClass::Valid {
                    continue;
                }
                summary.valid_ok += 1;
                if expected_err {
                    failures.push(er_new!(failure("stale [[expected_error]], file accepted")));
                }

                if let Some(oracle) = oracle {
                    summary.diff_checked += 1;
                    if let Err(error) = check_manifest(manifest.as_ref(), abs, oracle) {
                        failures.push(er_new!(failure("compare with libhdf5"), error));
                    }
                }
                continue;
            }
            ProbeReport::OpenError(msg) => {
                summary.err_open += 1;
                ("open failed on valid file", msg)
            }
            ProbeReport::WalkError(msg) => {
                summary.err_walk += 1;
                ("walk failed on valid file", msg)
            }
        };

        match class {
            FixtureClass::Valid if expected_err => summary.expected_error += 1,
            FixtureClass::Valid => failures.push(er_new!(failure(detail), msg)),
            FixtureClass::Corrupt => summary.corrupt_rejected += 1,
            FixtureClass::Other => {}
        }
    }

    check_stale_entries(&config, &meta, &files, &mut failures);
    summary.checked = summary.total - summary.ignored;
    summary.failed = failures.len() + usize::from(summary.checked == 0);

    let written = writeln!(io::stdout().lock(), "{}", summary.format_line());
    if summary.checked == 0 {
        let error = er_new!(e("all files ignored"), written);
        er_bail!(error, failures);
    }
    if let Err(error) = written {
        er_bail!(error.er(e("write summary")), failures);
    }

    er_all!(e("corpus checks failed"), failures)?;

    Ok(())
}

#[derive(Er)]
pub struct CompareError {
    pub msg: &'static str,
}

pub fn compare_file(
    file: &Path,
    probe_bin: &Path,
    work_dir: Option<&Path>,
    bounds: ProcessBounds,
    oracle: &dyn ManifestOracle,
    out: &mut dyn Write,
) -> ErResult<bool, CompareError> {
    emit(out, &format!("file: {}", file.display()))?;

    if let Some(root) = work_dir.filter(|p| p.exists()) {
        let meta = CorpusMetadata::load(root).er("load expectations")?;
        if let Ok(rel) = relative_posix_path(root, file) {
            emit(
                out,
                &format!(
                    "corpus_path: {rel} (class={})",
                    meta.classify(&rel).as_str()
                ),
            )?;
            if let Some(diag) = meta.format_diagnostic(&rel) {
                emit(out, &format!("expectation: {diag}"))?;
            }
        }
    }

    let report = run_probe(probe_bin, file, bounds, true).er("probe failed")?;
    let pure_manifest = match &report {
        ProbeReport::Ok { summary, manifest } => {
            emit(
                out,
                &format!(
                    "probe: ok groups={} datasets={} attrs={} bytes={} truncated={}",
                    summary.groups,
                    summary.datasets,
                    summary.attributes,
                    summary.bytes_read,
                    summary.truncated
                ),
            )?;
            Some(manifest.as_ref().er("probe omitted manifest")?)
        }
        ProbeReport::OpenError(msg) | ProbeReport::WalkError(msg) => {
            emit(out, &format!("probe: {} ({msg})", report.tag()))?;
            None
        }
    };

    out.flush().er("write output")?;

    let ok = match (pure_manifest, oracle.probe_manifest(file)) {
        (Some(pure), Ok(reference)) => {
            let diffs = manifest::diff_manifests(pure, &reference);
            if diffs.is_empty() {
                emit(out, "differential: match")?;
                true
            } else {
                emit(
                    out,
                    &format!("differential: mismatch ({} diffs)", diffs.len()),
                )?;
                for diff in diffs {
                    emit(out, &format!("  {diff}"))?;
                }
                false
            }
        }
        (None, Ok(_)) => {
            emit(out, "differential: pure err, oracle ok")?;
            false
        }
        (pure, Err(error)) => match (&error.top, pure) {
            (OracleError::Crash, _) => er_bail!("run libhdf5 oracle", error),
            (OracleError::Reject, Some(_)) => {
                er_bail!("probe accepted, libhdf5 rejected", error)
            }
            (OracleError::Reject, None) => {
                let line = format!("differential: both err\n{}", error.er_report());
                if let Err(write) = emit(out, &line) {
                    er_bail!(write, error);
                }

                true
            }
        },
    };

    Ok(ok)
}

fn emit(out: &mut dyn Write, line: &str) -> ErResult<(), CompareError> {
    writeln!(out, "{line}").er("write output")
}

#[derive(Er)]
pub struct SchemaVersionError {
    pub probe: PathBuf,
    pub found: u32,
    pub expected: u32,
}

#[derive(Er)]
pub enum RunProbeError {
    File,
    Launch { file: PathBuf },
}

fn run_probe(
    probe_bin: &Path,
    file: &Path,
    bounds: ProcessBounds,
    with_manifest: bool,
) -> ErResult<ProbeReport, RunProbeError> {
    let mut args: Vec<&OsStr> = Vec::with_capacity(3);
    if with_manifest {
        args.push(OsStr::new("--manifest"));
    }

    args.push(OsStr::new("--"));
    args.push(file.as_os_str());

    let output: ProbeOutput =
        process::run_bounded_json(probe_bin, &args, bounds).er_with(|err| match err {
            RunBoundedError::Fail { .. }
            | RunBoundedError::Json { .. }
            | RunBoundedError::Timeout { .. } => RunProbeError::File,
            RunBoundedError::Spawn { .. } | RunBoundedError::Wait { .. } => {
                RunProbeError::launch(file)
            }
        })?;

    if output.schema_version != SCHEMA_VERSION {
        er_bail!(
            RunProbeError::File,
            SchemaVersionError::new(probe_bin, output.schema_version, SCHEMA_VERSION)
        );
    }

    Ok(output.report)
}

#[derive(Er)]
pub struct CheckManifestError {
    pub msg: &'static str,
}

fn check_manifest(
    pure: Option<&Manifest>,
    file: &Path,
    oracle: &dyn ManifestOracle,
) -> ErResult<(), CheckManifestError> {
    let pure = pure.er("probe omitted manifest")?;
    let reference = oracle.probe_manifest(file).er("collect native manifest")?;
    let differences = manifest::diff_manifests(pure, &reference);
    er_all!("differential mismatch", differences)?;

    Ok(())
}

fn check_stale_entries(
    config: &CorpusConfig,
    meta: &CorpusMetadata,
    files: &BTreeMap<String, PathBuf>,
    failures: &mut Vec<ErTree<FixtureError>>,
) {
    let failure = |rel: &str, msg| FixtureError::new(rel, msg, meta.format_diagnostic(rel));

    for rel in config.ignore.keys() {
        if !files.contains_key(rel) {
            failures.push(er_new!(failure(rel, "[[ignore]] file missing")));
        }
    }

    for rel in config.expected_error.keys() {
        if !files.contains_key(rel) {
            failures.push(er_new!(failure(rel, "[[expected_error]] file missing")));
        } else if meta.classify(rel) != FixtureClass::Valid {
            failures.push(er_new!(failure(
                rel,
                "[[expected_error]] requires a valid file"
            )));
        }
    }
}

#[derive(Er)]
pub struct DiscoverError {
    pub path: PathBuf,
}

pub fn discover_h5_files(work_dir: &Path) -> ErResult<BTreeMap<String, PathBuf>, DiscoverError> {
    let mut found = BTreeMap::new();
    let mut stack = vec![work_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).er(&dir)? {
            let entry = entry.er(&dir)?;
            let path = entry.path();
            let ft = entry.file_type().er(&path)?;
            if ft.is_dir() {
                stack.push(path);
            } else if (ft.is_file() || (ft.is_symlink() && path.is_file()))
                && path.extension().and_then(OsStr::to_str) == Some("h5")
            {
                let rel = relative_posix_path(work_dir, &path).er(&path)?;
                found.insert(rel, path);
            }
        }
    }

    Ok(found)
}

#[derive(Er)]
pub struct RelativePathError {
    pub base: PathBuf,
    pub path: PathBuf,
}

fn relative_posix_path(base: &Path, path: &Path) -> ErResult<String, RelativePathError> {
    let rel = path.strip_prefix(base).er((base, path))?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}
