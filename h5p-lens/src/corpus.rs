use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use er::{Er, ErContextExt as _, ErResult, ErResultSaveExt as _, er_bail};

use crate::config::{CorpusConfig, CorpusSettings};
use crate::process;

const DEFAULT_PYTHON_VERSION: &str = "3.13";
const DEFAULT_NUMPY_VERSION: &str = "2.6.0";
const DEFAULT_PYYAML_VERSION: &str = "6.0.3";
const STAMP_FILE: &str = ".h5lens-corpus-stamp";

#[derive(Er)]
pub struct FileNotFoundError {
    pub file: PathBuf,
}

pub fn resolve_file(work_dir: &Path, file: &Path) -> ErResult<PathBuf, FileNotFoundError> {
    for candidate in [
        file.to_path_buf(),
        work_dir.join(file),
        work_dir.join("h5policy/tests").join(file),
    ] {
        if candidate.exists() {
            return Ok(candidate);
        }
    }

    er_bail!(file);
}

#[derive(Er)]
pub struct FetchCorpusError {
    pub work_dir: PathBuf,
    pub msg: &'static str,
}

pub fn fetch_corpus(
    work_dir: &Path,
    config_path: &Path,
    clean: bool,
) -> ErResult<(), FetchCorpusError> {
    let e = |msg| (work_dir, msg);

    let config = CorpusConfig::load(config_path).er(e("load config"))?;
    let repo = &config.corpus.repository;
    let commit = &config.corpus.commit;

    if work_dir.join(".git").is_dir() {
        let head = git_head(work_dir).er(e("read HEAD"))?;
        if head.as_deref() != Some(commit.as_str()) {
            run_git(work_dir, &["remote", "set-url", "origin", repo]).er(e("update remote"))?;
            run_git(work_dir, &["fetch", "--depth", "1", "origin", commit])
                .er(e("fetch pinned commit"))?;
            run_git(work_dir, &["checkout", "--detach", "--force", "FETCH_HEAD"])
                .er(e("checkout pinned commit"))?;
        }

        if clean {
            run_git(work_dir, &["reset", "--hard", commit]).er(e("clean checkout"))?;
            run_git(work_dir, &["clean", "-fdx"]).er(e("clean checkout"))?;
        }

        return Ok(());
    }

    if work_dir.exists() {
        er_bail!(e("not a Git checkout"));
    }

    fs::create_dir_all(work_dir).er(e("create directory"))?;
    run_git(work_dir, &["init", "-q"]).er(e("create repository"))?;
    run_git(work_dir, &["remote", "add", "origin", repo]).er(e("add remote"))?;
    run_git(work_dir, &["fetch", "--depth", "1", "origin", commit]).er(e("fetch pinned commit"))?;
    run_git(work_dir, &["checkout", "--detach", "FETCH_HEAD"]).er(e("checkout pinned commit"))
}

#[derive(Er)]
pub struct GenerateCorpusError {
    pub work_dir: PathBuf,
    pub msg: &'static str,
}

