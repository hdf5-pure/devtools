use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::OnceLock;
use std::thread;

use er::{Er, ErContextExt as _, ErResult};
use regex::Regex;
use serde::Deserialize;

use crate::cli::ProseCommand;
use crate::util;

const PINNED_VERSION: &str = "3.33.1";
const OWN_STYLE: &str = ".vale/styles/Hdf5Pure";
const LINT_FLAGS: &[&str] = &["--no-skip", "--no-exit", "--output=JSON"];
const BATCH_SIZE: usize = 200;

#[derive(Clone, Eq, Er, PartialEq)]
pub enum ProseError {
    ValeFailed { detail: String },
    ValeParse,
    GitFailed { detail: String },
    BaseRefNotFound { base: String },
    Io { path: PathBuf },
    Util,
}

#[derive(Debug, Clone)]
struct Engine {
    binary: PathBuf,
    description: String,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct Alert {
    where_loc: String,
    line: usize,
    column: usize,
    severity: String,
    check: String,
    message: String,
    commit: bool,
}

impl Alert {
    fn listing(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.where_loc, self.line, self.column, self.check, self.message
        )
    }

    fn annotation(&self) -> String {
        let kind = if self.severity == "error" {
            "error"
        } else {
            "warning"
        };
        if self.commit {
            format!(
                "::{kind} title=commit {}::{}: {}",
                self.where_loc, self.check, self.message
            )
        } else {
            format!(
                "::{kind} file={},line={}::{}: {}",
                self.where_loc, self.line, self.check, self.message
            )
        }
    }
}

#[derive(Debug, Deserialize)]
struct ValeJsonAlert {
    #[serde(rename = "Line")]
    line: usize,
    #[serde(rename = "Span")]
    span: Vec<usize>,
    #[serde(rename = "Severity")]
    severity: String,
    #[serde(rename = "Check")]
    check: String,
    #[serde(rename = "Message")]
    message: String,
}

#[derive(Debug, Deserialize)]
struct ValeConfig {
    #[serde(rename = "ConfigFiles", default)]
    config_files: Vec<String>,
    #[serde(rename = "GBaseStyles", default)]
    base_styles: Vec<String>,
    #[serde(rename = "GChecks", default)]
    checks: BTreeMap<String, bool>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct Commit {
    hash: String,
    message: String,
}

impl Commit {
    fn subject(&self) -> &str {
        self.message.split('\n').next().unwrap_or("")
    }

    fn amend_target(&self) -> Option<String> {
        let subject = self.subject();
        if !subject.starts_with("amend! ") {
            return None;
        }
        let mut rest = subject;
        while let Some(s) = rest
            .strip_prefix("amend! ")
            .or_else(|| rest.strip_prefix("fixup! "))
            .or_else(|| rest.strip_prefix("squash! "))
        {
            rest = s;
        }
        Some(rest.to_owned())
    }

    fn message_to_lint(&self) -> String {
        let subject = self.subject();
        if subject.starts_with("amend! ") {
            return self
                .message
                .split_once("\n\n")
                .map_or_else(String::new, |(_, rest)| rest.to_owned());
        }
        if subject.starts_with("squash! ") {
            return self
                .message
                .split_once('\n')
                .map_or_else(String::new, |(_, body)| format!("\n{body}"));
        }
        self.message.clone()
    }
}

struct RunTotals {
    files: usize,
    lines: usize,
    commits: usize,
    errors: usize,
    warnings: usize,
}

impl RunTotals {
    fn summary(&self, base: &str) -> String {
        if self.files == 0 && self.commits == 0 {
            return format!(
                "vale: nothing to check since {base}: \
                 no added lines in a linted file, and no commits in the range"
            );
        }
        format!(
            "vale: {}, {}, {} checked: {}, {}",
            plural(self.files, "file"),
            plural(self.lines, "added line"),
            plural(self.commits, "commit"),
            plural(self.errors, "error"),
            plural(self.warnings, "warning"),
        )
    }
}

struct AddedRun {
    base: String,
    merge_base: String,
    added: HashMap<String, HashSet<usize>>,
    prose: Vec<String>,
    scripts: Vec<String>,
    commits: Vec<Commit>,
    alerts: Vec<Alert>,
}

impl AddedRun {
    fn surface_listing(&self, label: &str, paths: &[String]) -> Vec<String> {
        let mut listing = vec![format!("{label} ({}):", plural(paths.len(), "file"))];
        for path in paths {
            let count = self.added.get(path).map_or(0, HashSet::len);
            listing.push(format!("  {count:6}  {path}"));
        }
        listing
    }

