use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::OnceLock;

use er::{Er, ErContextExt as _, ErResult};
use regex::Regex;
use serde::Deserialize;

use crate::cli::ReleaseCommand;
use crate::{semver, util};

const CRATE: &str = "hdf5-pure";
const RELEASE_FILES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "fuzz/Cargo.lock",
    "CHANGELOG.md",
];
const BREAKING_MARKER: &str = "**Breaking:**";

#[derive(Clone, Eq, Er, PartialEq)]
pub enum ReleaseError {
    Invalid { detail: String },
    Io { path: PathBuf },
    Parse { path: PathBuf },
    CommandFailed { command: String },
    Semver,
    Util,
}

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

impl FromStr for Version {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| {
            Regex::new(r"^(\d+)\.(\d+)\.(\d+)(?:-rc\.(\d+))?$").expect("valid regex")
        });
        let Some(caps) = re.captures(text) else {
            return Err(format!(
                "version must be X.Y.Z or X.Y.Z-rc.N (got '{text}')"
            ));
        };
        let major = caps[1]
            .parse()
            .map_err(|_| format!("invalid version '{text}'"))?;
        let minor = caps[2]
            .parse()
            .map_err(|_| format!("invalid version '{text}'"))?;
        let patch = caps[3]
            .parse()
            .map_err(|_| format!("invalid version '{text}'"))?;
        let rc = match caps.get(4) {
            Some(m) => Some(
                m.as_str()
                    .parse()
                    .map_err(|_| format!("invalid version '{text}'"))?,
            ),
            None => None,
        };
        Ok(Self {
            major,
            minor,
            patch,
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

pub fn run(command: ReleaseCommand) -> ErResult<(), ReleaseError> {
    let root = util::repo_root().er(ReleaseError::util)?;
    env::set_current_dir(&root).er(|| ReleaseError::io(&root))?;

    match command {
        ReleaseCommand::Prepare {
            version,
            summary,
            summary_file,
            skip_api_delta,
        } => {
            let version = parse_version(&version)?;
            cmd_prepare(
                &root,
                version,
                summary.as_deref(),
                summary_file.as_deref(),
                skip_api_delta,
            )
        }
        ReleaseCommand::ReleaseType {
            base,
            for_semver_checks,
        } => cmd_release_type(&base, for_semver_checks),
        ReleaseCommand::CheckApi {
            base,
            package,
            profile,
        } => cmd_check_api(&root, &base, package.as_deref(), profile.as_deref()),
        ReleaseCommand::Pr { version } => {
            let version = parse_version(&version)?;
            cmd_pr(version)
        }
        ReleaseCommand::Publish {
            version,
            skip_api_delta,
            dry_run,
        } => {
            let version = match version {
                Some(v) => Some(parse_version(&v)?),
                None => None,
            };
            cmd_publish(&root, version, skip_api_delta, dry_run)
        }
    }
}

fn parse_version(text: &str) -> ErResult<Version, ReleaseError> {
    text.parse::<Version>()
        .map_err(|detail| ReleaseError::invalid(detail).into())
}

fn note(message: &str) {
    println!("\x1b[1m==>\x1b[0m {message}");
}

fn warn(message: &str) {
    eprintln!("\x1b[33m!\x1b[0m {message}");
}

fn run_cmd(program: &str, args: &[&str], stdin_data: Option<&str>) -> ErResult<(), ReleaseError> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    let label = format!("{program} {}", args.join(" "));

    let status = if let Some(input) = stdin_data {
        let mut child = cmd
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| ReleaseError::command_failed(format!("{label}: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(input.as_bytes())
                .map_err(|e| ReleaseError::command_failed(format!("{label} stdin: {e}")))?;
        }
        child
            .wait()
            .map_err(|e| ReleaseError::command_failed(format!("{label}: {e}")))?
    } else {
        cmd.status()
            .map_err(|e| ReleaseError::command_failed(format!("{label}: {e}")))?
    };

    if !status.success() {
        return Err(ReleaseError::command_failed(format!("{label} failed")).into());
    }
    Ok(())
}

fn cmd_output(program: &str, args: &[&str]) -> ErResult<String, ReleaseError> {
    let label = format!("{program} {}", args.join(" "));
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| ReleaseError::command_failed(format!("{label}: {e}")))?;
    if !out.status.success() {
        return Err(ReleaseError::command_failed(format!("{label} failed")).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn manifest() -> ErResult<WorkspacePackage, ReleaseError> {
    let path = Path::new("Cargo.toml");
    let text = fs::read_to_string(path).er(|| ReleaseError::io(path))?;
    let parsed: WorkspaceManifest = toml::from_str(&text).er(|| ReleaseError::parse(path))?;
    Ok(parsed.workspace.package)
}

fn tagged_versions() -> ErResult<Vec<Version>, ReleaseError> {
    let out = cmd_output("git", &["tag", "--list", "v*"])?;
    let mut versions = Vec::new();
    for tag in out.split_whitespace() {
        if let Some(rest) = tag.strip_prefix('v')
            && let Ok(ver) = rest.parse::<Version>()
        {
            versions.push(ver);
        }
    }
    Ok(versions)
}

fn published_packages() -> ErResult<Vec<MetadataPackage>, ReleaseError> {
    let raw = cmd_output(
        "cargo",
        &["metadata", "--locked", "--no-deps", "--format-version", "1"],
    )?;
    let metadata: CargoMetadata = serde_json::from_str(&raw)
        .map_err(|e| ReleaseError::invalid(format!("invalid cargo metadata JSON: {e}")))?;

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
            let names = pending.keys().cloned().collect::<Vec<_>>().join(", ");
            return Err(ReleaseError::invalid(format!(
                "the published packages depend on each other in a cycle: {names}"
            ))
            .into());
        }
        for name in ready {
            if let Some(pkg) = pending.remove(&name) {
                ordered.push(pkg);
            }
        }
    }
    Ok(ordered)
}

fn changed_files() -> ErResult<BTreeSet<String>, ReleaseError> {
    let out = Command::new("git")
        .args(["status", "--porcelain", "-z", "--untracked-files=no"])
        .output()
        .map_err(|e| ReleaseError::command_failed(format!("git status: {e}")))?;
    if !out.status.success() {
        return Err(ReleaseError::command_failed("git status failed").into());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut files = BTreeSet::new();
    for entry in text.split('\0') {
        if entry.len() > 3 {
            files.insert(entry[3..].to_owned());
        }
    }
    Ok(files)
}

fn worktree_clean() -> ErResult<bool, ReleaseError> {
    Ok(cmd_output("git", &["status", "--porcelain", "--untracked-files=no"])?.is_empty())
}

fn set_version(
    manifest_text: &str,
    version: &str,
    package: &str,
) -> ErResult<String, ReleaseError> {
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
        return Err(ReleaseError::invalid(format!("no version line for {package}")).into());
    }
    Ok(out)
}

fn set_lock_versions(
    lock_text: &str,
    version: &str,
    packages: &[String],
) -> ErResult<String, ReleaseError> {
    let mut text = lock_text.to_owned();
    for package in packages {
        if text.contains(&format!("name = \"{package}\"\n")) {
            text = set_version(&text, version, package)?;
        }
    }
    Ok(text)
}

fn set_workspace_version(
    manifest_text: &str,
    version: &str,
    packages: &[String],
) -> ErResult<String, ReleaseError> {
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
        return Err(ReleaseError::invalid("no version line in [workspace.package]").into());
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

fn set_unreleased_summary(
    changelog: &str,
    summary: Option<&str>,
) -> ErResult<String, ReleaseError> {
    let marker = "## [Unreleased]\n";
    let Some((head, body)) = changelog.split_once(marker) else {
        return Err(ReleaseError::invalid("no [Unreleased] section").into());
    };
    let (_, entries) = split_unreleased_body(body);
    let summary_text = match summary.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => format!("{s}\n\n"),
        None => String::new(),
    };
    Ok(format!("{head}{marker}\n{summary_text}{entries}"))
}

fn promote_changelog(
    changelog: &str,
    version: Version,
    previous: Version,
    summary: Option<&str>,
    repo_url: &str,
    today: &str,
) -> ErResult<String, ReleaseError> {
    let marker = "## [Unreleased]\n";
    let Some((head, body)) = changelog.split_once(marker) else {
        return Err(ReleaseError::invalid("no [Unreleased] section").into());
    };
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
        return Err(ReleaseError::invalid(
            "no [Unreleased]: link line to anchor the compare links to",
        )
        .into());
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

fn previous_release_baseline(
    tags: &[Version],
    version: Version,
) -> ErResult<Version, ReleaseError> {
    if tags.iter().any(|&tagged| tagged > version) {
        return Err(
            ReleaseError::invalid(format!("a release after v{version} is already tagged")).into(),
        );
    }
    tags.iter()
        .copied()
        .filter(|tagged| !tagged.is_rc() && *tagged < version.final_version())
        .max()
        .ok_or_else(|| ReleaseError::invalid("no vX.Y.Z tag found").into())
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

        if continues {
            let last = lines.last_mut().expect("checked non-empty");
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

fn release_notes(version: Version) -> ErResult<String, ReleaseError> {
    let path = Path::new("CHANGELOG.md");
    let changelog = fs::read_to_string(path).er(|| ReleaseError::io(path))?;
    let version_str = version.to_string();
    let header = if version.is_rc() {
        "Unreleased"
    } else {
        version_str.as_str()
    };
    let section = changelog_section(&changelog, header)
        .ok_or_else(|| ReleaseError::invalid(format!("CHANGELOG.md has no [{header}] section")))?;
    Ok(unwrap_markdown(section))
}

fn changelog_diff(base: &str) -> ErResult<String, ReleaseError> {
    let verify = Command::new("git")
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{base}^{{commit}}"),
        ])
        .output()
        .map_err(|e| ReleaseError::command_failed(format!("git rev-parse: {e}")))?;
    if !verify.status.success() {
        return Err(ReleaseError::invalid(format!(
            "no such commit: '{base}' (a shallow clone has no remote branches)"
        ))
        .into());
    }
    let range = format!("{base}...HEAD");
    let mut args = util::REPRODUCIBLE_DIFF.to_vec();
    args.extend([range.as_str(), "--", "CHANGELOG.md"]);
    cmd_output("git", &args)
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

fn cmd_prepare(
    root: &Path,
    version: Version,
    summary_arg: Option<&str>,
    summary_file: Option<&Path>,
    skip_api_delta: bool,
) -> ErResult<(), ReleaseError> {
    let tag = format!("v{version}");
    let branch = format!("release-{tag}");

    if cmd_output("git", &["rev-parse", "--abbrev-ref", "HEAD"])? != "master" {
        return Err(ReleaseError::invalid("not on master; prepare a release from master").into());
    }
    if !worktree_clean()? {
        return Err(ReleaseError::invalid("working tree is dirty; commit or stash first").into());
    }
    run_cmd("git", &["fetch", "-q", "--tags"], None)?;

    let tags = tagged_versions()?;
    let previous = tags.iter().copied().max();
    let previous_stable = tags.iter().copied().filter(|v| !v.is_rc()).max();
    let Some(previous_stable) = previous_stable else {
        return Err(ReleaseError::invalid(
            "no vX.Y.Z tag found; run `git fetch --tags` (a shallow clone has none)",
        )
        .into());
    };
    let previous = previous.expect("previous_stable implies previous");
    let pkg_manifest = manifest()?;
    let current = parse_version(&pkg_manifest.version)?;

    if !(previous < version) {
        return Err(ReleaseError::invalid(format!(
            "{version} does not come after the last tag (v{previous})"
        ))
        .into());
    }
    if previous.is_rc() && previous.final_version() != version.final_version() {
        return Err(ReleaseError::invalid(format!(
            "v{previous} is a candidate of {}; finish or abandon that cycle before releasing {version}",
            previous.final_version()
        ))
        .into());
    }
    if current != previous {
        return Err(ReleaseError::invalid(format!(
            "Cargo.toml reads {current}; between releases it reads the last tag (v{previous})"
        ))
        .into());
    }
    if !cmd_output("git", &["tag", "--list", &tag])?.is_empty() {
        return Err(ReleaseError::invalid(format!("tag {tag} already exists")).into());
    }
    if !cmd_output("git", &["branch", "--list", &branch])?.is_empty() {
        return Err(ReleaseError::invalid(format!(
            "branch {branch} already exists; delete it or finish that release first"
        ))
        .into());
    }

    let changelog_path = Path::new("CHANGELOG.md");
    let changelog = fs::read_to_string(changelog_path).er(|| ReleaseError::io(changelog_path))?;
    if changelog_section(&changelog, "Unreleased")
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return Err(ReleaseError::invalid(
            "CHANGELOG.md [Unreleased] is empty; nothing to release",
        )
        .into());
    }

    let release_type = version.final_version().release_type(previous_stable);
    let required = cycle_release_type(&changelog);
    if !bump_allows(release_type, required) {
        return Err(ReleaseError::invalid(format!(
            "CHANGELOG.md [Unreleased] lists breaking changes, which take the next minor; \
             {version} is a {release_type} release"
        ))
        .into());
    }

    let summary_owned: Option<String> = if let Some(path) = summary_file {
        if !path.is_file() {
            return Err(ReleaseError::invalid(format!(
                "summary file not found: {}",
                path.display()
            ))
            .into());
        }
        Some(fs::read_to_string(path).er(|| ReleaseError::io(path))?)
    } else {
        summary_arg.map(ToOwned::to_owned)
    };

    let version_str = version.to_string();
    if !version.is_rc() && changelog_section(&changelog, &version_str).is_some() {
        return Err(ReleaseError::invalid(format!(
            "CHANGELOG.md already has a [{version}] section"
        ))
        .into());
    }

    note(&format!("Preparing {tag} after v{previous}"));

    if skip_api_delta {
        warn("Skipping the public-API delta report (--skip-api-delta)");
    } else {
        note(&format!("Public API delta since v{previous_stable}"));
        let release_type_word = semver_checks_release_type(release_type, previous_stable);
        let baseline_str = previous_stable.to_string();
        semver::check_all(root, release_type_word, Some(&baseline_str), None, None)
            .er(ReleaseError::semver)?;
        note("API compatibility passed");
    }

    note(&format!(
        "Setting the published package versions to {version}"
    ));
    let names: Vec<String> = published_packages()?.into_iter().map(|p| p.name).collect();
    let cargo_toml = Path::new("Cargo.toml");
    let cargo_toml_text = fs::read_to_string(cargo_toml).er(|| ReleaseError::io(cargo_toml))?;
    let updated_manifest = set_workspace_version(&cargo_toml_text, &version_str, &names)?;
    fs::write(cargo_toml, updated_manifest).er(|| ReleaseError::io(cargo_toml))?;

    for lock in [Path::new("Cargo.lock"), Path::new("fuzz/Cargo.lock")] {
        let lock_text = fs::read_to_string(lock).er(|| ReleaseError::io(lock))?;
        let updated_lock = set_lock_versions(&lock_text, &version_str, &names)?;
        fs::write(lock, updated_lock).er(|| ReleaseError::io(lock))?;
    }

    if version.is_rc() {
        if summary_owned
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            note("Adding summary to CHANGELOG.md [Unreleased]");
            let updated = set_unreleased_summary(&changelog, summary_owned.as_deref())?;
            fs::write(changelog_path, updated).er(|| ReleaseError::io(changelog_path))?;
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
        )?;
        fs::write(changelog_path, promoted).er(|| ReleaseError::io(changelog_path))?;
    }

    note("Checking and packaging the published workspace packages");
    run_cmd(
        "cargo",
        &["check", "--locked", "--all-features", "-p", CRATE],
        None,
    )?;
    run_cmd(
        "cargo",
        &["fetch", "--locked", "--manifest-path", "fuzz/Cargo.toml"],
        None,
    )?;
    run_cmd(
        "cargo",
        &["publish", "--dry-run", "--allow-dirty", "--workspace"],
        None,
    )?;

    note(&format!(
        "Prepared {tag} in the working tree. Next: `just release::pr {version}`"
    ));
    run_cmd("git", &["status", "--short"], None)
}

fn cmd_release_type(base: &str, for_semver_checks: bool) -> ErResult<(), ReleaseError> {
    let path = Path::new("CHANGELOG.md");
    let changelog = fs::read_to_string(path).er(|| ReleaseError::io(path))?;
    let diff = changelog_diff(base)?;
    let mut release_type = pull_request_release_type(&changelog, &diff);
    if for_semver_checks {
        let baseline = parse_version(&manifest()?.version)?;
        release_type = semver_checks_release_type(release_type, baseline);
    }
    println!("{release_type}");
    Ok(())
}

fn cmd_check_api(
    root: &Path,
    base: &str,
    package: Option<&str>,
    profile: Option<&str>,
) -> ErResult<(), ReleaseError> {
    let diff = changelog_diff(base)?;
    let version = parse_version(&manifest()?.version)?;
    let base_cargo_text = cmd_output("git", &["show", &format!("{base}:Cargo.toml")])?;
    let base_manifest: WorkspaceManifest = toml::from_str(&base_cargo_text)
        .map_err(|e| ReleaseError::invalid(format!("invalid {base}:Cargo.toml: {e}")))?;
    let base_version = parse_version(&base_manifest.workspace.package.version)?;

    let baseline = if version != base_version {
        Some(previous_release_baseline(&tagged_versions()?, version)?)
    } else {
        None
    };

    let path = Path::new("CHANGELOG.md");
    let changelog = fs::read_to_string(path).er(|| ReleaseError::io(path))?;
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
    .er(ReleaseError::semver)
}

fn cmd_pr(version: Version) -> ErResult<(), ReleaseError> {
    let tag = format!("v{version}");
    let branch = format!("release-{tag}");

    if cmd_output("git", &["rev-parse", "--abbrev-ref", "HEAD"])? != "master" {
        return Err(ReleaseError::invalid("not on master; run this where `prepare` ran").into());
    }
    let current = manifest()?.version;
    if current != version.to_string() {
        return Err(ReleaseError::invalid(format!(
            "Cargo.toml reads {current}, not {version}; run `just release::prepare {version}` first"
        ))
        .into());
    }

    let changed = changed_files()?;
    if changed.is_empty() {
        return Err(ReleaseError::invalid(format!(
            "nothing to commit; run `just release::prepare {version}` first"
        ))
        .into());
    }
    let allowed: BTreeSet<&str> = RELEASE_FILES.iter().copied().collect();
    let unexpected: Vec<&str> = changed
        .iter()
        .map(String::as_str)
        .filter(|f| !allowed.contains(f))
        .collect();
    if !unexpected.is_empty() {
        return Err(ReleaseError::invalid(format!(
            "changed files outside the release: {}",
            unexpected.join(", ")
        ))
        .into());
    }
    if !cmd_output("git", &["branch", "--list", &branch])?.is_empty() {
        return Err(ReleaseError::invalid(format!(
            "branch {branch} already exists; delete it or finish that release first"
        ))
        .into());
    }

    note(&format!("Committing on {branch}"));
    run_cmd("git", &["checkout", "-q", "-b", &branch], None)?;
    let mut add_args = vec!["add"];
    let changed_vec: Vec<&str> = changed.iter().map(String::as_str).collect();
    add_args.extend(changed_vec);
    run_cmd("git", &add_args, None)?;
    let commit_msg = format!("Release {tag}");
    run_cmd("git", &["commit", "-q", "-m", &commit_msg], None)?;
    run_cmd("git", &["show", "--stat", "--oneline", "HEAD"], None)?;

    print!("Push {branch} and open the pull request? [y/N] ");
    io::stdout()
        .flush()
        .map_err(|e| ReleaseError::invalid(format!("stdout flush failed: {e}")))?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|e| ReleaseError::invalid(format!("stdin read failed: {e}")))?;
    if !answer.trim().eq_ignore_ascii_case("y") {
        note(&format!("Not pushed. The commit is on {branch}"));
        return Ok(());
    }

    run_cmd("git", &["push", "-q", "-u", "origin", &branch], None)?;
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
}

fn cmd_publish(
    root: &Path,
    version_arg: Option<Version>,
    skip_api_delta: bool,
    dry_run: bool,
) -> ErResult<(), ReleaseError> {
    let pkg_manifest = manifest()?;
    let current = pkg_manifest.version;
    let version = match version_arg {
        Some(v) => v,
        None => parse_version(&current)?,
    };
    let version_str = version.to_string();
    let tag = format!("v{version}");
    let sha = cmd_output("git", &["rev-parse", "HEAD"])?;

    if current != version_str {
        return Err(ReleaseError::invalid(format!(
            "Cargo.toml reads {current}, not {version}; publish from the merged release commit"
        ))
        .into());
    }
    if !worktree_clean()? {
        return Err(ReleaseError::invalid("working tree is dirty").into());
    }
    run_cmd(
        "git",
        &["fetch", "-q", "origin", "master", "refs/tags/*:refs/tags/*"],
        None,
    )?;
    let ancestor = Command::new("git")
        .args(["merge-base", "--is-ancestor", &sha, "origin/master"])
        .status()
        .map_err(|e| ReleaseError::command_failed(format!("git merge-base: {e}")))?;
    if !ancestor.success() {
        return Err(ReleaseError::invalid("HEAD is not on origin/master").into());
    }
    let subject = cmd_output("git", &["log", "-1", "--format=%s"])?;
    if !is_release_subject(&subject, &tag) {
        return Err(ReleaseError::invalid(format!("HEAD is not the Release {tag} commit")).into());
    }

    let changelog_path = Path::new("CHANGELOG.md");
    let changelog = fs::read_to_string(changelog_path).er(|| ReleaseError::io(changelog_path))?;
    if !version.is_rc() && changelog_section(&changelog, &version_str).is_none() {
        return Err(ReleaseError::invalid(format!(
            "CHANGELOG.md has no [{version}] section; run `just release::prepare` first"
        ))
        .into());
    }

    let packages = published_packages()?;
    for package in &packages {
        if package.version != version_str {
            return Err(ReleaseError::invalid(format!(
                "{} reads {}, not {version}",
                package.name, package.version
            ))
            .into());
        }
    }

    let previous_stable = previous_release_baseline(&tagged_versions()?, version)?;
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
            .er(ReleaseError::semver)?;
        note("API compatibility passed");
    }

    note("Checking and packaging the published workspace packages");
    run_cmd(
        "cargo",
        &["check", "--locked", "--all-features", "-p", CRATE],
        None,
    )?;
    run_cmd("cargo", &["publish", "--dry-run", "--workspace"], None)?;

    if dry_run {
        note(&format!("Dry run: {tag} would be published from {sha}"));
        return Ok(());
    }

    let user_agent = format!("{CRATE} release script");
    for package in &packages {
        let url = format!("https://crates.io/api/v1/crates/{}/{version}", package.name);
        let published = util::http_get_optional(&url, &user_agent)
            .er(ReleaseError::util)?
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
            run_cmd("cargo", &["publish", "-p", &package.name], None)?;
        }
    }

    let remote_ref = format!("refs/tags/{tag}^{{}}");
    let existing = cmd_output("git", &["ls-remote", "--tags", "origin", &remote_ref])?;
    if let Some(remote_sha) = existing.split_whitespace().next() {
        if remote_sha != sha {
            return Err(ReleaseError::invalid(format!(
                "{tag} already exists at {remote_sha}, not at {sha}"
            ))
            .into());
        }
        note(&format!("{tag} already exists"));
    } else {
        if !cmd_output("git", &["tag", "--list", &tag])?.is_empty() {
            let local_target = cmd_output("git", &["rev-parse", &remote_ref])?;
            if local_target != sha {
                return Err(ReleaseError::invalid(format!(
                    "local {tag} exists at {local_target}, not at {sha}"
                ))
                .into());
            }
        } else {
            note(&format!("Tagging {tag}"));
            let msg = format!("Release {tag}");
            run_cmd("git", &["tag", "-a", &tag, "-m", &msg], None)?;
        }
        run_cmd("git", &["push", "-q", "origin", &tag], None)?;
    }

    let gh_view = Command::new("gh")
        .args(["release", "view", &tag])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| ReleaseError::command_failed(format!("gh release view: {e}")))?;
    if gh_view.success() {
        note(&format!("GitHub release {tag} already exists"));
    } else {
        note(&format!("Creating GitHub release {tag}"));
        let mut notes = release_notes(version)?;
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
        run_cmd("gh", &args, Some(&notes))?;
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
    use super::*;

    #[test]
    fn version_ordering_puts_rc_before_final() {
        let rc1: Version = "0.49.0-rc.1".parse().unwrap();
        let rc2: Version = "0.49.0-rc.2".parse().unwrap();
        let final_v: Version = "0.49.0".parse().unwrap();
        assert!(rc1 < rc2);
        assert!(rc2 < final_v);
    }

    #[test]
    fn set_lock_versions_updates_exact_packages_only() {
        let lock = "\
[[package]]
name = \"hdf5-pure\"
version = \"0.48.0\"

[[package]]
name = \"hdf5-pure-core\"
version = \"0.48.0\"
";
        let updated = set_lock_versions(lock, "0.49.0", &["hdf5-pure".to_owned()])
            .unwrap_or_else(|e| panic!("{}", e.er_report()));
        assert!(updated.contains("name = \"hdf5-pure\"\nversion = \"0.49.0\""));
        assert!(updated.contains("name = \"hdf5-pure-core\"\nversion = \"0.48.0\""));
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
    fn promote_changelog_inserts_dated_section_and_links() {
        let changelog = "## [Unreleased]\n\n### Fixed\n\n- Fix.\n\n[Unreleased]: https://example.com/compare/v0.48.0...HEAD\n";
        let out = promote_changelog(
            changelog,
            "0.49.0".parse().unwrap(),
            "0.48.0".parse().unwrap(),
            Some("Summary."),
            "https://example.com",
            "2026-12-30",
        )
        .unwrap_or_else(|e| panic!("{}", e.er_report()));
        assert!(
            out.contains("## [Unreleased]\n\n## [0.49.0] - 2026-12-30\n\nSummary.\n\n### Fixed")
        );
        assert!(out.contains("[Unreleased]: https://example.com/compare/v0.49.0...HEAD\n[0.49.0]: https://example.com/compare/v0.48.0...v0.49.0\n"));
    }
}
