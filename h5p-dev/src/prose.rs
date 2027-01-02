use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Output, Stdio};
use std::sync::OnceLock;
use std::thread;

use er::{Er, ErContextExt as _, ErPanicExt as _, ErResult, er_all, er_bail};
use regex::Regex;
use serde::Deserialize;

use crate::cli::ProseCommand;
use crate::git;
use crate::util;

const PINNED_VERSION: &str = "3.33.1";
const OWN_STYLE: &str = ".vale/styles/Hdf5Pure";
const LINT_FLAGS: &[&str] = &["--no-skip", "--no-exit", "--output=JSON"];
const BATCH_SIZE: usize = 200;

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

#[derive(Er)]
pub struct ProseError;

pub fn run(command: ProseCommand) -> ErResult<ExitCode, ProseError> {
    let root = util::repo_root().er(())?;
    let engine = select_engine().er(())?;

    if !matches!(command, ProseCommand::Sync) {
        ensure_synced(&engine, &root).er(())?;
    }

    match command {
        ProseCommand::Sync => {
            let status = run_sync(&engine, &root, &[]).er(())?;
            Ok(exit_code(status.code().unwrap_or(1)))
        }
        ProseCommand::Test => {
            let code = run_test_rules(&engine, &root).er(())?;
            Ok(exit_code(code))
        }
        ProseCommand::Docs => {
            let files = docs_files(&root).er(())?;
            print_listing(&lint_whole_files(&engine, &root, &files).er(())?);
            Ok(ExitCode::SUCCESS)
        }
        ProseCommand::Source => {
            let files = source_files(&root).er(())?;
            print_listing(&lint_whole_files(&engine, &root, &files).er(())?);
            Ok(ExitCode::SUCCESS)
        }
        ProseCommand::Scripts => {
            let mut alerts = Vec::new();
            for path in script_files(&root).er(())? {
                alerts.extend(lint_comments(&engine, &root, &path).er(())?);
            }
            print_listing(&alerts);
            Ok(ExitCode::SUCCESS)
        }
        ProseCommand::Commits { range } => {
            let mut alerts = Vec::new();
            for commit in commits_in(&root, &range).er(())? {
                alerts.extend(lint_commit(&engine, &root, &commit).er(())?);
            }
            print_listing(&alerts);
            Ok(ExitCode::SUCCESS)
        }
        ProseCommand::Added { base } => {
            let code = cmd_added(&engine, &root, &base).er(())?;
            Ok(exit_code(code))
        }
        ProseCommand::All => {
            let docs = docs_files(&root).er(())?;
            print_listing(&lint_whole_files(&engine, &root, &docs).er(())?);
            let source = source_files(&root).er(())?;
            print_listing(&lint_whole_files(&engine, &root, &source).er(())?);
            let mut script_alerts = Vec::new();
            for path in script_files(&root).er(())? {
                script_alerts.extend(lint_comments(&engine, &root, &path).er(())?);
            }
            print_listing(&script_alerts);
            let mut commit_alerts = Vec::new();
            for commit in commits_in(&root, "origin/master..HEAD").er(())? {
                commit_alerts.extend(lint_commit(&engine, &root, &commit).er(())?);
            }
            print_listing(&commit_alerts);
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn exit_code(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

#[derive(Er)]
pub struct SelectEngineError {
    pub msg: &'static str,
}

fn select_engine() -> ErResult<Engine, SelectEngineError> {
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
        match util::reported_version(&on_path, &["--version"]) {
            Ok(ver) if ver == PINNED_VERSION => {}
            Ok(ver) => eprintln!("vale {ver} on PATH differs from bundled {PINNED_VERSION}"),
            Err(error) => eprintln!("{}", error.er_report()),
        }

        let description = on_path.display().to_string();
        return Ok(Engine {
            binary: on_path,
            description,
        });
    }

    er_bail!("vale not found");
}

#[derive(Er)]
pub struct RunValeError {
    pub binary: PathBuf,
}

fn run_vale(
    engine: &Engine,
    root: &Path,
    args: &[&str],
    stdin_text: Option<&str>,
) -> ErResult<Output, RunValeError> {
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

    let mut child = cmd.spawn().er(&engine.binary)?;

    let (output, written) = if let Some(text) = stdin_text {
        let stdin = child.stdin.take();
        thread::scope(|scope| {
            let writer = scope.spawn(move || util::write_stdin(stdin, text));
            let output = child.wait_with_output();
            (output, writer.join().er_panic(()).flatten())
        })
    } else {
        (child.wait_with_output(), Ok(()))
    };

    let output = match output {
        Ok(output) => output,
        Err(error) => er_bail!(&engine.binary, [error, written]),
    };

    er_all!(&engine.binary, [util::check_output(&output), written])?;

    Ok(output)
}

#[derive(Er)]
pub struct RunSyncError {
    pub binary: PathBuf,
}

fn run_sync(engine: &Engine, root: &Path, flags: &[&str]) -> ErResult<ExitStatus, RunSyncError> {
    Command::new(&engine.binary)
        .arg("sync")
        .args(flags)
        .current_dir(root)
        .status()
        .er(&engine.binary)
}

fn ensure_synced(engine: &Engine, root: &Path) -> ErResult<(), RunSyncError> {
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

    let status = run_sync(engine, root, flags)?;
    util::check_status(status).er(&engine.binary)
}

#[derive(Er)]
pub struct TestRulesError {
    pub binary: PathBuf,
}

fn run_test_rules(engine: &Engine, root: &Path) -> ErResult<i32, TestRulesError> {
    let status = Command::new(&engine.binary)
        .args(["test", "--no-skip", "--coverage", OWN_STYLE])
        .current_dir(root)
        .status()
        .er(&engine.binary)?;
    Ok(status.code().unwrap_or(1))
}

#[derive(Er)]
pub struct ParseAlertsError;

fn parse_alerts(
    output: &Output,
    where_override: Option<&str>,
    commit: bool,
) -> ErResult<Vec<Alert>, ParseAlertsError> {
    if output.stdout.trim_ascii().is_empty() {
        return Ok(Vec::new());
    }

    let parsed: BTreeMap<String, Vec<ValeJsonAlert>> = util::parse_json(output).er(())?;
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

#[derive(Er)]
pub struct TrackedFilesError;

fn tracked_files(root: &Path) -> ErResult<Vec<String>, TrackedFilesError> {
    let mut files: Vec<String> = git::at(root)
        .working_files()
        .er(())?
        .into_iter()
        .filter(|p| root.join(p).is_file())
        .collect();
    files.sort();
    Ok(files)
}

fn docs_files(root: &Path) -> ErResult<Vec<String>, TrackedFilesError> {
    Ok(tracked_files(root)?
        .into_iter()
        .filter(|p| p.ends_with(".md") && !p.ends_with("summary.md"))
        .collect())
}

fn source_files(root: &Path) -> ErResult<Vec<String>, TrackedFilesError> {
    Ok(tracked_files(root)?
        .into_iter()
        .filter(|p| p.ends_with(".rs"))
        .collect())
}

fn script_files(root: &Path) -> ErResult<Vec<String>, TrackedFilesError> {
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

#[derive(Er)]
pub struct LintFilesError {
    pub msg: &'static str,
}

fn lint_whole_files(
    engine: &Engine,
    root: &Path,
    paths: &[String],
) -> ErResult<Vec<Alert>, LintFilesError> {
    let mut found = Vec::new();
    for batch in paths.chunks(BATCH_SIZE) {
        let mut args: Vec<&str> = Vec::with_capacity(LINT_FLAGS.len() + batch.len());
        args.extend_from_slice(LINT_FLAGS);
        args.extend(batch.iter().map(String::as_str));
        let output = run_vale(engine, root, &args, None).er("lint files")?;
        found.extend(parse_alerts(&output, None, false).er("read alerts")?);
    }

    Ok(found)
}

#[derive(Er)]
pub struct LintCommentsError {
    pub path: PathBuf,
}

fn lint_comments(
    engine: &Engine,
    root: &Path,
    path: &str,
) -> ErResult<Vec<Alert>, LintCommentsError> {
    let full_path = root.join(path);
    let raw = fs::read(&full_path).er(path)?;
    let text = comment_text(&String::from_utf8_lossy(&raw));
    let mut args = LINT_FLAGS.to_vec();
    args.push("--ext=.md");
    let output = run_vale(engine, root, &args, Some(&text)).er(path)?;
    parse_alerts(&output, Some(path), false).er(path)
}

#[derive(Er)]
pub struct CommitsError {
    pub range: String,
}

fn commits_in(root: &Path, revision_range: &str) -> ErResult<Vec<Commit>, CommitsError> {
    let found = git::at(root)
        .commit_messages(revision_range)
        .er(revision_range)?
        .into_iter()
        .filter(|commit| !commit.message.starts_with("fixup! "))
        .map(|commit| Commit {
            hash: commit.hash,
            message: commit.message,
        })
        .collect();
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

#[derive(Er)]
pub struct LintCommitError {
    pub hash: String,
}

fn lint_commit(
    engine: &Engine,
    root: &Path,
    commit: &Commit,
) -> ErResult<Vec<Alert>, LintCommitError> {
    let message = commit.message_to_lint();
    if message.trim().is_empty() {
        return Ok(Vec::new());
    }

    let mut args = LINT_FLAGS.to_vec();
    args.push("--ext=.commit");
    let output = run_vale(engine, root, &args, Some(&message)).er(&commit.hash)?;
    parse_alerts(&output, Some(&commit.hash), true).er(&commit.hash)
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

#[derive(Er)]
pub struct UntrackedError {
    #[er(default)]
    pub path: Option<PathBuf>,
}

fn untracked_added(root: &Path) -> ErResult<HashMap<String, HashSet<usize>>, UntrackedError> {
    let mut added = HashMap::new();
    for path in git::at(root).untracked_files().er(())? {
        let full = root.join(&path);
        if !full.is_file() {
            continue;
        }
        let bytes = fs::read(&full).er(&full)?;
        let count = count_byte_lines(&bytes);
        if count > 0 {
            added.insert(path, (1..=count).collect());
        }
    }

    Ok(added)
}

#[derive(Er)]
pub struct MergeBaseError {
    pub base: String,
    pub msg: &'static str,
}

fn merge_base_with_head(root: &Path, base: &str) -> ErResult<String, MergeBaseError> {
    let repo = git::at(root);
    if !repo.is_commit(base).er((base, "look up commit"))? {
        er_bail!((base, "no such commit"));
    }

    repo.merge_base_with_head(base)
        .er((base, "find merge base"))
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

#[derive(Er)]
pub struct AddedSinceError {
    pub merge_base: String,
    pub msg: &'static str,
}

fn added_since(
    root: &Path,
    merge_base: &str,
) -> ErResult<HashMap<String, HashSet<usize>>, AddedSinceError> {
    let diff = git::at(root)
        .added_lines_since(merge_base)
        .er((merge_base, "diff"))?;
    let mut added = added_lines(&diff);
    added.extend(untracked_added(root).er((merge_base, "count untracked lines"))?);

    if let Some(lines) = added.get_mut("CHANGELOG.md") {
        let changelog_path = root.join("CHANGELOG.md");
        if changelog_path.is_file() {
            let raw = fs::read(&changelog_path).er((merge_base, "read CHANGELOG.md"))?;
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

#[derive(Er)]
pub struct CollectRunError {
    pub base: String,
}

fn collect_run(engine: &Engine, root: &Path, base: &str) -> ErResult<AddedRun, CollectRunError> {
    let merge_base = merge_base_with_head(root, base).er(base)?;
    let added = added_since(root, &merge_base).er(base)?;

    let mut linted = docs_files(root).er(base)?;
    linted.extend(source_files(root).er(base)?);
    let prose: Vec<String> = linted
        .into_iter()
        .filter(|path| added.contains_key(path))
        .collect();
    let scripts: Vec<String> = script_files(root)
        .er(base)?
        .into_iter()
        .filter(|path| added.contains_key(path))
        .collect();
    let commits = commits_in(root, &format!("{base}..HEAD")).er(base)?;

    let mut alerts = keep_added(lint_whole_files(engine, root, &prose).er(base)?, &added);
    for path in &scripts {
        alerts.extend(keep_added(
            lint_comments(engine, root, path).er(base)?,
            &added,
        ));
    }

    for commit in &commits {
        alerts.extend(lint_commit(engine, root, commit).er(base)?);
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

#[derive(Er)]
pub struct StyleRuleCountsError {
    pub path: PathBuf,
}

fn style_rule_counts(
    root: &Path,
    styles: &[String],
) -> ErResult<Vec<String>, StyleRuleCountsError> {
    let mut counts = Vec::with_capacity(styles.len());
    for style in styles {
        let style_dir = root.join(".vale").join("styles").join(style);
        let entries = match fs::read_dir(&style_dir) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => er_bail!(&style_dir, error),
        };

        let mut rule_count = 0;
        for entry in entries.into_iter().flatten() {
            let name = entry.er(&style_dir)?.file_name();
            if name
                .to_str()
                .is_some_and(|name| name.ends_with(".yml") && !name.ends_with(".test.yml"))
            {
                rule_count += 1;
            }
        }

        if rule_count > 0 {
            counts.push(format!(
                "style {style}: {}",
                plural(rule_count, "rule file")
            ));
        } else {
            counts.push(format!("style {style}: built into vale"));
        }
    }

    Ok(counts)
}

fn print_group(name: &str, lines: &[String]) {
    println!("::group::{name}");
    for line in lines {
        println!("{line}");
    }
    println!("::endgroup::");
}

#[derive(Er)]
pub struct PrintDetailError {
    pub msg: &'static str,
}

fn print_detail(engine: &Engine, root: &Path, run: &AddedRun) -> ErResult<(), PrintDetailError> {
    let totals = run.totals();
    let config_raw = run_vale(engine, root, &["ls-config"], None).er("read config")?;
    let config: ValeConfig = util::parse_json(&config_raw).er("invalid vale config")?;

    let off: Vec<&str> = config
        .checks
        .iter()
        .filter(|&(_, &on)| !on)
        .map(|(name, _)| name.as_str())
        .collect();

    let merge_base_line = git::at(root)
        .hash_and_subject(&run.merge_base)
        .er("describe merge base")?;
    print_group(
        "vale: range",
        &[
            format!("base ref: {}", run.base),
            format!("merge base: {}", merge_base_line.trim()),
        ],
    );

    let version = run_vale(engine, root, &["--version"], None).er("read version")?;
    print_group(
        "vale: engine",
        &[
            format!("command: {}", engine.description),
            String::from_utf8_lossy(&version.stdout).trim().to_owned(),
        ],
    );

    let mut config_lines = vec![format!("config: {}", config.config_files.join(", "))];
    config_lines.extend(style_rule_counts(root, &config.base_styles).er("count style rules")?);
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

#[derive(Er)]
pub struct CmdAddedError {
    pub base: String,
}

fn cmd_added(engine: &Engine, root: &Path, base: &str) -> ErResult<i32, CmdAddedError> {
    let run = collect_run(engine, root, base).er(base)?;
    for alert in &run.alerts {
        println!("{}", alert.annotation());
    }

    let verbose = env::var("VALE_VERBOSE").is_ok_and(|v| !v.is_empty())
        || env::var("GITHUB_ACTIONS").is_ok_and(|v| !v.is_empty());
    if verbose {
        print_detail(engine, root, &run).er(base)?;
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