    fn totals(&self) -> RunTotals {
        let errors = self.alerts.iter().filter(|a| a.severity == "error").count();
        let lines = self
            .prose
            .iter()
            .chain(self.scripts.iter())
            .map(|p| self.added.get(p).map_or(0, HashSet::len))
            .sum();
        RunTotals {
            files: self.prose.len() + self.scripts.len(),
            lines,
            commits: self.commits.len(),
            errors,
            warnings: self.alerts.len() - errors,
        }
    }
}

pub fn run(command: ProseCommand) -> ErResult<ExitCode, ProseError> {
    let root = util::repo_root().er(ProseError::util)?;
    let engine = select_engine()?;

    if matches!(command, ProseCommand::Sync) {
        let code = run_sync(&engine, &root, &[])?;
        return Ok(exit_code(code));
    }

    ensure_synced(&engine, &root)?;

    match command {
        ProseCommand::Sync => unreachable!(),
        ProseCommand::Test => {
            let code = run_test_rules(&engine, &root)?;
            Ok(exit_code(code))
        }
        ProseCommand::Docs => {
            let files = docs_files(&root)?;
            print_listing(&lint_whole_files(&engine, &root, &files)?);
            Ok(ExitCode::SUCCESS)
        }
        ProseCommand::Source => {
            let files = source_files(&root)?;
            print_listing(&lint_whole_files(&engine, &root, &files)?);
            Ok(ExitCode::SUCCESS)
        }
        ProseCommand::Scripts => {
            let mut alerts = Vec::new();
            for path in script_files(&root)? {
                alerts.extend(lint_comments(&engine, &root, &path)?);
            }
            print_listing(&alerts);
            Ok(ExitCode::SUCCESS)
        }
        ProseCommand::Commits { range } => {
            let mut alerts = Vec::new();
            for commit in commits_in(&root, &range)? {
                alerts.extend(lint_commit(&engine, &root, &commit)?);
            }
            print_listing(&alerts);
            Ok(ExitCode::SUCCESS)
        }
        ProseCommand::Added { base } => {
            let code = cmd_added(&engine, &root, &base)?;
            Ok(exit_code(code))
        }
        ProseCommand::All => {
            let docs = docs_files(&root)?;
            print_listing(&lint_whole_files(&engine, &root, &docs)?);
            let source = source_files(&root)?;
            print_listing(&lint_whole_files(&engine, &root, &source)?);
            let mut script_alerts = Vec::new();
            for path in script_files(&root)? {
                script_alerts.extend(lint_comments(&engine, &root, &path)?);
            }
            print_listing(&script_alerts);
            let mut commit_alerts = Vec::new();
            for commit in commits_in(&root, "origin/master..HEAD")? {
                commit_alerts.extend(lint_commit(&engine, &root, &commit)?);
            }
            print_listing(&commit_alerts);
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn exit_code(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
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

fn select_engine() -> ErResult<Engine, ProseError> {
    if let Ok(explicit) = env::var("VALE_BIN")
        && !explicit.is_empty()
    {
        let path = PathBuf::from(&explicit);
        return Ok(Engine {
            binary: path,
            description: explicit,
        });
    }

    let bin_name = if cfg!(windows) { "vale.exe" } else { "vale" };
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let bundled = dir.join(bin_name);
        if bundled.is_file() {
            let description = bundled.display().to_string();
            return Ok(Engine {
                binary: bundled,
                description,
            });
        }
    }

    if let Some(on_path) = util::find_in_path("vale") {
        if let Some(ver) = reported_version(&on_path)
            && ver != PINNED_VERSION
        {
            eprintln!("vale {ver} on PATH differs from bundled {PINNED_VERSION}");
        }
        let description = on_path.display().to_string();
        return Ok(Engine {
            binary: on_path,
            description,
        });
    }

    Err(ProseError::vale_failed(
        "vale not found beside h5p-dev or on PATH (set VALE_BIN or install the h5p-dev release archive)",
    )
    .into())
}

fn run_vale(
    engine: &Engine,
    root: &Path,
    args: &[&str],
    stdin_text: Option<&str>,
) -> ErResult<String, ProseError> {
    let mut cmd = Command::new(&engine.binary);
    cmd.args(args)
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_text.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| ProseError::vale_failed(format!("failed to spawn vale: {e}")))?;

    let output = if let Some(text) = stdin_text {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| ProseError::vale_failed("failed to open vale stdin"))?;
        let text_bytes = text.as_bytes();
        thread::scope(|scope| {
            let writer = scope.spawn(move || {
                let _ = stdin.write_all(text_bytes);
            });
            let out = child.wait_with_output();
            let _ = writer.join();
            out
        })
    } else {
        child.wait_with_output()
    }
    .map_err(|e| ProseError::vale_failed(format!("failed to wait on vale: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.is_empty() {
            eprint!("{stderr}");
        }
        return Err(ProseError::vale_failed(format!("vale exited {}", output.status)).into());
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn run_sync(engine: &Engine, root: &Path, flags: &[&str]) -> ErResult<i32, ProseError> {
    let status = Command::new(&engine.binary)
        .arg("sync")
        .args(flags)
        .current_dir(root)
        .status()
        .map_err(|e| ProseError::vale_failed(format!("failed to run vale sync: {e}")))?;
    Ok(status.code().unwrap_or(1))
}

fn ensure_synced(engine: &Engine, root: &Path) -> ErResult<(), ProseError> {
    let grammars = root
        .join(".vale")
        .join("styles")
        .join("config")
        .join("grammars");
    let flags: &[&str] = if grammars.is_dir() {
        &["--if-needed"]
    } else {
        &[]
    };
    if run_sync(engine, root, flags)? != 0 {
        return Err(
            ProseError::vale_failed("vale could not sync the packages .vale.ini pins").into(),
        );
    }
    Ok(())
}

fn run_test_rules(engine: &Engine, root: &Path) -> ErResult<i32, ProseError> {
    let status = Command::new(&engine.binary)
        .args(["test", "--no-skip", "--coverage", OWN_STYLE])
        .current_dir(root)
        .status()
        .map_err(|e| ProseError::vale_failed(format!("failed to run vale test: {e}")))?;
    Ok(status.code().unwrap_or(1))
}

fn git_stdout(root: &Path, args: &[&str]) -> ErResult<String, ProseError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| ProseError::git_failed(format!("failed to run git: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("git {} exited {}", args.join(" "), output.status)
        } else {
            stderr
        };
        return Err(ProseError::git_failed(detail).into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_alerts(
    output: &str,
    where_override: Option<&str>,
    commit: bool,
) -> ErResult<Vec<Alert>, ProseError> {
    if output.trim().is_empty() {
        return Ok(Vec::new());
    }
    let parsed: BTreeMap<String, Vec<ValeJsonAlert>> =
        serde_json::from_str(output).er(ProseError::vale_parse)?;
    let mut found = Vec::new();
    for (key, entries) in parsed {
        let where_loc = match where_override {
            Some(w) => w.to_owned(),
            None => key.replace('\\', "/"),
        };
        for entry in entries {
            found.push(Alert {
                where_loc: where_loc.clone(),
                line: entry.line,
                column: entry.span.first().copied().unwrap_or(0),
                severity: entry.severity,
                check: entry.check,
                message: entry.message,
                commit,
            });
        }
    }
    Ok(found)
}

fn keep_added(alerts: Vec<Alert>, added: &HashMap<String, HashSet<usize>>) -> Vec<Alert> {
    alerts
        .into_iter()
        .filter(|alert| {
            added
                .get(&alert.where_loc)
                .is_some_and(|lines| lines.contains(&alert.line))
        })
        .collect()
}

fn comment_text(source: &str) -> String {
    static JUST_DOC_DQ: OnceLock<Regex> = OnceLock::new();
    static JUST_DOC_SQ: OnceLock<Regex> = OnceLock::new();
    static HASH_COMMENT: OnceLock<Regex> = OnceLock::new();

    let dq = JUST_DOC_DQ
        .get_or_init(|| Regex::new(r#"^\s*\[doc\("(.*)"\)\]\s*$"#).expect("valid regex"));
    let sq = JUST_DOC_SQ
        .get_or_init(|| Regex::new(r#"^\s*\[doc\('(.*)'\)\]\s*$"#).expect("valid regex"));
    let hash = HASH_COMMENT.get_or_init(|| Regex::new(r"^\s*#[ ]?(.*)$").expect("valid regex"));

    let mut kept = Vec::new();
    for line in source.lines() {
        if let Some(caps) = dq.captures(line).or_else(|| sq.captures(line)) {
            kept.push(caps[1].to_owned());
        } else if let Some(caps) = hash.captures(line) {
            kept.push(caps[1].to_owned());
        } else {
            kept.push(String::new());
        }
    }
    let mut out = kept.join("\n");
    out.push('\n');
    out
}

fn tracked_files(root: &Path) -> ErResult<Vec<String>, ProseError> {
    let listed = git_stdout(
        root,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )?;
    let mut files: Vec<String> = listed
        .split('\0')
        .filter(|p| !p.is_empty() && root.join(p).is_file())
        .map(ToOwned::to_owned)
        .collect();
    files.sort();
    Ok(files)
}

fn docs_files(root: &Path) -> ErResult<Vec<String>, ProseError> {
    Ok(tracked_files(root)?
        .into_iter()
        .filter(|p| p.ends_with(".md") && !p.ends_with("summary.md"))
        .collect())
}

fn source_files(root: &Path) -> ErResult<Vec<String>, ProseError> {
    Ok(tracked_files(root)?
        .into_iter()
        .filter(|p| p.ends_with(".rs") || p.ends_with(".py"))
        .collect())
}

fn script_files(root: &Path) -> ErResult<Vec<String>, ProseError> {
    Ok(tracked_files(root)?
        .into_iter()
        .filter(|p| {
            p == "justfile"
                || p.ends_with(".just")
                || p.ends_with(".toml")
                || (p.starts_with(".github/workflows/") && p.ends_with(".yml"))
        })
        .collect())
}

fn lint_whole_files(
    engine: &Engine,
    root: &Path,
    paths: &[String],
) -> ErResult<Vec<Alert>, ProseError> {
    let mut found = Vec::new();
    for batch in paths.chunks(BATCH_SIZE) {
        let mut args: Vec<&str> = Vec::with_capacity(LINT_FLAGS.len() + batch.len());
        args.extend_from_slice(LINT_FLAGS);
        args.extend(batch.iter().map(String::as_str));
        let output = run_vale(engine, root, &args, None)?;
        found.extend(parse_alerts(&output, None, false)?);
    }
    Ok(found)
}

fn lint_comments(engine: &Engine, root: &Path, path: &str) -> ErResult<Vec<Alert>, ProseError> {
    let full_path = root.join(path);
    let raw = fs::read(&full_path).er(|| ProseError::io(&full_path))?;
    let text = comment_text(&String::from_utf8_lossy(&raw));
    let mut args = LINT_FLAGS.to_vec();
    args.push("--ext=.md");
    let output = run_vale(engine, root, &args, Some(&text))?;
    parse_alerts(&output, Some(path), false)
}

fn commits_in(root: &Path, revision_range: &str) -> ErResult<Vec<Commit>, ProseError> {
    let output = git_stdout(
        root,
        &[
            "log",
            "--no-merges",
            "--format=%h%x09%B%x00",
            revision_range,
        ],
    )?;
    let mut found = Vec::new();
    for record in output.split('\0') {
        let trimmed = record.trim_start_matches('\n');
        if let Some((short_hash, message)) = trimmed.split_once('\t')
            && !message.starts_with("fixup! ")
        {
            found.push(Commit {
                hash: short_hash.to_owned(),
                message: message.to_owned(),
            });
        }
    }
    Ok(drop_superseded_amends(found))
}

fn drop_superseded_amends(commits: Vec<Commit>) -> Vec<Commit> {
    let mut landed = HashSet::new();
    let mut kept = Vec::with_capacity(commits.len());
    for commit in commits {
        match commit.amend_target() {
            None => kept.push(commit),
            Some(target) => {
                if landed.insert(target) {
                    kept.push(commit);
                }
            }
        }
    }
    kept
}

fn lint_commit(engine: &Engine, root: &Path, commit: &Commit) -> ErResult<Vec<Alert>, ProseError> {
    let message = commit.message_to_lint();
    if message.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut args = LINT_FLAGS.to_vec();
    args.push("--ext=.commit");
    let output = run_vale(engine, root, &args, Some(&message))?;
    parse_alerts(&output, Some(&commit.hash), true)
}

fn added_lines(diff: &str) -> HashMap<String, HashSet<usize>> {
    static DIFF_FILE: OnceLock<Regex> = OnceLock::new();
    static DIFF_HUNK: OnceLock<Regex> = OnceLock::new();

    let file_re = DIFF_FILE.get_or_init(|| Regex::new(r"^\+\+\+ b/(.*)$").expect("valid regex"));
    let hunk_re = DIFF_HUNK
        .get_or_init(|| Regex::new(r"^@@ -\S+ \+(\d+)(?:,(\d+))? @@").expect("valid regex"));

    let mut added: HashMap<String, HashSet<usize>> = HashMap::new();
    let mut current: Option<String> = None;

    for line in diff.lines() {
        if let Some(caps) = file_re.captures(line) {
            current = Some(caps[1].to_owned());
            continue;
        }
        let Some(ref file) = current else {
            continue;
        };
        let Some(caps) = hunk_re.captures(line) else {
            continue;
        };
        let start: usize = caps[1].parse().unwrap_or(0);
        let count: usize = caps.get(2).map_or(1, |m| m.as_str().parse().unwrap_or(0));
        if count > 0 {
            added
                .entry(file.clone())
                .or_default()
                .extend(start..start + count);
        }
    }

    added
}

fn count_byte_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    bytes.split(|&b| b == b'\n').count() - usize::from(bytes.ends_with(b"\n"))
}

fn untracked_added(root: &Path) -> ErResult<HashMap<String, HashSet<usize>>, ProseError> {
    let listed = git_stdout(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut added = HashMap::new();
    for path in listed.split('\0') {
        if path.is_empty() {
            continue;
        }
        let full = root.join(path);
        if !full.is_file() {
            continue;
        }
        let bytes = fs::read(&full).er(|| ProseError::io(&full))?;
        let count = count_byte_lines(&bytes);
        if count > 0 {
            added.insert(path.to_owned(), (1..=count).collect());
        }
    }
    Ok(added)
}

fn merge_base_with_head(root: &Path, base: &str) -> ErResult<String, ProseError> {
    let status = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", base])
        .current_dir(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| ProseError::git_failed(format!("failed to run git: {e}")))?;
    if !status.success() {
        return Err(ProseError::base_ref_not_found(base).into());
    }
    Ok(git_stdout(root, &["merge-base", base, "HEAD"])?
        .trim()
        .to_owned())
}

fn changelog_summary_lines(text: &str) -> HashSet<usize> {
    let mut in_section = false;
    let mut in_summary = false;
    let mut summary_lines = HashSet::new();

    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if line.starts_with("## [") {
            in_section = true;
            in_summary = false;
        } else if in_section {
            if line.starts_with("### ") || line.starts_with('[') {
                in_section = false;
                in_summary = false;
            } else if !line.trim().is_empty() {
                in_summary = true;
                summary_lines.insert(line_no);
            } else if in_summary {
                in_section = false;
                in_summary = false;
            }
        }
    }
    summary_lines
}

fn changelog_released_lines(text: &str) -> HashSet<usize> {
    let mut released = HashSet::new();
    let mut in_released = false;
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if line.starts_with("## [") {
            in_released = !line.starts_with("## [Unreleased]");
        }
        if in_released {
            released.insert(line_no);
        }
    }
    released
}

fn added_since(
    root: &Path,
    merge_base: &str,
) -> ErResult<HashMap<String, HashSet<usize>>, ProseError> {
    let mut args = util::REPRODUCIBLE_DIFF.to_vec();
    args.extend(["-U0", "--diff-filter=AMR", merge_base]);
    let diff = git_stdout(root, &args)?;
    let mut added = added_lines(&diff);
    added.extend(untracked_added(root)?);

    if let Some(lines) = added.get_mut("CHANGELOG.md") {
        let changelog_path = root.join("CHANGELOG.md");
        if changelog_path.is_file() {
            let raw = fs::read(&changelog_path).er(|| ProseError::io(&changelog_path))?;
            let text = String::from_utf8_lossy(&raw);
            let excluded_summary = changelog_summary_lines(&text);
            let excluded_released = changelog_released_lines(&text);
            lines.retain(|line| {
                !excluded_summary.contains(line) && !excluded_released.contains(line)
            });
        }
    }

    Ok(added)
}

fn collect_run(engine: &Engine, root: &Path, base: &str) -> ErResult<AddedRun, ProseError> {
    let merge_base = merge_base_with_head(root, base)?;
    let added = added_since(root, &merge_base)?;

    let mut linted = docs_files(root)?;
    linted.extend(source_files(root)?);
    let prose: Vec<String> = linted
        .into_iter()
        .filter(|path| added.contains_key(path))
        .collect();
    let scripts: Vec<String> = script_files(root)?
        .into_iter()
        .filter(|path| added.contains_key(path))
        .collect();
    let commits = commits_in(root, &format!("{base}..HEAD"))?;

    let mut alerts = keep_added(lint_whole_files(engine, root, &prose)?, &added);
    for path in &scripts {
        alerts.extend(keep_added(lint_comments(engine, root, path)?, &added));
    }
    for commit in &commits {
        alerts.extend(lint_commit(engine, root, commit)?);
    }

    Ok(AddedRun {
        base: base.to_owned(),
        merge_base,
        added,
        prose,
        scripts,
        commits,
        alerts,
    })
}

fn style_rule_counts(root: &Path, styles: &[String]) -> Vec<String> {
    let mut counts = Vec::with_capacity(styles.len());
    for style in styles {
        let style_dir = root.join(".vale").join("styles").join(style);
        let rule_count = fs::read_dir(&style_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.ends_with(".yml") && !name.ends_with(".test.yml"))
            })
            .count();
        if rule_count > 0 {
            counts.push(format!(
                "style {style}: {}",
                plural(rule_count, "rule file")
            ));
        } else {
            counts.push(format!("style {style}: built into vale"));
        }
    }
    counts
}

fn print_group(name: &str, lines: &[String]) {
    println!("::group::{name}");
    for line in lines {
        println!("{line}");
    }
    println!("::endgroup::");
}

fn print_detail(engine: &Engine, root: &Path, run: &AddedRun) -> ErResult<(), ProseError> {
    let totals = run.totals();
    let config_raw = run_vale(engine, root, &["ls-config"], None)?;
    let config: ValeConfig = serde_json::from_str(&config_raw).er(ProseError::vale_parse)?;

    let off: Vec<&str> = config
        .checks
        .iter()
        .filter(|&(_, &on)| !on)
        .map(|(name, _)| name.as_str())
        .collect();

    let merge_base_line = git_stdout(root, &["log", "-1", "--format=%h %s", &run.merge_base])?;
    print_group(
        "vale: range",
        &[
            format!("base ref: {}", run.base),
            format!("merge base: {}", merge_base_line.trim()),
        ],
    );

    let version_line = run_vale(engine, root, &["--version"], None)?;
    print_group(
        "vale: engine",
        &[
            format!("command: {}", engine.description),
            version_line.trim().to_owned(),
        ],
    );

    let mut config_lines = vec![format!("config: {}", config.config_files.join(", "))];
    config_lines.extend(style_rule_counts(root, &config.base_styles));
    config_lines.push(format!("off: {}", off.join(", ")));
    print_group("vale: config", &config_lines);

    let mut files_lines = run.surface_listing("prose", &run.prose);
    files_lines.extend(run.surface_listing("scripts", &run.scripts));
    print_group(
        &format!(
            "vale: files checked ({}, {})",
            plural(totals.files, "file"),
            plural(totals.lines, "added line")
        ),
        &files_lines,
    );

    let commit_lines: Vec<String> = run
        .commits
        .iter()
        .map(|c| format!("  {} {}", c.hash, c.subject()))
        .collect();
    print_group(
        &format!(
            "vale: commits checked ({})",
            plural(totals.commits, "commit")
        ),
        &commit_lines,
    );

    let mut by_rule_map: HashMap<&str, usize> = HashMap::new();
    for alert in &run.alerts {
        *by_rule_map.entry(alert.check.as_str()).or_default() += 1;
    }
    let mut by_rule: Vec<(&str, usize)> = by_rule_map.into_iter().collect();
    by_rule.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let rule_lines = if by_rule.is_empty() {
        vec!["no alert on an added line".to_owned()]
    } else {
        by_rule
            .into_iter()
            .map(|(check, count)| format!("{count:7} {check}"))
            .collect()
    };
    print_group("vale: alerts by rule", &rule_lines);

    Ok(())
}

fn cmd_added(engine: &Engine, root: &Path, base: &str) -> ErResult<i32, ProseError> {
    let run = collect_run(engine, root, base)?;
    for alert in &run.alerts {
        println!("{}", alert.annotation());
    }
    let verbose = env::var("VALE_VERBOSE").is_ok_and(|v| !v.is_empty())
        || env::var("GITHUB_ACTIONS").is_ok_and(|v| !v.is_empty());
    if verbose {
        print_detail(engine, root, &run)?;
    }
    let totals = run.totals();
    println!("{}", totals.summary(base));
    Ok(if totals.errors > 0 { 1 } else { 0 })
}

fn print_listing(alerts: &[Alert]) {
    for alert in alerts {
        println!("{}", alert.listing());
    }
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_text_preserves_line_numbers_and_just_docs() {
        let src = "\
# Leading comment
[doc(\"Recipe docs\")]
recipe:
    echo hi
    # Indented comment
[doc('Single quoted')]
";
        assert_eq!(
            comment_text(src),
            "Leading comment\nRecipe docs\n\n\nIndented comment\nSingle quoted\n"
        );
    }

    #[test]
    fn drop_superseded_amends_keeps_newest_amend_per_target() {
        let commits = vec![
            Commit {
                hash: "ccc".into(),
                message: "amend! amend! Root subject\n\nFinal replacement".into(),
            },
            Commit {
                hash: "bbb".into(),
                message: "amend! Root subject\n\nEarlier replacement".into(),
            },
            Commit {
                hash: "aaa".into(),
                message: "Root subject\n\nOriginal body".into(),
            },
        ];
        let kept = drop_superseded_amends(commits);
        let hashes: Vec<&str> = kept.iter().map(|c| c.hash.as_str()).collect();
        assert_eq!(hashes, vec!["ccc", "aaa"]);
        assert_eq!(kept[0].message_to_lint(), "Final replacement");
    }

    #[test]
    fn changelog_exclusions_cover_summary_and_released_sections() {
        let text = "\
# Changelog

## [Unreleased]

Summary line one.
Summary line two.

### Added

- New feature.

## [0.2.0] - 2026-01-01

### Fixed

- Old fix.
";
        assert_eq!(changelog_summary_lines(text), HashSet::from([5, 6]));
        assert_eq!(
            changelog_released_lines(text),
            HashSet::from([12, 13, 14, 15, 16])
        );
    }

    #[test]
    fn added_lines_parses_single_multi_and_zero_count_hunks() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,0 +2 @@ fn one() {}
+line2
@@ -5,2 +10,3 @@ fn two() {}
+line10
+line11
+line12
@@ -20,2 +25,0 @@ fn deleted() {}
";
        let added = added_lines(diff);
        assert_eq!(
            added.get("src/lib.rs"),
            Some(&HashSet::from([2, 10, 11, 12]))
        );
    }
}
