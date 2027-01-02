use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::OnceLock;

use er::{Er, ErContextExt as _, ErResult, ErTree, er_all, er_bail};
use regex::Regex;
use serde::Deserialize;

use crate::cli::ReleaseCommand;
use crate::{git, semver, util};

const CRATE: &str = "hdf5-pure";
const RELEASE_FILES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "fuzz/Cargo.lock",
    "CHANGELOG.md",
];
const BREAKING_MARKER: &str = "**Breaking:**";

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    rc: Option<u64>,
}

impl Version {
    fn key(self) -> (u64, u64, u64, u64) {
        (
            self.major,
            self.minor,
            self.patch,
            self.rc.unwrap_or(u64::MAX),
        )
    }

    fn is_rc(self) -> bool {
        self.rc.is_some()
    }

    fn final_version(self) -> Self {
        Self {
            major: self.major,
            minor: self.minor,
            patch: self.patch,
            rc: None,
        }
    }

    fn release_type(self, previous: Self) -> &'static str {
        if self.major != previous.major {
            "major"
        } else if self.minor != previous.minor {
            "minor"
        } else {
            "patch"
        }
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(rc) = self.rc {
            write!(f, "-rc.{rc}")?;
        }
        Ok(())
    }
}

#[derive(Er)]
pub struct VersionError {
    pub text: String,
    #[er(default = "X.Y.Z or X.Y.Z-rc.N")]
    pub expected: &'static str,
}

impl FromStr for Version {
    type Err = ErTree<VersionError>;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| {
            Regex::new(r"^(\d+)\.(\d+)\.(\d+)(?:-rc\.(\d+))?$").expect("valid regex")
        });
        let caps = re.captures(text).er(text)?;
        let rc = match caps.get(4) {
            Some(m) => Some(m.as_str().parse().er(text)?),
            None => None,
        };

        Ok(Self {
            major: caps[1].parse().er(text)?,
            minor: caps[2].parse().er(text)?,
            patch: caps[3].parse().er(text)?,
            rc,
        })
    }
}

#[derive(Debug, Deserialize)]
struct WorkspaceManifest {
    workspace: WorkspaceSection,
}

#[derive(Debug, Deserialize)]
struct WorkspaceSection {
    package: WorkspacePackage,
}

#[derive(Debug, Deserialize)]
struct WorkspacePackage {
    version: String,
    #[serde(default)]
    repository: String,
}

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    packages: Vec<MetadataPackage>,
}

#[derive(Debug, Clone, Deserialize)]
struct MetadataPackage {
    name: String,
    version: String,
    publish: Option<Vec<String>>,
    dependencies: Vec<MetadataDependency>,
}

#[derive(Debug, Clone, Deserialize)]
struct MetadataDependency {
    name: String,
    kind: Option<String>,
}

#[derive(Er)]
pub struct EnterRootError {
    pub root: PathBuf,
}

#[derive(Er)]
pub struct ReleaseError;

pub fn run(command: ReleaseCommand) -> ErResult<(), ReleaseError> {
    let root = util::repo_root().er(())?;
    env::set_current_dir(&root)
        .er::<EnterRootError>(&root)
        .er(())?;

    match command {
        ReleaseCommand::Prepare {
            version,
            summary,
            summary_file,
            skip_api_delta,
        } => {
            let version = version.parse().er(())?;
            cmd_prepare(
                &root,
                version,
                summary.as_deref(),
                summary_file.as_deref(),
                skip_api_delta,
            )
            .er(())
        }
        ReleaseCommand::ReleaseType {
            base,
            for_semver_checks,
        } => cmd_release_type(&base, for_semver_checks).er(()),
        ReleaseCommand::CheckApi {
            base,
            package,
            profile,
        } => cmd_check_api(&root, &base, package.as_deref(), profile.as_deref()).er(()),
        ReleaseCommand::Pr { version } => {
            let version = version.parse().er(())?;
            cmd_pr(version).er(())
        }
        ReleaseCommand::Publish {
            version,
            skip_api_delta,
            dry_run,
        } => {
            let manifest = manifest().er(())?;
            let version = version.as_deref().unwrap_or(&manifest.version);
            let version = version.parse().er(())?;
            cmd_publish(&root, &manifest, version, skip_api_delta, dry_run).er(())
        }
    }
}

fn note(message: &str) {
    println!("\x1b[1m==>\x1b[0m {message}");
}

fn warn(message: &str) {
    eprintln!("\x1b[33m!\x1b[0m {message}");
}

#[derive(Er)]
pub struct RunCmdError {
    pub program: String,
    pub args: Vec<String>,
}

fn run_cmd(program: &str, args: &[&str], stdin_data: Option<&str>) -> ErResult<(), RunCmdError> {
    let e = |_| (program, util::owned_args(args));

    let mut cmd = Command::new(program);
    cmd.args(args);

    let Some(input) = stdin_data else {
        let status = cmd.status().er(e)?;
        return util::check_status(status).er(e);
    };

    let mut child = cmd.stdin(Stdio::piped()).spawn().er(e)?;
    let written = util::write_stdin(child.stdin.take(), input);
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => er_bail!(e, [error, written]),
    };

    er_all!(e, [util::check_status(status), written])?;

    Ok(())
}

