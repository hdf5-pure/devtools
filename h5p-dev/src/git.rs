//! The only module that runs `git`. Each operation is a function with a precise meaning, so no
//! caller composes command-line arguments. Callers map the error text into their own error type.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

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
pub fn toplevel() -> Option<PathBuf> {
    let top = here().line(&["rev-parse", "--show-toplevel"]).ok()?;
    (!top.is_empty()).then(|| PathBuf::from(top))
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

    fn capture(&self, args: &[&str]) -> Result<Output, String> {
        self.command(args)
            .output()
            .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))
    }

    /// Standard output, untrimmed. A failure carries standard error.
    fn stdout(&self, args: &[&str]) -> Result<String, String> {
        let output = self.capture(args)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(if stderr.is_empty() {
                format!("git {} exited {}", args.join(" "), output.status)
            } else {
                stderr
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Standard output without surrounding whitespace.
    fn line(&self, args: &[&str]) -> Result<String, String> {
        Ok(self.stdout(args)?.trim().to_owned())
    }

    /// Whether the command succeeds, discarding its output.
    fn success(&self, args: &[&str]) -> Result<bool, String> {
        self.command(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))
    }

    /// Run with the terminal's output and fail on a non-zero exit.
    fn run(&self, args: &[&str]) -> Result<(), String> {
        let status = self
            .command(args)
            .status()
            .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("git {} exited {status}", args.join(" ")))
        }
    }

    /// `git diff` with options that make its output independent of user configuration.
    fn diff(&self, args: &[&str]) -> Result<String, String> {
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
    pub fn is_commit(&self, rev: &str) -> Result<bool, String> {
        self.success(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ])
    }

    /// The full hash of `HEAD`.
    pub fn head(&self) -> Result<String, String> {
        self.line(&["rev-parse", "HEAD"])
    }

    /// The name of the checked-out branch, or `HEAD` when detached.
    pub fn current_branch(&self) -> Result<String, String> {
        self.line(&["rev-parse", "--abbrev-ref", "HEAD"])
    }

    /// The common ancestor of `rev` and `HEAD`.
    pub fn merge_base_with_head(&self, rev: &str) -> Result<String, String> {
        self.line(&["merge-base", rev, "HEAD"])
    }

    /// Whether `ancestor` is reachable from `descendant`.
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool, String> {
        self.success(&["merge-base", "--is-ancestor", ancestor, descendant])
    }

    /// The abbreviated hash and subject of `rev`, separated by a space.
    pub fn hash_and_subject(&self, rev: &str) -> Result<String, String> {
        self.line(&["log", "-1", "--format=%h %s", rev])
    }

    /// The subject of `HEAD`.
    pub fn head_subject(&self) -> Result<String, String> {
        self.line(&["log", "-1", "--format=%s"])
    }

    /// The non-merge commits in `range`, newest first.
    pub fn commit_messages(&self, range: &str) -> Result<Vec<CommitMessage>, String> {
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
    pub fn file_at(&self, rev: &str, path: &str) -> Result<String, String> {
        self.line(&["show", &format!("{rev}:{path}")])
    }

    // Working tree

    /// Tracked and untracked files that `.gitignore` does not exclude.
    pub fn working_files(&self) -> Result<Vec<String>, String> {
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
    pub fn untracked_files(&self) -> Result<Vec<String>, String> {
        let listed = self.stdout(&["ls-files", "--others", "--exclude-standard", "-z"])?;
        Ok(Self::nul_separated(&listed))
    }

    /// Whether no tracked file differs from `HEAD`.
    pub fn is_clean(&self) -> Result<bool, String> {
        Ok(self.modified_files()?.is_empty())
    }

    /// Tracked files that differ from `HEAD`, staged or not.
    pub fn modified_files(&self) -> Result<Vec<String>, String> {
        let status = self.stdout(&["status", "--porcelain", "-z", "--untracked-files=no"])?;
        Ok(Self::nul_separated(&status)
            .into_iter()
            .filter(|entry| entry.len() > 3)
            .map(|entry| entry[3..].to_owned())
            .collect())
    }

    /// Print the short status to the terminal.
    pub fn print_status(&self) -> Result<(), String> {
        self.run(&["status", "--short"])
    }

    // Diffs

    /// The changes in `base...HEAD`.
    pub fn diff_from_base(&self, base: &str) -> Result<String, String> {
        self.diff(&[&format!("{base}...HEAD")])
    }

    /// The changes to `path` in `base...HEAD`.
    pub fn path_diff_from_base(&self, base: &str, path: &str) -> Result<String, String> {
        self.diff(&[&format!("{base}...HEAD"), "--", path])
    }

    /// The added, modified and renamed lines between `rev` and the working tree, without context.
    pub fn added_lines_since(&self, rev: &str) -> Result<String, String> {
        self.diff(&["-U0", "--diff-filter=AMR", rev])
    }

    // Branches and tags

    /// Whether the local branch `name` exists.
    pub fn branch_exists(&self, name: &str) -> Result<bool, String> {
        Ok(!self.line(&["branch", "--list", name])?.is_empty())
    }

    /// Whether the local tag `name` exists.
    pub fn tag_exists(&self, name: &str) -> Result<bool, String> {
        Ok(!self.line(&["tag", "--list", name])?.is_empty())
    }

    /// The local tags that match the glob `pattern`.
    pub fn tags_matching(&self, pattern: &str) -> Result<Vec<String>, String> {
        Ok(self
            .line(&["tag", "--list", pattern])?
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect())
    }

    /// The commit the local tag `name` points at, looking through an annotated tag.
    pub fn local_tag_target(&self, name: &str) -> Result<String, String> {
        self.line(&["rev-parse", &format!("refs/tags/{name}^{{}}")])
    }

    /// The commit the tag `name` points at on `origin`, if it exists there.
    pub fn remote_tag_target(&self, name: &str) -> Result<Option<String>, String> {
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
    pub fn fetch_tags(&self) -> Result<(), String> {
        self.run(&["fetch", "-q", "--tags"])
    }

    /// Fetch `master` and the tags of `origin`.
    pub fn fetch_master_and_tags(&self) -> Result<(), String> {
        self.run(&["fetch", "-q", "origin", "master", "refs/tags/*:refs/tags/*"])
    }

    /// Create `name` at `HEAD` and switch to it.
    pub fn create_branch(&self, name: &str) -> Result<(), String> {
        self.run(&["checkout", "-q", "-b", name])
    }

    /// Stage `paths`.
    pub fn stage(&self, paths: &[&str]) -> Result<(), String> {
        let mut args = vec!["add", "--"];
        args.extend(paths);
        self.run(&args)
    }

    /// Commit the staged changes.
    pub fn commit(&self, message: &str) -> Result<(), String> {
        self.run(&["commit", "-q", "-m", message])
    }

    /// Print the files `HEAD` changed to the terminal.
    pub fn print_head_summary(&self) -> Result<(), String> {
        self.run(&["show", "--stat", "--oneline", "HEAD"])
    }

    /// Push `branch` to `origin` and track it.
    pub fn push_new_branch(&self, branch: &str) -> Result<(), String> {
        self.run(&["push", "-q", "-u", "origin", branch])
    }

    /// Create the annotated tag `name` at `HEAD`.
    pub fn create_annotated_tag(&self, name: &str, message: &str) -> Result<(), String> {
        self.run(&["tag", "-a", name, "-m", message])
    }

    /// Push the tag `name` to `origin`.
    pub fn push_tag(&self, name: &str) -> Result<(), String> {
        self.run(&["push", "-q", "origin", name])
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn raw(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        raw(dir.path(), &["init", "-q", "-b", "master"]);
        fs::write(dir.path().join("a.txt"), "one\n").expect("write");
        raw(dir.path(), &["add", "a.txt"]);
        raw(dir.path(), &["commit", "-q", "-m", "first\n\nbody"]);
        raw(dir.path(), &["tag", "v1.0.0"]);
        dir
    }

    #[test]
    fn reads_revisions_tags_and_messages() {
        let dir = repo();
        let git = at(dir.path());
        assert!(git.is_commit("HEAD").unwrap());
        assert!(!git.is_commit("nope").unwrap());
        assert_eq!(git.current_branch().unwrap(), "master");
        assert_eq!(git.head_subject().unwrap(), "first");
        assert_eq!(git.tags_matching("v*").unwrap(), ["v1.0.0"]);
        assert!(git.tag_exists("v1.0.0").unwrap());
        assert!(!git.branch_exists("other").unwrap());
        assert_eq!(git.local_tag_target("v1.0.0").unwrap(), git.head().unwrap());
        let commits = git.commit_messages("HEAD").unwrap();
        assert_eq!(commits.len(), 1);
        assert!(commits[0].message.starts_with("first\n\nbody"));
        assert_eq!(git.file_at("HEAD", "a.txt").unwrap(), "one");
    }

    #[test]
    fn reports_the_working_tree() {
        let dir = repo();
        let git = at(dir.path());
        assert!(git.is_clean().unwrap());
        fs::write(dir.path().join("a.txt"), "two\n").expect("write");
        fs::write(dir.path().join("new.txt"), "x\n").expect("write");
        assert_eq!(git.modified_files().unwrap(), ["a.txt"]);
        assert!(!git.is_clean().unwrap());
        assert_eq!(git.untracked_files().unwrap(), ["new.txt"]);
        let mut files = git.working_files().unwrap();
        files.sort();
        assert_eq!(files, ["a.txt", "new.txt"]);
        assert!(git.added_lines_since("HEAD").unwrap().contains("+two"));
    }

    #[test]
    fn creates_branches_and_commits() {
        let dir = repo();
        let git = at(dir.path());
        git.create_branch("topic").unwrap();
        assert_eq!(git.current_branch().unwrap(), "topic");
        fs::write(dir.path().join("b.txt"), "b\n").expect("write");
        git.stage(&["b.txt"]).unwrap();
        raw(dir.path(), &["commit", "-q", "-m", "second"]);
        assert!(git.is_ancestor("v1.0.0", "topic").unwrap());
        assert!(!git.is_ancestor("topic", "v1.0.0").unwrap());
        assert_eq!(
            git.merge_base_with_head("v1.0.0").unwrap(),
            git.local_tag_target("v1.0.0").unwrap()
        );
        assert!(git.diff_from_base("v1.0.0").unwrap().contains("+b"));
        assert!(
            git.path_diff_from_base("v1.0.0", "a.txt")
                .unwrap()
                .is_empty()
        );
    }
}
