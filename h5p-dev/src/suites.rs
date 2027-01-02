//! The mutation test suites of a repository, read from `.config/mutants-suites.toml`, so that
//! changing what a suite covers needs no `h5p-dev` release.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use er::{Er, ErContextExt as _, ErResult, er_all};
use serde::Deserialize;

use crate::cargo_args::Selected;

pub const CONFIG_PATH: &str = ".config/mutants-suites.toml";

/// What one `cargo-mutants` run covers.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Suite {
    /// Packages to mutate, passed as `-p`.
    pub packages: Vec<String>,
    /// Pass `--all-features`.
    pub all_features: bool,
    /// Features to enable, passed as `--features`.
    pub features: Vec<String>,
    /// Source files or globs to mutate, relative to the repository root, passed as `-f`.
    pub files: Vec<String>,
    /// Arguments for the test command of each mutant, passed as `--cargo-test-arg`.
    pub cargo_test_args: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Suites {
    /// The suite `h5p-dev mutants diff` narrows to the changed lines.
    #[serde(default)]
    pub diff: Suite,
    /// The suites `h5p-dev mutants suite <name>` runs.
    #[serde(default)]
    pub suites: BTreeMap<String, Suite>,
}

#[derive(Er)]
pub struct LoadSuitesError {
    pub path: PathBuf,
}

#[derive(Er)]
pub struct UnknownSuiteError {
    pub name: String,
    pub available: Vec<String>,
}

impl Suites {
    pub fn load(root: &Path) -> ErResult<Self, LoadSuitesError> {
        let path = root.join(CONFIG_PATH);
        let text = fs::read_to_string(&path).er(&path)?;
        toml::from_str(&text).er(&path)
    }

    pub fn suite(&self, name: &str) -> ErResult<&Suite, UnknownSuiteError> {
        self.suites
            .get(name)
            .er(|_| (name, self.suites.keys().cloned().collect::<Vec<_>>()))
    }
}

#[derive(Er)]
pub struct SuiteFilesError {
    pub path: PathBuf,
}

impl Suite {
    /// The `cargo-mutants` arguments of this suite. Each default yields to an argument of the
    /// same kind in `selected`, and `-p` also replaces the files, which belong to the packages.
    pub fn arguments(
        &self,
        root: &Path,
        selected: Selected,
    ) -> ErResult<Vec<String>, SuiteFilesError> {
        let files = self.files.iter().map(|pattern| check_file(root, pattern));
        er_all!(root.join(CONFIG_PATH), files)?;

        let mut arguments = Vec::new();
        if !selected.packages {
            for package in &self.packages {
                arguments.extend(["-p".to_owned(), package.clone()]);
            }
            if !selected.files {
                for file in &self.files {
                    arguments.extend(["-f".to_owned(), file.clone()]);
                }
            }
        }
        if !selected.features {
            if self.all_features {
                arguments.push("--all-features".to_owned());
            }
            if !self.features.is_empty() {
                arguments.extend(["--features".to_owned(), self.features.join(",")]);
            }
        }

        for arg in &self.cargo_test_args {
            arguments.push(format!("--cargo-test-arg={arg}"));
        }

        Ok(arguments)
    }
}

#[derive(Er)]
pub struct SuitePatternError {
    pub pattern: String,
    pub msg: &'static str,
}

/// Fail on an entry of `files` that matches nothing, as after a rename.
fn check_file(root: &Path, pattern: &str) -> ErResult<(), SuitePatternError> {
    let full = root.join(pattern);
    let mut matches = glob::glob(&full.to_string_lossy()).er((pattern, "invalid glob"))?;
    matches
        .next()
        .er((pattern, "no matching files"))?
        .er((pattern, "read matching path"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use er::{ErTest, er_assert_err};

    use super::*;

    const SAMPLE: &str = r#"
[diff]
packages = ["a", "b"]
all_features = true
files = ["src/**/*.rs"]

[suites.core]
packages = ["a"]
features = ["x", "y"]
files = ["src/lib.rs"]
cargo_test_args = ["--lib", "core::"]
"#;

    #[derive(Er)]
    pub struct RootError;

    fn root() -> ErResult<tempfile::TempDir, RootError> {
        let dir = tempfile::tempdir().er(())?;
        fs::create_dir_all(dir.path().join("src/nested")).er(())?;
        fs::write(dir.path().join("src/lib.rs"), "").er(())?;
        fs::write(dir.path().join("src/nested/mod.rs"), "").er(())?;

        Ok(dir)
    }

    fn none() -> Selected {
        Selected::in_args(&[])
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_suite_becomes_cargo_mutants_arguments() -> ErTest {
        let suites: Suites = toml::from_str(SAMPLE)?;
        let dir = root()?;

        assert_eq!(
            suites.diff.arguments(dir.path(), none())?,
            strings(&["-p", "a", "-p", "b", "-f", "src/**/*.rs", "--all-features"])
        );
        assert_eq!(
            suites.suite("core")?.arguments(dir.path(), none())?,
            strings(&[
                "-p",
                "a",
                "-f",
                "src/lib.rs",
                "--features",
                "x,y",
                "--cargo-test-arg=--lib",
                "--cargo-test-arg=core::",
            ])
        );

        Ok(())
    }

    #[test]
    fn user_selections_replace_the_defaults_of_their_kind() -> ErTest {
        let suites: Suites = toml::from_str(SAMPLE)?;
        let dir = root()?;
        let select = |args: &[&str]| Selected::in_args(&strings(args));

        assert_eq!(
            suites.diff.arguments(dir.path(), select(&["-p", "z"]))?,
            strings(&["--all-features"])
        );
        assert_eq!(
            suites
                .diff
                .arguments(dir.path(), select(&["--features", "f"]))?,
            strings(&["-p", "a", "-p", "b", "-f", "src/**/*.rs"])
        );
        assert_eq!(
            suites
                .diff
                .arguments(dir.path(), select(&["-f", "src/lib.rs"]))?,
            strings(&["-p", "a", "-p", "b", "--all-features"])
        );

        Ok(())
    }

    #[test]
    fn unknown_keys_suites_and_unmatched_files_are_errors() -> ErTest {
        assert!(toml::from_str::<Suites>("[suites.a]\npackage = [\"x\"]").is_err());
        assert!(toml::from_str::<Suites>("extra = 1").is_err());

        let suites: Suites = toml::from_str(SAMPLE)?;
        let error = er_assert_err!(suites.suite("nope"));
        assert_eq!(error.top.available, ["core"]);

        let dir = root()?;
        let missing = Suite {
            files: strings(&["src/gone.rs", "src/missing.rs"]),
            ..Suite::default()
        };

        let error = er_assert_err!(missing.arguments(dir.path(), none()));
        assert_eq!(error.er_find_all::<SuitePatternError>().count(), 2);

        Ok(())
    }
}