#[derive(Er)]
pub struct ReadFileError {
    pub path: PathBuf,
}

fn read_file(path: &Path) -> ErResult<String, ReadFileError> {
    fs::read_to_string(path).er(path)
}

#[derive(Er)]
pub struct WriteFileError {
    pub path: PathBuf,
}

fn write_file(path: &Path, text: &str) -> ErResult<(), WriteFileError> {
    fs::write(path, text).er(path)
}

#[derive(Er)]
pub struct ManifestError;

fn manifest() -> ErResult<WorkspacePackage, ManifestError> {
    let text = read_file(Path::new("Cargo.toml")).er(())?;
    let parsed: WorkspaceManifest = toml::from_str(&text).er(())?;
    Ok(parsed.workspace.package)
}

#[derive(Er)]
pub struct TaggedVersionsError;

fn tagged_versions() -> ErResult<Vec<Version>, TaggedVersionsError> {
    let mut versions = Vec::new();
    for tag in git::here().tags_matching("v*").er(())? {
        if let Some(rest) = tag.strip_prefix('v')
            && let Ok(ver) = rest.parse::<Version>()
        {
            versions.push(ver);
        }
    }

    Ok(versions)
}

#[derive(Er)]
pub struct PublishedPackagesError {
    pub msg: &'static str,
    #[er(default)]
    pub packages: Vec<String>,
}

fn published_packages() -> ErResult<Vec<MetadataPackage>, PublishedPackagesError> {
    let output = Command::new("cargo")
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .output()
        .er("run cargo metadata")?;
    util::check_output(&output).er("cargo metadata failed")?;
    let metadata: CargoMetadata = util::parse_json(&output).er("invalid cargo metadata JSON")?;

    let mut pending: BTreeMap<String, MetadataPackage> = metadata
        .packages
        .into_iter()
        .filter(|pkg| pkg.publish.as_deref() != Some(&[]))
        .map(|pkg| (pkg.name.clone(), pkg))
        .collect();

    let mut ordered = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let ready: Vec<String> = pending
            .values()
            .filter(|pkg| {
                !pkg.dependencies.iter().any(|dep| {
                    dep.kind.as_deref() != Some("dev") && pending.contains_key(&dep.name)
                })
            })
            .map(|pkg| pkg.name.clone())
            .collect();
        if ready.is_empty() {
            let names: Vec<String> = pending.into_keys().collect();
            er_bail!(("dependency cycle", names));
        }
        for name in ready {
            if let Some(pkg) = pending.remove(&name) {
                ordered.push(pkg);
            }
        }
    }

    Ok(ordered)
}

#[derive(Er)]
pub struct ChangedFilesError {
    pub msg: &'static str,
    #[er(default)]
    pub files: Vec<String>,
}

fn changed_release_files() -> ErResult<BTreeSet<String>, ChangedFilesError> {
    let changed: BTreeSet<String> = git::here()
        .modified_files()
        .er("list changed files")?
        .into_iter()
        .collect();
    if changed.is_empty() {
        er_bail!("nothing to commit");
    }

    let unexpected: Vec<String> = changed
        .iter()
        .filter(|f| !RELEASE_FILES.contains(&f.as_str()))
        .cloned()
        .collect();
    if !unexpected.is_empty() {
        er_bail!(("changes outside the release", unexpected));
    }

    Ok(changed)
}

#[derive(Er)]
pub struct SetVersionError {
    pub package: String,
    #[er(default = "no version line")]
    pub msg: &'static str,
}

fn set_version(
    manifest_text: &str,
    version: &str,
    package: &str,
) -> ErResult<String, SetVersionError> {
    let needle = format!("name = \"{package}\"");
    let mut out = String::with_capacity(manifest_text.len());
    let mut seen_name = false;
    let mut replaced = false;
    for line in manifest_text.split_inclusive('\n') {
        if !replaced && line.starts_with(&needle) {
            seen_name = true;
            out.push_str(line);
        } else if !replaced && seen_name && line.starts_with("version = ") {
            out.push_str(&format!("version = \"{version}\"\n"));
            replaced = true;
        } else {
            out.push_str(line);
        }
    }

    if !replaced {
        er_bail!(package);
    }

    Ok(out)
}

fn set_lock_versions(
    lock_text: &str,
    version: &str,
    packages: &[String],
) -> ErResult<String, SetVersionError> {
    let mut text = lock_text.to_owned();
    for package in packages {
        if text.contains(&format!("name = \"{package}\"\n")) {
            text = set_version(&text, version, package)?;
        }
    }

    Ok(text)
}

#[derive(Er)]
pub struct UpdateLockfileError {
    pub path: PathBuf,
    pub msg: &'static str,
}

