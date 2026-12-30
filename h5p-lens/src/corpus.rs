use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use er::{Er, ErContextExt as _, ErResult};

use crate::config::{CorpusConfig, CorpusSettings};

const DEFAULT_PYTHON_VERSION: &str = "3.13";
const DEFAULT_NUMPY_VERSION: &str = "2.6.0";
const STAMP_FILE: &str = ".h5lens-corpus-stamp";

#[derive(Clone, Eq, Er, PartialEq)]
pub enum CorpusError {
    Config { path: PathBuf },
    Io { path: PathBuf },
    NotFound { path: PathBuf },
    CommandFailed { command: String },
    WorkDirNotGit { path: PathBuf },
}

pub fn resolve_file(work_dir: &Path, file: &Path) -> ErResult<PathBuf, CorpusError> {
    for candidate in [
        file.to_path_buf(),
        work_dir.join(file),
        work_dir.join("h5policy/tests").join(file),
    ] {
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(CorpusError::not_found(file).into())
}

pub fn fetch_corpus(work_dir: &Path, config_path: &Path, clean: bool) -> ErResult<(), CorpusError> {
    let config = CorpusConfig::load(config_path).er(|| CorpusError::config(config_path))?;
    let repo = &config.corpus.repository;
    let commit = &config.corpus.commit;

    if work_dir.join(".git").is_dir() {
        let head = Command::new("git")
            .args(["-C", &work_dir.to_string_lossy(), "rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_owned());

        if head.as_deref() != Some(commit.as_str()) {
            let _ = Command::new("git")
                .args([
                    "-C",
                    &work_dir.to_string_lossy(),
                    "remote",
                    "set-url",
                    "origin",
                    repo,
                ])
                .output();
            run_git(work_dir, &["fetch", "--depth", "1", "origin", commit])?;
            run_git(work_dir, &["checkout", "--detach", "--force", "FETCH_HEAD"])?;
        }
        if clean {
            run_git(work_dir, &["reset", "--hard", commit])?;
            run_git(work_dir, &["clean", "-fdx"])?;
        }
        return Ok(());
    }

    if work_dir.exists() {
        return Err(CorpusError::work_dir_not_git(work_dir).into());
    }
    fs::create_dir_all(work_dir).er(|| CorpusError::io(work_dir))?;
    run_git(work_dir, &["init", "-q"])?;
    run_git(work_dir, &["remote", "add", "origin", repo])?;
    run_git(work_dir, &["fetch", "--depth", "1", "origin", commit])?;
    run_git(work_dir, &["checkout", "--detach", "FETCH_HEAD"])?;
    Ok(())
}

pub fn generate_corpus(
    work_dir: &Path,
    config_path: &Path,
    hdf5_bindir: Option<&Path>,
    force: bool,
) -> ErResult<(), CorpusError> {
    fetch_corpus(work_dir, config_path, false)?;
    let config = CorpusConfig::load(config_path).er(|| CorpusError::config(config_path))?;
    let stamp = corpus_stamp(&config.corpus, hdf5_bindir);
    let stamp_path = work_dir.join(STAMP_FILE);
    if !force
        && work_dir.join("h5policy/tests/valid").is_dir()
        && fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp.as_str())
    {
        return Ok(());
    }

    let python = config
        .corpus
        .python_version
        .as_deref()
        .unwrap_or(DEFAULT_PYTHON_VERSION);
    let numpy = config
        .corpus
        .numpy_version
        .as_deref()
        .unwrap_or(DEFAULT_NUMPY_VERSION);
    let h5py_spec = format!("h5py=={}", config.corpus.h5py_version);
    let numpy_spec = format!("numpy=={numpy}");

    let mut cmd = Command::new("uv");
    cmd.args([
        "run",
        "--no-project",
        "--python",
        python,
        "--with",
        &h5py_spec,
        "--with",
        &numpy_spec,
    ])
    .arg(work_dir.join("tools/h5policy-gencorpus"))
    .arg(work_dir.join("h5policy/tests"))
    // Do not leak a custom HDF5 `LD_LIBRARY_PATH` into `h5py`'s bundled `libhdf5`.
    .env_remove("LD_LIBRARY_PATH");

    if let Some(bindir) = hdf5_bindir {
        let mut path = OsString::from(bindir.as_os_str());
        if let Some(existing) = env::var_os("PATH") {
            path.push(OsStr::new(":"));
            path.push(existing);
        }
        cmd.env("PATH", path);
    }

    let status = cmd
        .status()
        .er(|| CorpusError::command_failed("uv run h5policy-gencorpus"))?;
    if !status.success() {
        return Err(CorpusError::command_failed(format!(
            "h5policy-gencorpus exited with {status}"
        ))
        .into());
    }
    fs::write(&stamp_path, stamp).er(|| CorpusError::io(&stamp_path))?;
    Ok(())
}

pub fn format_info(work_dir: &Path, query: &str) -> ErResult<String, CorpusError> {
    let q = query.trim_start_matches("h5policy/tests/");
    let mut out = String::new();
    let mut keys = BTreeSet::from([q.to_owned()]);

    let expected = matching_yaml_files(&work_dir.join("h5policy/tests/expected"), q)?;
    if !expected.is_empty() {
        out.push_str("=== Expected (h5policy/tests/expected) ===\n");
        for (name, content) in &expected {
            keys.insert(name.clone());
            out.push_str(&format!(
                "--- h5policy/tests/expected/{name} ---\n{content}"
            ));
            if !content.ends_with('\n') {
                out.push('\n');
            }
        }
    }

    let cases = matching_yaml_files(&work_dir.join("registry/cases"), q)?;
    if !cases.is_empty() {
        out.push_str("=== Cases (registry/cases) ===\n");
        for (name, content) in &cases {
            out.push_str(&format!("--- registry/cases/{name} ---\n{content}"));
            if !content.ends_with('\n') {
                out.push('\n');
            }
        }
    }

    let evidence_path = work_dir.join("registry/libhdf5-evidence.yml");
    if let Ok(text) = fs::read_to_string(&evidence_path) {
        let hits: Vec<&str> = text
            .lines()
            .filter(|line| keys.iter().any(|k| line.contains(k.as_str())))
            .collect();
        if !hits.is_empty() {
            out.push_str("=== Libhdf5 Evidence (registry/libhdf5-evidence.yml) ===\n");
            for line in hits {
                out.push_str(line);
                out.push('\n');
            }
        }
    }

    if out.is_empty() {
        return Err(CorpusError::not_found(Path::new(query)).into());
    }
    Ok(out)
}

fn corpus_stamp(s: &CorpusSettings, hdf5_bindir: Option<&Path>) -> String {
    let py = s
        .python_version
        .as_deref()
        .unwrap_or(DEFAULT_PYTHON_VERSION);
    let np = s.numpy_version.as_deref().unwrap_or(DEFAULT_NUMPY_VERSION);
    let bin = hdf5_bindir.map_or("", |p| p.to_str().unwrap_or(""));
    format!(
        "commit={}\npy={py}\nh5py={}\nnumpy={np}\nbin={bin}\n",
        s.commit, s.h5py_version
    )
}

fn matching_yaml_files(dir: &Path, query: &str) -> ErResult<Vec<(String, String)>, CorpusError> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).er(|| CorpusError::io(dir))? {
        let path = entry.er(|| CorpusError::io(dir))?.path();
        if path.extension().and_then(OsStr::to_str) != Some("yml") {
            continue;
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let text = fs::read_to_string(&path).er(|| CorpusError::io(&path))?;
        entries.push((name, text));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let file_line = format!("file: {query}");
    let exact: Vec<_> = entries
        .iter()
        .filter(|(_, text)| text.lines().any(|l| l.trim() == file_line))
        .cloned()
        .collect();
    if !exact.is_empty() {
        return Ok(exact);
    }
    Ok(entries
        .into_iter()
        .filter(|(name, text)| name.contains(query) || text.contains(query))
        .collect())
}

fn run_git(dir: &Path, args: &[&str]) -> ErResult<(), CorpusError> {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .er(|| CorpusError::command_failed(format!("git {}", args.join(" "))))?;
    if !status.success() {
        return Err(CorpusError::command_failed(format!(
            "git {} exited with {status}",
            args.join(" ")
        ))
        .into());
    }
    Ok(())
}
