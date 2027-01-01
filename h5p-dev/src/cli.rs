use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "h5p-dev", about = "Developer and CI tooling for hdf5-pure")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install and inspect prebuilt libhdf5 releases under tmp/hdf5.
    Hdf5 {
        #[command(subcommand)]
        command: Hdf5Command,
    },
    /// Lint prose in docs, comments, scripts, and commit messages with Vale.
    Prose {
        #[command(subcommand)]
        command: ProseCommand,
    },
    /// Check the semver delta and compile public re-exports for API-guaranteed crates.
    Semver(SemverArgs),
    /// Run mutation tests with the pinned cargo-mutants under a memory limit.
    Mutants(MutantsArgs),
    /// Prepare, check, and publish hdf5-pure releases.
    Release {
        #[command(subcommand)]
        command: ReleaseCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum Hdf5Command {
    /// Download and extract a prebuilt libhdf5 release under tmp/hdf5.
    Install {
        /// Release series such as 1.14, or its exact release version.
        version: String,
    },
    /// Print shell exports for an installed libhdf5 release.
    Env {
        /// Release series such as 1.14, or its exact release version.
        version: String,
    },
    /// Print the Cargo crosscheck feature for a release series.
    Feature {
        /// Release series such as 1.14, or its exact release version.
        version: String,
    },
    /// Print every release from scripts/hdf5-releases.toml, oldest first.
    List {
        /// Format the release list as a JSON array.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProseCommand {
    /// Download the style and grammars pinned in .vale.ini.
    Sync,
    /// Run the test cases of the rules in .vale/styles/Hdf5Pure.
    Test,
    /// Lint tracked Markdown files (whole backlog).
    Docs,
    /// Lint comments in Rust sources (whole backlog).
    Source,
    /// Lint comments in justfiles, TOML files, and workflows (whole backlog).
    Scripts,
    /// Lint commit messages in RANGE.
    Commits {
        /// Git revision range to check.
        #[arg(default_value = "origin/master..HEAD")]
        range: String,
    },
    /// Lint lines added since BASE and commits in BASE..HEAD (CI gate).
    Added {
        /// Base git ref to diff against.
        #[arg(default_value = "origin/master")]
        base: String,
    },
    /// Lint docs, source, scripts, and commits (whole backlog).
    All,
}

#[derive(Debug, Args)]
pub struct MutantsArgs {
    /// Kill the largest process of the run when its process tree exceeds this resident memory
    /// (for example 8G or 512M), or `off` for no limit. Polled, so a fast spike can overshoot.
    #[arg(
        long,
        global = true,
        env = "H5P_MUTANTS_MEMORY_MAX",
        default_value = "8G"
    )]
    pub memory_max: String,
    #[command(subcommand)]
    pub command: MutantsCommand,
}

#[derive(Debug, Subcommand)]
pub enum MutantsCommand {
    /// Mutate the lines changed in BASE...HEAD (CI gate).
    Diff {
        /// Git revision the change diffs against.
        #[arg(default_value = "origin/master")]
        base: String,
        /// Further arguments for cargo-mutants, after `--`.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Mutate `hdf5-pure-space`.
    Space {
        /// Further arguments for cargo-mutants, after `--`.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Mutate the core edit state-machine modules of `hdf5-pure-engine`.
    EditCore {
        /// Further arguments for cargo-mutants, after `--`.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Run cargo-mutants with exactly the given arguments.
    Run {
        /// Arguments for cargo-mutants.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, ValueEnum)]
pub enum SemverReleaseType {
    Major,
    Minor,
    Patch,
}

impl SemverReleaseType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Major => "major",
            Self::Minor => "minor",
            Self::Patch => "patch",
        }
    }
}

#[derive(Debug, Args)]
pub struct SemverArgs {
    /// Check only this package.
    #[arg(long)]
    pub package: Option<String>,
    /// Check only this API profile.
    #[arg(long)]
    pub profile: Option<String>,
    /// Allowed release type passed to `cargo semver-checks`.
    #[arg(long, value_enum)]
    pub release_type: SemverReleaseType,
}

#[derive(Debug, Subcommand)]
pub enum ReleaseCommand {
    /// Set the version and the changelog in the working tree, and package.
    Prepare {
        /// Version to prepare (`X.Y.Z` or `X.Y.Z-rc.N`).
        version: String,
        /// Paragraph to open the changelog section.
        #[arg(long)]
        summary: Option<String>,
        /// File containing the paragraph to open the changelog section.
        #[arg(long)]
        summary_file: Option<PathBuf>,
        /// Prepare without running the public-API delta report.
        #[arg(long)]
        skip_api_delta: bool,
    },
    /// Print the release type this pull request's changelog calls for.
    ReleaseType {
        /// Git ref the pull request diffs against.
        #[arg(long)]
        base: String,
        /// Print in the word `cargo semver-checks --release-type` takes.
        #[arg(long)]
        for_semver_checks: bool,
    },
    /// Check the API delta against the changelog's bump.
    CheckApi {
        /// Git ref the change diffs against.
        #[arg(long)]
        base: String,
        /// Check only this package.
        #[arg(long)]
        package: Option<String>,
        /// Check only this API profile.
        #[arg(long)]
        profile: Option<String>,
    },
    /// Commit the prepared release on its branch, then push it and open the PR.
    Pr {
        /// Prepared version (`X.Y.Z` or `X.Y.Z-rc.N`).
        version: String,
    },
    /// Publish from master: crates.io, the tag, and the GitHub release.
    Publish {
        /// Version to publish (defaults to Cargo.toml's workspace version).
        version: Option<String>,
        /// Publish without running the public-API delta gate.
        #[arg(long)]
        skip_api_delta: bool,
        /// Stop before the first public step.
        #[arg(long)]
        dry_run: bool,
    },
}