fn update_lockfile(
    path: &Path,
    version: &str,
    packages: &[String],
) -> ErResult<(), UpdateLockfileError> {
    let text = fs::read_to_string(path).er((path, "read"))?;
    let updated = set_lock_versions(&text, version, packages).er((path, "set versions"))?;
    fs::write(path, updated).er((path, "write"))
}

#[derive(Er)]
pub struct SetWorkspaceVersionError {
    pub msg: &'static str,
}

fn set_workspace_version(
    manifest_text: &str,
    version: &str,
    packages: &[String],
) -> ErResult<String, SetWorkspaceVersionError> {
    static DEP_VER_RE: OnceLock<Regex> = OnceLock::new();
    let dep_ver_re =
        DEP_VER_RE.get_or_init(|| Regex::new(r#"version = "=[^"]+""#).expect("valid regex"));

    let mut out = String::with_capacity(manifest_text.len());
    let mut section = String::new();
    let mut found = false;
    for line in manifest_text.split_inclusive('\n') {
        if line.starts_with('[') {
            section = line.trim().to_owned();
            out.push_str(line);
        } else if section == "[workspace.package]" && line.starts_with("version = ") {
            out.push_str(&format!("version = \"{version}\"\n"));
            found = true;
        } else if section == "[workspace.dependencies]"
            && packages
                .iter()
                .any(|pkg| line.starts_with(&format!("{pkg} = {{")))
        {
            let replacement = format!("version = \"={version}\"");
            out.push_str(&dep_ver_re.replace_all(line, replacement.as_str()));
        } else {
            out.push_str(line);
        }
    }

    if !found {
        er_bail!("missing workspace.package.version");
    }

    Ok(out)
}

fn is_link_def_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix('[') else {
        return false;
    };
    let Some(close) = rest.find(']') else {
        return false;
    };
    close > 0 && rest[close + 1..].starts_with(": ")
}

fn changelog_section<'a>(changelog: &'a str, header: &str) -> Option<&'a str> {
    let prefix = format!("## [{header}]");
    let mut offset = 0;
    let mut start = None;
    for line in changelog.split_inclusive('\n') {
        let line_no_nl = line.strip_suffix('\n').unwrap_or(line);
        if let Some(s) = start {
            if line_no_nl.starts_with("## [") || is_link_def_line(line_no_nl) {
                return Some(&changelog[s..offset]);
            }
        } else if line_no_nl.starts_with(&prefix) {
            start = Some(offset + line.len());
        }
        offset += line.len();
    }

    start.map(|s| &changelog[s..])
}

fn section_has_breaking_changes(section: &str) -> bool {
    if section.contains(BREAKING_MARKER) {
        return true;
    }
    let mut in_breaking = false;
    for line in section.lines() {
        let trimmed_end = line.trim_end_matches([' ', '\t']);
        if !in_breaking {
            if trimmed_end == "### Breaking changes" {
                in_breaking = true;
            }
            continue;
        }
        if line.starts_with("### ") {
            break;
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with("#### ") {
            return true;
        }
    }
    false
}

fn cycle_release_type(changelog: &str) -> &'static str {
    let section = changelog_section(changelog, "Unreleased").unwrap_or("");
    if section_has_breaking_changes(section) {
        "minor"
    } else {
        "patch"
    }
}

fn promoted_version(changelog_diff: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?m)^\+## \[(\d+\.\d+\.\d+)\] - \d{4}-\d{2}-\d{2}$").expect("valid regex")
    });
    re.captures(changelog_diff).map(|c| c[1].to_owned())
}

fn pull_request_release_type(changelog: &str, changelog_diff: &str) -> &'static str {
    if let Some(version) = promoted_version(changelog_diff)
        && let Some(promoted) = changelog_section(changelog, &version)
        && section_has_breaking_changes(promoted)
    {
        return "minor";
    }
    cycle_release_type(changelog)
}

fn split_unreleased_body(body: &str) -> (Option<&str>, &str) {
    let stripped = body.trim_start_matches('\n');
    if stripped.starts_with("### ") {
        return (None, stripped);
    }
    let (prefix, rest) = match stripped.find("\n### ") {
        Some(idx) => (&stripped[..idx], &stripped[idx..]),
        None => (stripped, ""),
    };
    let summary = prefix.trim();
    let existing = (!summary.is_empty()).then_some(summary);
    (existing, rest.trim_start_matches('\n'))
}

#[derive(Er)]
pub struct SetSummaryError {
    pub msg: &'static str,
}

fn set_unreleased_summary(
    changelog: &str,
    summary: Option<&str>,
) -> ErResult<String, SetSummaryError> {
    let marker = "## [Unreleased]\n";
    let (head, body) = changelog.split_once(marker).er("no [Unreleased] section")?;
    let (_, entries) = split_unreleased_body(body);
    let summary_text = match summary.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => format!("{s}\n\n"),
        None => String::new(),
    };

    Ok(format!("{head}{marker}\n{summary_text}{entries}"))
}

#[derive(Er)]
pub struct PromoteChangelogError {
    pub msg: &'static str,
}

