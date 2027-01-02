//! The only module that runs `git`. Each operation is a function with a precise meaning, so no
//! caller composes command-line arguments.

use std::path::{Path, PathBuf};
use std::process::Command;

use er::{Er, ErContextExt as _, ErResult, er_bail};

use crate::util;

const REPRODUCIBLE_DIFF: &[&str] = &[
    "-c",
    "core.attributesFile=",
    "-c",
    "core.quotePath=false",
    "diff",
    "--diff-algorithm=myers",
    "--indent-heuristic",
    "--inter-hunk-context=0",
    "--find-renames",
    "-l0",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

#[derive(Er)]
pub struct GitError {
    pub args: Vec<String>,
}

/// `git` run in a directory, or in the current one.
#[derive(Clone, Copy, Debug)]
pub struct Git<'a> {
    dir: Option<&'a Path>,
}

/// Run `git` in the current directory.
pub fn here() -> Git<'static> {
    Git { dir: None }
}

/// Run `git` in `dir`.
pub fn at(dir: &Path) -> Git<'_> {
    Git { dir: Some(dir) }
}

/// The top-level directory of the repository around the current directory.
pub fn toplevel() -> ErResult<PathBuf, GitError> {
    let args = ["rev-parse", "--show-toplevel"];
    let top = here().line(&args)?;
    if top.is_empty() {
        er_bail!(util::owned_args(&args), "git printed no path");
    }

    Ok(PathBuf::from(top))
}

/// A commit's abbreviated hash and full message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitMessage {
    pub hash: String,
    pub message: String,
}

