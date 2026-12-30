use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use er::{Er, ErContextExt as _, ErResult};

use crate::config::CorpusConfig;
use crate::manifest::{
    self, Manifest, NativeManifestReport, ProbeOutput, ProbeReport, SCHEMA_VERSION,
};
use crate::process::{self, ProbeExec, ProcessBounds};
use crate::yaml::{CorpusMetadata, FixtureClass};

#[derive(Clone, Eq, Er, PartialEq)]
pub enum SweepError {
    Config { path: PathBuf },
    Metadata { path: PathBuf },
    Discover { path: PathBuf },
    RunProbe { path: PathBuf },
    WriteOutput,
    EmptyCorpus { path: PathBuf },
}

pub trait ManifestOracle {
    fn probe_manifest(&self, path: &Path) -> OracleOutcome;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OracleOutcome {
    Ok(Manifest),
    Error(String),
    Crashed(String),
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
    fn probe_manifest(&self, path: &Path) -> OracleOutcome {
        let mut args = self.prefix_args.clone();
        args.push(path.as_os_str().to_owned());
        let exec = match process::run_bounded_command(&self.program, &args, self.bounds) {
            Ok(exec) => exec,
            Err(err) => return OracleOutcome::Crashed(err.er_report()),
        };
        let raw = match exec.into_result() {
            Ok(raw) => raw,
            Err(msg) => return OracleOutcome::Crashed(msg),
        };
        match serde_json::from_slice::<NativeManifestReport>(&raw) {
            Ok(NativeManifestReport::Ok(manifest)) => OracleOutcome::Ok(manifest),
            Ok(NativeManifestReport::Error(msg)) => OracleOutcome::Error(msg),
            Err(err) => OracleOutcome::Crashed(format!("malformed native manifest JSON: {err}")),
        }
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SweepReport {
    pub summary: SweepSummary,
    pub failures: Vec<String>,
}

pub fn run_sweep(
    work_dir: &Path,
    config_path: &Path,
    probe_bin: &Path,
    oracle: Option<&dyn ManifestOracle>,
) -> ErResult<SweepReport, SweepError> {
    let config = CorpusConfig::load(config_path).er(|| SweepError::config(config_path))?;
    let meta = CorpusMetadata::load(work_dir).er(|| SweepError::metadata(work_dir))?;
    let files = discover_h5_files(work_dir)?;
    if files.is_empty() {
        return Err(SweepError::empty_corpus(work_dir).into());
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
        let class = meta.classify(rel);
        let with_manifest = class == FixtureClass::Valid && oracle.is_some();
        let report = match run_probe(probe_bin, abs, bounds, with_manifest)? {
            Ok(report) => report,
            Err(err) => {
                if config.ignore.contains_key(rel) {
                    summary.ignored += 1;
                } else {
                    summary.checked += 1;
                    failures.push(format_failure(&meta, rel, &err));
                }
                continue;
            }
        };
        summary.checked += 1;
        if config.ignore.contains_key(rel) {
            failures.push(format_failure(
                &meta,
                rel,
                "stale [[ignore]]: probe exited cleanly",
            ));
        }

        let expected_err = config.expected_error.contains_key(rel);
        match report {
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
                    failures.push(format_failure(
                        &meta,
                        rel,
                        "stale [[expected_error]]: valid fixture returned ok",
                    ));
                }
                if let Some(oracle_fn) = oracle {
                    summary.diff_checked += 1;
                    match manifest {
                        Some(pure) => {
                            if let Some(msg) =
                                diff_against_oracle(&pure, abs, oracle_fn, &meta, rel)
                            {
                                failures.push(msg);
                            }
                        }
                        None => failures.push(format_failure(
                            &meta,
                            rel,
                            "probe omitted manifest under --manifest",
                        )),
                    }
                }
            }
            ProbeReport::OpenError(ref msg) | ProbeReport::WalkError(ref msg) => {
                if matches!(report, ProbeReport::OpenError(_)) {
                    summary.err_open += 1;
                } else {
                    summary.err_walk += 1;
                }
                match class {
                    FixtureClass::Valid if expected_err => summary.expected_error += 1,
                    FixtureClass::Valid => {
                        let detail = format!("valid fixture returned {}: {msg}", report.tag());
                        failures.push(format_failure(&meta, rel, &detail));
                    }
                    FixtureClass::Corrupt => summary.corrupt_rejected += 1,
                    FixtureClass::Other => {}
                }
            }
        }
    }

    check_stale_entries(&config, &meta, &files, &mut failures);
    if summary.checked == 0 {
        failures.push(format!(
            "no .h5 files checked (all {} ignored)",
            summary.total
        ));
    }
    summary.failed = failures.len();
    Ok(SweepReport { summary, failures })
}

pub fn compare_file(
    file: &Path,
    probe_bin: &Path,
    work_dir: Option<&Path>,
    bounds: ProcessBounds,
    oracle: &dyn ManifestOracle,
    out: &mut dyn Write,
) -> ErResult<bool, SweepError> {
    emit(out, &format!("file: {}", file.display()))?;
    if let Some(root) = work_dir.filter(|p| p.exists()) {
        let meta = CorpusMetadata::load(root).er(|| SweepError::metadata(root))?;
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
    let report = match run_probe(probe_bin, file, bounds, true)? {
        Ok(report) => report,
        Err(err) => {
            emit(out, &format!("probe: failed ({err})"))?;
            return Ok(false);
        }
    };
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
            manifest.as_ref()
        }
        ProbeReport::OpenError(msg) | ProbeReport::WalkError(msg) => {
            emit(out, &format!("probe: {} ({msg})", report.tag()))?;
            None
        }
    };
    out.flush().er(|| SweepError::WriteOutput)?;