fn promote_changelog(
    changelog: &str,
    version: Version,
    previous: Version,
    summary: Option<&str>,
    repo_url: &str,
    today: &str,
) -> ErResult<String, PromoteChangelogError> {
    let marker = "## [Unreleased]\n";
    let (head, body) = changelog.split_once(marker).er("no [Unreleased] section")?;
    let (existing_summary, entries) = split_unreleased_body(body);
    let effective_summary = summary
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(existing_summary);

    let mut section = format!("## [{version}] - {today}\n\n");
    if let Some(s) = effective_summary {
        section.push_str(s);
        section.push_str("\n\n");
    }

    let text = format!("{head}{marker}\n{section}{entries}");

    let links = format!(
        "[Unreleased]: {repo_url}/compare/v{version}...HEAD\n\
         [{version}]: {repo_url}/compare/v{previous}...v{version}"
    );
    let mut out = String::with_capacity(text.len() + links.len());
    let mut replaced = false;
    for line in text.split_inclusive('\n') {
        if !replaced && line.starts_with("[Unreleased]: ") {
            out.push_str(&links);
            if line.ends_with('\n') {
                out.push('\n');
            }
            replaced = true;
        } else {
            out.push_str(line);
        }
    }

    if !replaced {
        er_bail!("missing [Unreleased] link");
    }

    Ok(out)
}

fn bump_allows(release_type: &str, required: &str) -> bool {
    let rank = |word: &str| match word {
        "patch" => 0,
        "minor" => 1,
        "major" => 2,
        _ => 0,
    };
    rank(release_type) >= rank(required)
}

fn semver_checks_release_type(release_type: &str, baseline: Version) -> &'static str {
    if baseline.major > 0 {
        return match release_type {
            "major" => "major",
            "minor" => "minor",
            _ => "patch",
        };
    }
    match release_type {
        "patch" => "minor",
        _ => "major",
    }
}

#[derive(Er)]
pub struct ExistingTagError {
    pub tag: String,
}

#[derive(Er)]
pub struct PreviousReleaseError {
    pub version: String,
    pub msg: &'static str,
}

fn previous_release_baseline(
    tags: &[Version],
    version: Version,
) -> ErResult<Version, PreviousReleaseError> {
    if let Some(latest) = tags.iter().max()
        && *latest > version
    {
        er_bail!(
            (version.to_string(), "newer release already tagged"),
            ExistingTagError::new(format!("v{latest}"))
        );
    }

    tags.iter()
        .copied()
        .filter(|tagged| !tagged.is_rc() && *tagged < version.final_version())
        .max()
        .er(|_| (version.to_string(), "no earlier stable release tag"))
}

fn unwrap_markdown(text: &str) -> String {
    static BLOCK_START: OnceLock<Regex> = OnceLock::new();
    let block_start = BLOCK_START.get_or_init(|| {
        Regex::new(r"^(#|[-*+] |>|```|\||\d+\. |\[[^\]]+\]: )").expect("valid regex")
    });
    static MULTI_BLANK: OnceLock<Regex> = OnceLock::new();
    let multi_blank = MULTI_BLANK.get_or_init(|| Regex::new(r"\n{3,}").expect("valid regex"));

    let mut lines: Vec<String> = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        let body = line.trim_start();
        if body.starts_with("```") {
            fenced = !fenced;
            lines.push(line.to_owned());
            continue;
        }
        let continues = !fenced
            && !body.is_empty()
            && lines
                .last()
                .is_some_and(|prev| !prev.trim().is_empty() && !prev.trim_start().starts_with('#'))
            && !block_start.is_match(body);

        if continues && let Some(last) = lines.last_mut() {
            let trimmed = last.trim_end().to_owned();
            *last = format!("{trimmed} {body}");
        } else {
            lines.push(line.to_owned());
        }
    }

    let joined = lines.join("\n");
    let collapsed = multi_blank.replace_all(&joined, "\n\n");
    format!("{}\n", collapsed.trim_matches('\n'))
}

#[derive(Er)]
pub struct ReleaseNotesError {
    pub header: String,
    pub msg: &'static str,
}

fn release_notes(version: Version) -> ErResult<String, ReleaseNotesError> {
    let version_str = version.to_string();
    let header = if version.is_rc() {
        "Unreleased"
    } else {
        version_str.as_str()
    };

    let changelog = read_file(Path::new("CHANGELOG.md")).er((header, "read changelog"))?;
    let section = changelog_section(&changelog, header).er((header, "not in CHANGELOG.md"))?;

    Ok(unwrap_markdown(section))
}

#[derive(Er)]
pub struct ChangelogDiffError {
    pub base: String,
    pub msg: &'static str,
}

fn changelog_diff(base: &str) -> ErResult<String, ChangelogDiffError> {
    let repo = git::here();
    if !repo.is_commit(base).er((base, "look up commit"))? {
        er_bail!((base, "unknown base commit"));
    }

    Ok(repo
        .path_diff_from_base(base, "CHANGELOG.md")
        .er((base, "diff CHANGELOG.md"))?
        .trim()
        .to_owned())
}