impl Git<'_> {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command.args(args);
        if let Some(dir) = self.dir {
            command.current_dir(dir);
        }
        command
    }

    /// Standard output, untrimmed. A failure carries standard error.
    fn stdout(&self, args: &[&str]) -> ErResult<String, GitError> {
        let output = self.command(args).output().er(|_| util::owned_args(args))?;
        util::check_output(&output).er(|_| util::owned_args(args))?;

        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Standard output without surrounding whitespace.
    fn line(&self, args: &[&str]) -> ErResult<String, GitError> {
        Ok(self.stdout(args)?.trim().to_owned())
    }

    /// Exit 1 is git saying no.
    fn query(&self, args: &[&str]) -> ErResult<bool, GitError> {
        let output = self.command(args).output().er(|_| util::owned_args(args))?;
        if output.status.code() == Some(1) {
            return Ok(false);
        }

        util::check_output(&output).er(|_| util::owned_args(args))?;

        Ok(true)
    }

    /// Run with the terminal's output and fail on a non-zero exit.
    fn run(&self, args: &[&str]) -> ErResult<(), GitError> {
        let status = self.command(args).status().er(|_| util::owned_args(args))?;
        util::check_status(status).er(|_| util::owned_args(args))
    }

    /// `git diff` with options that make its output independent of user configuration.
    fn diff(&self, args: &[&str]) -> ErResult<String, GitError> {
        let mut full = REPRODUCIBLE_DIFF.to_vec();
        full.extend(args);
        self.stdout(&full)
    }

    fn nul_separated(output: &str) -> Vec<String> {
        output
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    }

    // Revisions

    /// Whether `rev` names a commit.
    pub fn is_commit(&self, rev: &str) -> ErResult<bool, GitError> {
        self.query(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ])
    }

    /// The full hash of `HEAD`.
    pub fn head(&self) -> ErResult<String, GitError> {
        self.line(&["rev-parse", "HEAD"])
    }

    /// The name of the checked-out branch, or `HEAD` when detached.
    pub fn current_branch(&self) -> ErResult<String, GitError> {
        self.line(&["rev-parse", "--abbrev-ref", "HEAD"])
    }

    /// The common ancestor of `rev` and `HEAD`.
    pub fn merge_base_with_head(&self, rev: &str) -> ErResult<String, GitError> {
        self.line(&["merge-base", rev, "HEAD"])
    }

    /// Whether `ancestor` is reachable from `descendant`.
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> ErResult<bool, GitError> {
        self.query(&["merge-base", "--is-ancestor", ancestor, descendant])
    }

    /// The abbreviated hash and subject of `rev`, separated by a space.
    pub fn hash_and_subject(&self, rev: &str) -> ErResult<String, GitError> {
        self.line(&["log", "-1", "--format=%h %s", rev])
    }

    /// The subject of `HEAD`.
    pub fn head_subject(&self) -> ErResult<String, GitError> {
        self.line(&["log", "-1", "--format=%s"])
    }

    /// The non-merge commits in `range`, newest first.
    pub fn commit_messages(&self, range: &str) -> ErResult<Vec<CommitMessage>, GitError> {
        let output = self.stdout(&["log", "--no-merges", "--format=%h%x09%B%x00", range])?;
        let mut commits = Vec::new();
        for record in output.split('\0') {
            let trimmed = record.trim_start_matches('\n');
            if let Some((hash, message)) = trimmed.split_once('\t') {
                commits.push(CommitMessage {
                    hash: hash.to_owned(),
                    message: message.to_owned(),
                });
            }
        }

        Ok(commits)
    }

    /// The contents of `path` at `rev`.
    pub fn file_at(&self, rev: &str, path: &str) -> ErResult<String, GitError> {
        self.line(&["show", &format!("{rev}:{path}")])
    }

    // Working tree

    /// Tracked and untracked files that `.gitignore` does not exclude.
    pub fn working_files(&self) -> ErResult<Vec<String>, GitError> {
        let listed = self.stdout(&[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])?;
        Ok(Self::nul_separated(&listed))
    }

    /// Untracked files that `.gitignore` does not exclude.
    pub fn untracked_files(&self) -> ErResult<Vec<String>, GitError> {
        let listed = self.stdout(&["ls-files", "--others", "--exclude-standard", "-z"])?;
        Ok(Self::nul_separated(&listed))
    }

    /// Whether no tracked file differs from `HEAD`.
    pub fn is_clean(&self) -> ErResult<bool, GitError> {
        Ok(self.modified_files()?.is_empty())
    }

    /// Tracked files that differ from `HEAD`, staged or not.
    pub fn modified_files(&self) -> ErResult<Vec<String>, GitError> {
        let status = self.stdout(&["status", "--porcelain", "-z", "--untracked-files=no"])?;
        Ok(Self::nul_separated(&status)
            .into_iter()
            .filter(|entry| entry.len() > 3)
            .map(|entry| entry[3..].to_owned())
            .collect())
    }

    /// Print the short status to the terminal.
    pub fn print_status(&self) -> ErResult<(), GitError> {
        self.run(&["status", "--short"])
    }

    // Diffs

    /// The changes in `base...HEAD`.
    pub fn diff_from_base(&self, base: &str) -> ErResult<String, GitError> {
        self.diff(&[&format!("{base}...HEAD")])
    }

    /// The changes to `path` in `base...HEAD`.
    pub fn path_diff_from_base(&self, base: &str, path: &str) -> ErResult<String, GitError> {
        self.diff(&[&format!("{base}...HEAD"), "--", path])
    }

    /// The added, modified and renamed lines between `rev` and the working tree, without context.
    pub fn added_lines_since(&self, rev: &str) -> ErResult<String, GitError> {
        self.diff(&["-U0", "--diff-filter=AMR", rev])
    }

    // Branches and tags

    /// Whether the local branch `name` exists.
    pub fn branch_exists(&self, name: &str) -> ErResult<bool, GitError> {
        Ok(!self.line(&["branch", "--list", name])?.is_empty())
    }

    /// Whether the local tag `name` exists.
    pub fn tag_exists(&self, name: &str) -> ErResult<bool, GitError> {
        Ok(!self.line(&["tag", "--list", name])?.is_empty())
    }

    /// The local tags that match the glob `pattern`.
    pub fn tags_matching(&self, pattern: &str) -> ErResult<Vec<String>, GitError> {
        Ok(self
            .line(&["tag", "--list", pattern])?
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect())
    }

    /// The commit the local tag `name` points at, looking through an annotated tag.
    pub fn local_tag_target(&self, name: &str) -> ErResult<String, GitError> {
        self.line(&["rev-parse", &format!("refs/tags/{name}^{{}}")])
    }

    /// The commit the tag `name` points at on `origin`, if it exists there.
    pub fn remote_tag_target(&self, name: &str) -> ErResult<Option<String>, GitError> {
        let listed = self.line(&[
            "ls-remote",
            "--tags",
            "origin",
            &format!("refs/tags/{name}^{{}}"),
        ])?;
        Ok(listed.split_whitespace().next().map(ToOwned::to_owned))
    }

    // Changes

    /// Fetch the tags of `origin`.
    pub fn fetch_tags(&self) -> ErResult<(), GitError> {
        self.run(&["fetch", "-q", "--tags"])
    }

    /// Fetch `master` and the tags of `origin`.
    pub fn fetch_master_and_tags(&self) -> ErResult<(), GitError> {
        self.run(&["fetch", "-q", "origin", "master", "refs/tags/*:refs/tags/*"])
    }

    /// Create `name` at `HEAD` and switch to it.
    pub fn create_branch(&self, name: &str) -> ErResult<(), GitError> {
        self.run(&["checkout", "-q", "-b", name])
    }

    /// Stage `paths`.
    pub fn stage(&self, paths: &[&str]) -> ErResult<(), GitError> {
        let mut args = vec!["add", "--"];
        args.extend(paths);
        self.run(&args)
    }

    /// Commit the staged changes.
    pub fn commit(&self, message: &str) -> ErResult<(), GitError> {
        self.run(&["commit", "-q", "-m", message])
    }

    /// Print the files `HEAD` changed to the terminal.
    pub fn print_head_summary(&self) -> ErResult<(), GitError> {
        self.run(&["show", "--stat", "--oneline", "HEAD"])
    }

    /// Push `branch` to `origin` and track it.
    pub fn push_new_branch(&self, branch: &str) -> ErResult<(), GitError> {
        self.run(&["push", "-q", "-u", "origin", branch])
    }

    /// Create the annotated tag `name` at `HEAD`.
    pub fn create_annotated_tag(&self, name: &str, message: &str) -> ErResult<(), GitError> {
        self.run(&["tag", "-a", name, "-m", message])
    }

    /// Push the tag `name` to `origin`.
    pub fn push_tag(&self, name: &str) -> ErResult<(), GitError> {
        self.run(&["push", "-q", "origin", name])
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use er::ErTest;

    use super::*;

    fn raw(dir: &Path, args: &[&str]) -> ErResult<(), GitError> {
        let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@example.com"];
        full.extend(args);
        at(dir).run(&full)
    }

    #[derive(Er)]
    struct RepoError;

    fn repo() -> ErResult<tempfile::TempDir, RepoError> {
        let dir = tempfile::tempdir().er(())?;
        raw(dir.path(), &["init", "-q", "-b", "master"]).er(())?;

        fs::write(dir.path().join("a.txt"), "one\n").er(())?;
        raw(dir.path(), &["add", "a.txt"]).er(())?;
        raw(dir.path(), &["commit", "-q", "-m", "first\n\nbody"]).er(())?;
        raw(dir.path(), &["tag", "v1.0.0"]).er(())?;

        Ok(dir)
    }

    #[test]
    fn reads_revisions_tags_and_messages() -> ErTest {
        let dir = repo()?;
        let git = at(dir.path());

        assert!(git.is_commit("HEAD")?);
        assert!(!git.is_commit("nope")?);
        assert_eq!(git.current_branch()?, "master");
        assert_eq!(git.head_subject()?, "first");
        assert_eq!(git.tags_matching("v*")?, ["v1.0.0"]);
        assert!(git.tag_exists("v1.0.0")?);
        assert!(!git.branch_exists("other")?);
        assert_eq!(git.local_tag_target("v1.0.0")?, git.head()?);
        let commits = git.commit_messages("HEAD")?;
        assert_eq!(commits.len(), 1);
        assert!(commits[0].message.starts_with("first\n\nbody"));
        assert_eq!(git.file_at("HEAD", "a.txt")?, "one");

        Ok(())
    }

    #[test]
    fn reports_the_working_tree() -> ErTest {
        let dir = repo()?;
        let git = at(dir.path());
        assert!(git.is_clean()?);

        fs::write(dir.path().join("a.txt"), "two\n")?;
        fs::write(dir.path().join("new.txt"), "x\n")?;
        assert_eq!(git.modified_files()?, ["a.txt"]);
        assert!(!git.is_clean()?);
        assert_eq!(git.untracked_files()?, ["new.txt"]);
        let mut files = git.working_files()?;
        files.sort();
        assert_eq!(files, ["a.txt", "new.txt"]);
        assert!(git.added_lines_since("HEAD")?.contains("+two"));

        Ok(())
    }

    #[test]
    fn creates_branches_and_commits() -> ErTest {
        let dir = repo()?;
        let git = at(dir.path());
        git.create_branch("topic")?;
        assert_eq!(git.current_branch()?, "topic");

        fs::write(dir.path().join("b.txt"), "b\n")?;
        git.stage(&["b.txt"])?;
        raw(dir.path(), &["commit", "-q", "-m", "second"])?;

        assert!(git.is_ancestor("v1.0.0", "topic")?);
        assert!(!git.is_ancestor("topic", "v1.0.0")?);
        assert_eq!(
            git.merge_base_with_head("v1.0.0")?,
            git.local_tag_target("v1.0.0")?
        );
        assert!(git.diff_from_base("v1.0.0")?.contains("+b"));
        assert!(git.path_diff_from_base("v1.0.0", "a.txt")?.is_empty());

        Ok(())
    }
}