    let ok = match (pure_manifest, oracle.probe_manifest(file)) {
        (Some(pure), OracleOutcome::Ok(reference)) => {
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
        (Some(_), OracleOutcome::Error(err)) => {
            emit(out, &format!("differential: pure ok, oracle err ({err})"))?;
            false
        }
        (None, OracleOutcome::Ok(_)) => {
            emit(out, "differential: pure err, oracle ok")?;
            false
        }
        (None, OracleOutcome::Error(err)) => {
            emit(out, &format!("differential: both err (oracle: {err})"))?;
            true
        }
        (_, OracleOutcome::Crashed(err)) => {
            emit(out, &format!("oracle: crashed ({err})"))?;
            false
        }
    };
    Ok(ok)
}

fn emit(out: &mut dyn Write, line: &str) -> ErResult<(), SweepError> {
    writeln!(out, "{line}").er(|| SweepError::WriteOutput)
}

fn run_probe(
    probe_bin: &Path,
    file: &Path,
    bounds: ProcessBounds,
    with_manifest: bool,
) -> ErResult<Result<ProbeReport, String>, SweepError> {
    let mut args: Vec<&OsStr> = Vec::with_capacity(3);
    if with_manifest {
        args.push(OsStr::new("--manifest"));
    }
    args.push(OsStr::new("--"));
    args.push(file.as_os_str());
    let exec = process::run_bounded_command(probe_bin, &args, bounds)
        .er(|| SweepError::run_probe(probe_bin))?;
    let raw = match exec {
        ProbeExec::Output(bytes) => bytes,
        other => return Ok(Err(other.into_result().unwrap_err())),
    };
    let output: ProbeOutput = match serde_json::from_slice(&raw) {
        Ok(out) => out,
        Err(err) => return Ok(Err(format!("malformed probe JSON: {err}"))),
    };
    if output.schema_version != SCHEMA_VERSION {
        return Ok(Err(format!(
            "probe schema_version {} != expected {SCHEMA_VERSION}",
            output.schema_version
        )));
    }
    Ok(Ok(output.report))
}

fn diff_against_oracle(
    pure: &Manifest,
    abs: &Path,
    oracle: &dyn ManifestOracle,
    meta: &CorpusMetadata,
    rel: &str,
) -> Option<String> {
    match oracle.probe_manifest(abs) {
        OracleOutcome::Ok(reference) => {
            let diffs = manifest::diff_manifests(pure, &reference);
            if diffs.is_empty() {
                None
            } else {
                Some(format_failure(
                    meta,
                    rel,
                    &format!("differential mismatch: {}", diffs.join("; ")),
                ))
            }
        }
        OracleOutcome::Error(err) => Some(format_failure(
            meta,
            rel,
            &format!("differential oracle error: {err}"),
        )),
        OracleOutcome::Crashed(err) => Some(format_failure(
            meta,
            rel,
            &format!("differential oracle crashed: {err}"),
        )),
    }
}

fn check_stale_entries(
    config: &CorpusConfig,
    meta: &CorpusMetadata,
    files: &BTreeMap<String, PathBuf>,
    failures: &mut Vec<String>,
) {
    for rel in config.ignore.keys() {
        if !files.contains_key(rel) {
            failures.push(format_failure(
                meta,
                rel,
                "stale [[ignore]]: file not found in corpus",
            ));
        }
    }
    for rel in config.expected_error.keys() {
        if !files.contains_key(rel) {
            failures.push(format_failure(
                meta,
                rel,
                "stale [[expected_error]]: file not found in corpus",
            ));
        } else if meta.classify(rel) != FixtureClass::Valid {
            failures.push(format_failure(
                meta,
                rel,
                "stale [[expected_error]]: fixture is not classified as valid",
            ));
        }
    }
}

fn format_failure(meta: &CorpusMetadata, rel: &str, detail: &str) -> String {
    match meta.format_diagnostic(rel) {
        Some(diag) => format!("{rel}: {detail} [{diag}]"),
        None => format!("{rel}: {detail}"),
    }
}

pub fn discover_h5_files(work_dir: &Path) -> ErResult<BTreeMap<String, PathBuf>, SweepError> {
    let mut found = BTreeMap::new();
    let mut stack = vec![work_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).er(|| SweepError::discover(&dir))? {
            let entry = entry.er(|| SweepError::discover(&dir))?;
            let path = entry.path();
            let ft = entry.file_type().er(|| SweepError::discover(&path))?;
            if ft.is_dir() {
                stack.push(path);
            } else if (ft.is_file() || (ft.is_symlink() && path.is_file()))
                && path.extension().and_then(OsStr::to_str) == Some("h5")
            {
                let rel = relative_posix_path(work_dir, &path)?;
                found.insert(rel, path);
            }
        }
    }
    Ok(found)
}

fn relative_posix_path(base: &Path, path: &Path) -> ErResult<String, SweepError> {
    let rel = path.strip_prefix(base).er(|| SweepError::discover(path))?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}