fn is_release_subject(subject: &str, tag: &str) -> bool {
    let Some(rest) = subject.strip_prefix(&format!("Release {tag}")) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let Some(inner) = rest.strip_prefix(" (#").and_then(|s| s.strip_suffix(')')) else {
        return false;
    };
    !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Er)]
pub struct MismatchError {
    pub found: String,
    pub expected: String,
}

#[derive(Er)]
pub struct ReleaseBranchError {
    pub branch: String,
    pub msg: &'static str,
}

fn check_release_branch(branch: &str) -> ErResult<(), ReleaseBranchError> {
    if git::here()
        .branch_exists(branch)
        .er((branch, "look up branch"))?
    {
        er_bail!((branch, "branch already exists"));
    }

    Ok(())
}

#[derive(Er)]
pub struct CmdPrepareError {
    pub tag: String,
    pub msg: &'static str,
}

fn cmd_prepare(
    root: &Path,
    version: Version,
    summary_arg: Option<&str>,
    summary_file: Option<&Path>,
    skip_api_delta: bool,
) -> ErResult<(), CmdPrepareError> {
    let tag = format!("v{version}");
    let branch = format!("release-{tag}");
    let repo = git::here();

    let e = |msg| (&tag, msg);

    let current_branch = repo.current_branch().er(e("read branch"))?;
    if current_branch != "master" {
        er_bail!(
            e("wrong branch"),
            MismatchError::new(current_branch, "master")
        );
    }
    if !repo.is_clean().er(e("read working tree"))? {
        er_bail!(e("dirty working tree"));
    }

    repo.fetch_tags().er(e("fetch tags"))?;

    let tags = tagged_versions().er(e("list releases"))?;
    let previous = tags.iter().copied().max().er(e("no release tags"))?;
    let previous_stable = tags
        .iter()
        .copied()
        .filter(|v| !v.is_rc())
        .max()
        .er(e("no stable release tags"))?;

    let pkg_manifest = manifest().er(e("read version"))?;
    let current: Version = pkg_manifest
        .version
        .parse()
        .er(e("bad version in Cargo.toml"))?;

    if tags.contains(&version) {
        er_bail!(e("version already tagged"));
    }
    if previous > version {
        er_bail!(
            e("newer release already tagged"),
            ExistingTagError::new(format!("v{previous}"))
        );
    }
    if previous.is_rc() && previous.final_version() != version.final_version() {
        er_bail!(
            e("unfinished release candidate"),
            ExistingTagError::new(format!("v{previous}"))
        );
    }
    if current != previous {
        er_bail!(
            e("Cargo.toml differs from last tag"),
            MismatchError::new(current.to_string(), previous.to_string())
        );
    }

    check_release_branch(&branch).er(e("check release branch"))?;

    let changelog_path = Path::new("CHANGELOG.md");
    let changelog = read_file(changelog_path).er(e("read changelog"))?;
    let unreleased =
        changelog_section(&changelog, "Unreleased").er(e("missing [Unreleased] section"))?;
    if unreleased.trim().is_empty() {
        er_bail!(e("empty [Unreleased] section"));
    }

    let release_type = version.final_version().release_type(previous_stable);
    let required = cycle_release_type(&changelog);
    if !bump_allows(release_type, required) {
        er_bail!(
            e("version bump too small"),
            MismatchError::new(release_type, required)
        );
    }

    let summary_owned: Option<String> = if let Some(path) = summary_file {
        Some(read_file(path).er(e("read summary"))?)
    } else {
        summary_arg.map(ToOwned::to_owned)
    };

    let version_str = version.to_string();
    if !version.is_rc() && changelog_section(&changelog, &version_str).is_some() {
        er_bail!(e("version already in CHANGELOG.md"));
    }

    note(&format!("Preparing {tag} after v{previous}"));

    if skip_api_delta {
        warn("Skipping the public-API delta report (--skip-api-delta)");
    } else {
        note(&format!("Public API delta since v{previous_stable}"));
        let release_type_word = semver_checks_release_type(release_type, previous_stable);
        let baseline_str = previous_stable.to_string();
        semver::check_all(root, release_type_word, Some(&baseline_str), None, None)
            .er(e("check API"))?;
        note("API compatibility passed");
    }

    note(&format!(
        "Setting the published package versions to {version}"
    ));
    let names: Vec<String> = published_packages()
        .er(e("list packages"))?
        .into_iter()
        .map(|p| p.name)
        .collect();
    let cargo_toml = Path::new("Cargo.toml");
    let cargo_toml_text = read_file(cargo_toml).er(e("read manifest"))?;
    let updated_manifest =
        set_workspace_version(&cargo_toml_text, &version_str, &names).er(e("update Cargo.toml"))?;
    write_file(cargo_toml, &updated_manifest).er(e("update Cargo.toml"))?;

    for lock in ["Cargo.lock", "fuzz/Cargo.lock"] {
        update_lockfile(Path::new(lock), &version_str, &names).er(e("update lockfile"))?;
    }

    if version.is_rc() {
        if summary_owned
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            note("Adding summary to CHANGELOG.md [Unreleased]");
            let updated = set_unreleased_summary(&changelog, summary_owned.as_deref())
                .er(e("update CHANGELOG.md"))?;
            write_file(changelog_path, &updated).er(e("update CHANGELOG.md"))?;
        }
    } else {
        note(&format!(
            "Promoting CHANGELOG.md [Unreleased] into [{version}]"
        ));
        let today = util::today_utc_iso();
        let promoted = promote_changelog(
            &changelog,
            version,
            previous_stable,
            summary_owned.as_deref(),
            &pkg_manifest.repository,
            &today,
        )
        .er(e("promote CHANGELOG.md"))?;
        write_file(changelog_path, &promoted).er(e("update CHANGELOG.md"))?;
    }

    note("Checking and packaging the published workspace packages");
    run_cmd(
        "cargo",
        &["check", "--locked", "--all-features", "-p", CRATE],
        None,
    )
    .er(e("cargo check"))?;
    run_cmd(
        "cargo",
        &["fetch", "--locked", "--manifest-path", "fuzz/Cargo.toml"],
        None,
    )
    .er(e("fetch fuzz dependencies"))?;
    run_cmd(
        "cargo",
        &["publish", "--dry-run", "--allow-dirty", "--workspace"],
        None,
    )
    .er(e("cargo publish --dry-run"))?;

    note(&format!(
        "Prepared {tag} in the working tree. Next: `just release::pr {version}`"
    ));
    repo.print_status().er(e("print status"))
}