pub fn generate_corpus(
    work_dir: &Path,
    config_path: &Path,
    hdf5_bindir: Option<&Path>,
    force: bool,
) -> ErResult<(), GenerateCorpusError> {
    let e = |msg| (work_dir, msg);

    fetch_corpus(work_dir, config_path, false).er(e("fetch corpus"))?;
    let config = CorpusConfig::load(config_path).er(e("load config"))?;
    let stamp = corpus_stamp(&config.corpus, hdf5_bindir);
    let stamp_path = work_dir.join(STAMP_FILE);
    if !force
        && work_dir.join("h5policy/tests/valid").is_dir()
        && let Ok(existing) = fs::read_to_string(&stamp_path)
    {
        let matches = if hdf5_bindir.is_some() {
            existing == stamp
        } else {
            existing.starts_with(&corpus_stamp_prefix(&config.corpus))
        };
        if matches {
            return Ok(());
        }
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

    run_status(&mut cmd).er(e("generate corpus"))?;
    fs::write(&stamp_path, stamp).er(e("write stamp"))
}

#[derive(Er)]
pub struct FormatInfoError {
    pub query: String,
    pub msg: &'static str,
}

pub fn format_info(work_dir: &Path, query: &str) -> ErResult<String, FormatInfoError> {
    let q = query.trim_start_matches("h5policy/tests/");
    let mut out = String::new();
    let mut keys = BTreeSet::from([q.to_owned()]);

    let expected = matching_yaml_files(&work_dir.join("h5policy/tests/expected"), q)
        .er((query, "read expectations"))?;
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

    let cases =
        matching_yaml_files(&work_dir.join("registry/cases"), q).er((query, "read cases"))?;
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
    if evidence_path.is_file() {
        let text = fs::read_to_string(&evidence_path).er((query, "read evidence"))?;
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
        er_bail!((query, "nothing matches"));
    }

    Ok(out)
}

pub fn ensure_checkout(work_dir: &Path, config_path: &Path) -> ErResult<(), FetchCorpusError> {
    if !work_dir.join("h5policy").is_dir() {
        fetch_corpus(work_dir, config_path, false)?;
    }

    Ok(())
}

#[derive(Er)]
pub struct RunMarkersError {
    pub file: PathBuf,
}

pub fn run_markers(
    work_dir: &Path,
    config_path: &Path,
    file: &Path,
    args: &[OsString],
) -> ErResult<i32, RunMarkersError> {
    ensure_checkout(work_dir, config_path).er(file)?;
    let resolved = resolve_file(work_dir, file).er(file)?;
    let bin = work_dir.join("build/h5markers");
    if !bin.is_file() {
        run_status(
            Command::new("cmake")
                .args(["-S"])
                .arg(work_dir)
                .arg("-B")
                .arg(work_dir.join("build")),
        )
        .er(file)?;

        run_status(
            Command::new("cmake")
                .arg("--build")
                .arg(work_dir.join("build"))
                .args(["--target", "h5markers", "--parallel"]),
        )
        .er(file)?;
    }

    run_passthrough(Command::new(&bin).args(args).arg(resolved)).er(file)
}

#[derive(Er)]
pub struct RunPolicyError {
    pub file: PathBuf,
}

pub fn run_policy(
    work_dir: &Path,
    config_path: &Path,
    file: &Path,
    args: &[OsString],
) -> ErResult<i32, RunPolicyError> {
    ensure_checkout(work_dir, config_path).er(file)?;
    let resolved = resolve_file(work_dir, file).er(file)?;
    let has_profile = args.iter().any(|a| {
        let s = a.to_string_lossy();
        s == "--profile" || s.starts_with("--profile=")
    });
    let mut cmd = Command::new(work_dir.join("tools/h5policy"));
    if !has_profile {
        cmd.args(["--profile", "untrusted-strict"]);
    }

    cmd.args(args).arg(resolved);
    run_passthrough(&mut cmd).er(file)
}

#[derive(Er)]
pub struct RunExplainError {
    pub file: PathBuf,
}

pub fn run_explain(
    work_dir: &Path,
    config_path: &Path,
    file: &Path,
    args: &[OsString],
) -> ErResult<i32, RunExplainError> {
    ensure_checkout(work_dir, config_path).er(file)?;
    let resolved = resolve_file(work_dir, file).er(file)?;
    let mut cmd = Command::new(work_dir.join("tools/h5explain"));
    cmd.args(args).arg(resolved);
    run_passthrough(&mut cmd).er(file)
}

#[derive(Er)]
pub struct RunLibhdf5ProbeError {
    pub file: PathBuf,
}

pub fn run_libhdf5_probe(
    work_dir: &Path,
    config_path: &Path,
    file: &Path,
    hdf5_bindir: Option<&Path>,
    args: &[OsString],
) -> ErResult<i32, RunLibhdf5ProbeError> {
    ensure_checkout(work_dir, config_path).er(file)?;
    let resolved = resolve_file(work_dir, file).er(file)?;
    let mut cmd = Command::new(work_dir.join("tools/h5policy-probe"));
    cmd.arg(resolved);

    if let Some(bindir) = hdf5_bindir {
        cmd.arg("--hdf5-bindir").arg(bindir);
    }

    cmd.args(args);
    run_passthrough(&mut cmd).er(file)
}

#[derive(Er)]
pub struct RunDiffError;

pub fn run_diff(
    work_dir: &Path,
    config_path: &Path,
    args: &[OsString],
) -> ErResult<i32, RunDiffError> {
    ensure_checkout(work_dir, config_path).er(())?;
    let mut resolved_args = Vec::with_capacity(args.len());
    let mut expect_bindir = false;
    for arg in args {
        if expect_bindir {
            resolved_args.push(arg.clone());
            expect_bindir = false;
        } else if arg == "--hdf5-bindir" {
            resolved_args.push(arg.clone());
            expect_bindir = true;
        } else if !arg.to_string_lossy().starts_with('-') {
            resolved_args.push(
                resolve_file(work_dir, Path::new(arg))
                    .map(PathBuf::into_os_string)
                    .unwrap_or_else(|_| arg.clone()),
            );
        } else {
            resolved_args.push(arg.clone());
        }
    }

    run_python_tool(
        config_path,
        &work_dir.join("tools/h5policy-diff"),
        &resolved_args,
    )
    .er(())
}

#[derive(Er)]
pub struct RunMutateError;

pub fn run_mutate(
    work_dir: &Path,
    config_path: &Path,
    args: &[OsString],
) -> ErResult<i32, RunMutateError> {
    ensure_checkout(work_dir, config_path).er(())?;
    let mut resolved_args = Vec::with_capacity(args.len());
    let mut expect_seed = false;
    for arg in args {
        if expect_seed {
            resolved_args.push(
                resolve_file(work_dir, Path::new(arg))
                    .map(PathBuf::into_os_string)
                    .unwrap_or_else(|_| arg.clone()),
            );
            expect_seed = false;
        } else {
            expect_seed = arg == "--seed";
            resolved_args.push(arg.clone());
        }
    }

    run_python_tool(
        config_path,
        &work_dir.join("tools/h5mutate"),
        &resolved_args,
    )
    .er(())
}

#[derive(Er)]
pub struct RunPythonToolError {
    pub tool: PathBuf,
}

fn run_python_tool(
    config_path: &Path,
    tool: &Path,
    args: &[OsString],
) -> ErResult<i32, RunPythonToolError> {
    let config = CorpusConfig::load(config_path).er(tool)?;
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
    let pyyaml = config
        .corpus
        .pyyaml_version
        .as_deref()
        .unwrap_or(DEFAULT_PYYAML_VERSION);
    let mut cmd = Command::new("uv");
    cmd.args([
        "run",
        "--no-project",
        "--python",
        python,
        "--with",
        &format!("h5py=={}", config.corpus.h5py_version),
        "--with",
        &format!("numpy=={numpy}"),
        "--with",
        &format!("pyyaml=={pyyaml}"),
        "python",
    ])
    .arg(tool)
    .args(args)
    .env_remove("LD_LIBRARY_PATH");

    run_passthrough(&mut cmd).er(tool)
}

#[derive(Er)]
pub struct RunStatusError {
    pub program: OsString,
    pub args: Vec<OsString>,
}

fn run_status(cmd: &mut Command) -> ErResult<(), RunStatusError> {
    let status = cmd.status();

    let e = |_| {
        (
            cmd.get_program(),
            cmd.get_args().map(OsStr::to_owned).collect::<Vec<_>>(),
        )
    };

    process::check_status(status.er(e)?).er(e)
}

#[derive(Er)]
pub struct PassthroughError {
    pub program: OsString,
}

fn run_passthrough(cmd: &mut Command) -> ErResult<i32, PassthroughError> {
    let status = cmd.status().er(|_| cmd.get_program())?;
    Ok(status.code().unwrap_or(1))
}

fn corpus_stamp_prefix(s: &CorpusSettings) -> String {
    let py = s
        .python_version
        .as_deref()
        .unwrap_or(DEFAULT_PYTHON_VERSION);
    let np = s.numpy_version.as_deref().unwrap_or(DEFAULT_NUMPY_VERSION);
    format!(
        "commit={}\npy={py}\nh5py={}\nnumpy={np}\n",
        s.commit, s.h5py_version
    )
}

fn corpus_stamp(s: &CorpusSettings, hdf5_bindir: Option<&Path>) -> String {
    let bin = hdf5_bindir.map_or("", |p| p.to_str().unwrap_or(""));
    format!("{}bin={bin}\n", corpus_stamp_prefix(s))
}

#[derive(Er)]
pub struct MatchingYamlError {
    pub path: PathBuf,
}

fn matching_yaml_files(
    dir: &Path,
    query: &str,
) -> ErResult<Vec<(String, String)>, MatchingYamlError> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).er(dir)? {
        let path = entry.er(dir)?.path();
        if path.extension().and_then(OsStr::to_str) != Some("yml") {
            continue;
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let text = fs::read_to_string(&path).er(&path)?;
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

fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    // Otherwise Git can reset and clean the parent repo.
    cmd.current_dir(dir)
        .args(["--git-dir=.git", "--work-tree=."]);
    cmd
}

#[derive(Er)]
pub struct GitHeadError;

fn git_head(dir: &Path) -> ErResult<Option<String>, GitHeadError> {
    let output = git(dir)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .er(())?;

    if output.status.code() == Some(1) {
        return Ok(None);
    }

    process::check_status(output.status)
        .er_save("stderr", || String::from_utf8_lossy(&output.stderr))
        .er(())?;
    let head = String::from_utf8(output.stdout).er(())?;

    Ok(Some(head.trim().to_owned()))
}

fn run_git(dir: &Path, args: &[&str]) -> ErResult<(), RunStatusError> {
    run_status(git(dir).args(args))
}