#[derive(Er)]
pub struct CmdReleaseTypeError {
    pub base: String,
}

fn cmd_release_type(base: &str, for_semver_checks: bool) -> ErResult<(), CmdReleaseTypeError> {
    let changelog = read_file(Path::new("CHANGELOG.md")).er(base)?;
    let diff = changelog_diff(base).er(base)?;
    let mut release_type = pull_request_release_type(&changelog, &diff);
    if for_semver_checks {
        let baseline = manifest().er(base)?.version.parse().er(base)?;
        release_type = semver_checks_release_type(release_type, baseline);
    }

    println!("{release_type}");

    Ok(())
}

#[derive(Er)]
pub struct CmdCheckApiError {
    pub base: String,
    pub msg: &'static str,
}

fn cmd_check_api(
    root: &Path,
    base: &str,
    package: Option<&str>,
    profile: Option<&str>,
) -> ErResult<(), CmdCheckApiError> {
    let e = |msg| (base, msg);

    let diff = changelog_diff(base).er(e("diff changelog"))?;
    let version: Version = manifest()
        .er(e("read version"))?
        .version
        .parse()
        .er(e("bad version in Cargo.toml"))?;
    let base_cargo_text = git::here()
        .file_at(base, "Cargo.toml")
        .er(e("read Cargo.toml at base"))?;
    let base_manifest: WorkspaceManifest =
        toml::from_str(&base_cargo_text).er(e("invalid base Cargo.toml"))?;
    let base_version = base_manifest
        .workspace
        .package
        .version
        .parse()
        .er(e("invalid base version"))?;

    let baseline = if version != base_version {
        let tags = tagged_versions().er(e("list releases"))?;
        Some(previous_release_baseline(&tags, version).er(e("find previous release"))?)
    } else {
        None
    };

    let changelog = read_file(Path::new("CHANGELOG.md")).er(e("read changelog"))?;
    let release_type = pull_request_release_type(&changelog, &diff);
    let release_type_word = semver_checks_release_type(release_type, baseline.unwrap_or(version));
    let baseline_str = baseline.map(|v| v.to_string());

    semver::check_all(
        root,
        release_type_word,
        baseline_str.as_deref(),
        package,
        profile,
    )
    .er(e("check API"))
}

#[derive(Er)]
pub struct CmdPrError {
    pub tag: String,
    pub msg: &'static str,
}

fn cmd_pr(version: Version) -> ErResult<(), CmdPrError> {
    let tag = format!("v{version}");
    let branch = format!("release-{tag}");
    let repo = git::here();

    let e = |msg| (&tag, msg);

    let current_branch = repo.current_branch().er(e("read branch"))?;
    if current_branch != "master" {
        er_bail!(
            e("wrong branch"),
            MismatchError::new(current_branch, "master")
        );
    }

    let current = manifest().er(e("read version"))?.version;
    let expected = version.to_string();
    if current != expected {
        er_bail!(
            e("wrong version in Cargo.toml"),
            MismatchError::new(current, expected)
        );
    }

    let changed = changed_release_files().er(e("check changed files"))?;

    check_release_branch(&branch).er(e("check release branch"))?;

    note(&format!("Committing on {branch}"));
    repo.create_branch(&branch).er(e("create release branch"))?;
    let changed_paths: Vec<&str> = changed.iter().map(String::as_str).collect();
    repo.stage(&changed_paths).er(e("stage release"))?;
    let commit_msg = format!("Release {tag}");
    repo.commit(&commit_msg).er(e("commit release"))?;
    repo.print_head_summary().er(e("print commit"))?;

    print!("Push {branch} and open the pull request? [y/N] ");
    io::stdout().flush().er(e("print question"))?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer).er(e("read answer"))?;
    if !answer.trim().eq_ignore_ascii_case("y") {
        note(&format!("Not pushed. The commit is on {branch}"));
        return Ok(());
    }

    repo.push_new_branch(&branch).er(e("push release branch"))?;
    run_cmd(
        "gh",
        &[
            "pr",
            "create",
            "--base",
            "master",
            "--head",
            &branch,
            "--title",
            &commit_msg,
            "--body",
            "",
        ],
        None,
    )
    .er(e("open pull request"))
}

#[derive(Er)]
pub struct PackageVersionError {
    pub package: String,
    pub version: String,
}

#[derive(Er)]
pub struct ReleaseCommitError {
    pub sha: String,
    pub msg: &'static str,
}

fn check_release_commit(sha: &str, tag: &str) -> ErResult<(), ReleaseCommitError> {
    let repo = git::here();
    let e = |msg| (sha, msg);

    if !repo
        .is_ancestor(sha, "origin/master")
        .er(e("compare HEAD with origin/master"))?
    {
        er_bail!(e("HEAD is not on origin/master"));
    }

    let subject = repo.head_subject().er(e("read HEAD"))?;
    if !is_release_subject(&subject, tag) {
        er_bail!(
            e("not the release commit"),
            MismatchError::new(subject, format!("Release {tag}"))
        );
    }

    Ok(())
}

#[derive(Er)]
pub struct ListReleasesError;

fn release_exists(tag: &str) -> ErResult<bool, ListReleasesError> {
    let output = Command::new("gh")
        .args([
            "api",
            "repos/{owner}/{repo}/releases?per_page=100",
            "--paginate",
            "--jq",
            ".[].tag_name",
        ])
        .output()
        .er(())?;
    util::check_output(&output).er(())?;

    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|name| name == tag))
}

#[derive(Er)]
pub struct CmdPublishError {
    pub tag: String,
    pub msg: &'static str,
}

fn cmd_publish(
    root: &Path,
    pkg_manifest: &WorkspacePackage,
    version: Version,
    skip_api_delta: bool,
    dry_run: bool,
) -> ErResult<(), CmdPublishError> {
    let version_str = version.to_string();
    let tag = format!("v{version}");
    let repo = git::here();

    let e = |msg| (&tag, msg);

    let sha = repo.head().er(e("read HEAD"))?;

    if pkg_manifest.version != version_str {
        er_bail!(
            e("wrong version in Cargo.toml"),
            MismatchError::new(&pkg_manifest.version, &version_str)
        );
    }
    if !repo.is_clean().er(e("read working tree"))? {
        er_bail!(e("dirty working tree"));
    }

    repo.fetch_master_and_tags()
        .er(e("fetch master and tags"))?;

    check_release_commit(&sha, &tag).er(e("check release commit"))?;

    let changelog = read_file(Path::new("CHANGELOG.md")).er(e("read changelog"))?;
    if !version.is_rc() && changelog_section(&changelog, &version_str).is_none() {
        er_bail!(e("version missing from CHANGELOG.md"));
    }

    let packages = published_packages().er(e("list packages"))?;
    let mismatches = packages
        .iter()
        .filter(|pkg| pkg.version != version_str)
        .map(|pkg| PackageVersionError::new(&pkg.name, &pkg.version));
    er_all!(e("wrong package version"), mismatches)?;

    let tags = tagged_versions().er(e("list releases"))?;
    let previous_stable =
        previous_release_baseline(&tags, version).er(e("find previous release"))?;
    let release_type = version.final_version().release_type(previous_stable);

    if skip_api_delta {
        warn("Skipping the public-API delta gate (--skip-api-delta)");
    } else {
        note(&format!(
            "Public API delta since v{previous_stable}, for a {release_type} release"
        ));
        let release_type_word = semver_checks_release_type(release_type, previous_stable);
        let baseline_str = previous_stable.to_string();
        semver::check_all(root, release_type_word, Some(&baseline_str), None, None)
            .er(e("check API"))?;
        note("API compatibility passed");
    }

    note("Checking and packaging the published workspace packages");
    run_cmd(
        "cargo",
        &["check", "--locked", "--all-features", "-p", CRATE],
        None,
    )
    .er(e("cargo check"))?;
    run_cmd("cargo", &["publish", "--dry-run", "--workspace"], None)
        .er(e("cargo publish --dry-run"))?;

    if dry_run {
        note(&format!("Dry run: {tag} would be published from {sha}"));
        return Ok(());
    }

    let user_agent = format!("{CRATE} release script");
    for package in &packages {
        let url = format!("https://crates.io/api/v1/crates/{}/{version}", package.name);
        let published = util::http_get_optional(&url, &user_agent)
            .er(e("query crates.io"))?
            .is_some();
        if published {
            note(&format!(
                "{} {version} is already on crates.io",
                package.name
            ));
        } else {
            note(&format!(
                "Publishing {} {version} to crates.io",
                package.name
            ));
            run_cmd("cargo", &["publish", "-p", &package.name], None).er(e("publish package"))?;
        }
    }

    let remote_sha = repo
        .remote_tag_target(&tag)
        .er(e("look up tag on origin"))?;
    if let Some(remote_sha) = remote_sha {
        if remote_sha != sha {
            er_bail!(
                e("remote tag mismatch"),
                MismatchError::new(remote_sha, &sha)
            );
        }
        note(&format!("{tag} already exists"));
    } else {
        if repo.tag_exists(&tag).er(e("look up tag"))? {
            let local_sha = repo.local_tag_target(&tag).er(e("look up tag"))?;
            if local_sha != sha {
                er_bail!(e("local tag mismatch"), MismatchError::new(local_sha, &sha));
            }
        } else {
            note(&format!("Tagging {tag}"));
            let msg = format!("Release {tag}");
            repo.create_annotated_tag(&tag, &msg).er(e("create tag"))?;
        }
        repo.push_tag(&tag).er(e("push tag"))?;
    }

    if release_exists(&tag).er(e("list GitHub releases with gh"))? {
        note(&format!("GitHub release {tag} already exists"));
    } else {
        note(&format!("Creating GitHub release {tag}"));
        let mut notes = release_notes(version).er(e("write release notes"))?;
        notes.push_str(&format!(
            "\n**Full changelog:** {}/compare/v{previous_stable}...{tag}\n",
            pkg_manifest.repository
        ));
        let mut args = vec![
            "release",
            "create",
            &tag,
            "--verify-tag",
            "--title",
            &tag,
            "--notes-file",
            "-",
        ];
        if version.is_rc() {
            args.push("--prerelease");
        }
        run_cmd("gh", &args, Some(&notes)).er(e("create GitHub release"))?;
    }

    note(&format!("Done: {tag}"));

    if skip_api_delta {
        warn(&format!(
            "{tag} was published without the public-API delta check (--skip-api-delta)"
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use er::ErTest;

    use super::*;

    #[test]
    fn version_ordering_puts_rc_before_final() -> ErTest {
        let rc1: Version = "0.49.0-rc.1".parse()?;
        let rc2: Version = "0.49.0-rc.2".parse()?;
        let final_v: Version = "0.49.0".parse()?;
        assert!(rc1 < rc2);
        assert!(rc2 < final_v);

        Ok(())
    }

    #[test]
    fn set_lock_versions_updates_exact_packages_only() -> ErTest {
        let lock = "\
[[package]]
name = \"hdf5-pure\"
version = \"0.48.0\"

[[package]]
name = \"hdf5-pure-core\"
version = \"0.48.0\"
";
        let updated = set_lock_versions(lock, "0.49.0", &["hdf5-pure".to_owned()])?;
        assert!(updated.contains("name = \"hdf5-pure\"\nversion = \"0.49.0\""));
        assert!(updated.contains("name = \"hdf5-pure-core\"\nversion = \"0.48.0\""));

        Ok(())
    }

    #[test]
    fn release_type_detects_breaking_changes_and_subheadings() {
        let non_empty = "## [Unreleased]\n\n### Breaking changes\n\n#### Core\n\n- Removed `X`.\n";
        assert_eq!(cycle_release_type(non_empty), "minor");

        let empty_sub =
            "## [Unreleased]\n\n### Breaking changes\n\n#### Core\n\n### Fixed\n\n- Fix.\n";
        assert_eq!(cycle_release_type(empty_sub), "patch");

        let promoted =
            "## [Unreleased]\n\n## [0.49.0] - 2026-12-22\n\n### Breaking changes\n\n- Removed.\n";
        assert_eq!(
            pull_request_release_type(promoted, "+## [0.49.0] - 2026-12-22\n"),
            "minor"
        );
    }

    #[test]
    fn unwrap_markdown_preserves_fences_and_unwraps_items() {
        let input = "\n\nIntro\nwrapped.\n\n- Item\n  wraps.\n\n```sh\ncargo publish \\\n  -p hdf5-pure\n```\n";
        let expected =
            "Intro wrapped.\n\n- Item wraps.\n\n```sh\ncargo publish \\\n  -p hdf5-pure\n```\n";
        assert_eq!(unwrap_markdown(input), expected);
    }

    #[test]
    fn promote_changelog_inserts_dated_section_and_links() -> ErTest {
        let changelog = "## [Unreleased]\n\n### Fixed\n\n- Fix.\n\n[Unreleased]: https://example.com/compare/v0.48.0...HEAD\n";
        let out = promote_changelog(
            changelog,
            "0.49.0".parse()?,
            "0.48.0".parse()?,
            Some("Summary."),
            "https://example.com",
            "2026-12-30",
        )?;
        assert!(
            out.contains("## [Unreleased]\n\n## [0.49.0] - 2026-12-30\n\nSummary.\n\n### Fixed")
        );
        assert!(out.contains("[Unreleased]: https://example.com/compare/v0.49.0...HEAD\n[0.49.0]: https://example.com/compare/v0.48.0...v0.49.0\n"));

        Ok(())
    }
}
