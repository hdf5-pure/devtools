//! The mutation test suites of a repository, read from `.config/mutants-suites.toml`, so that
//! changing what a suite covers needs no `h5p-dev` release.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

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

impl Suites {
    pub fn load(root: &Path) -> Result<Self, String> {
        let path = root.join(CONFIG_PATH);
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        toml::from_str(&text).map_err(|e| format!("invalid {CONFIG_PATH}: {e}"))
    }

    pub fn suite(&self, name: &str) -> Result<&Suite, String> {
        self.suites.get(name).ok_or_else(|| {
            let known: Vec<&str> = self.suites.keys().map(String::as_str).collect();
            format!(
                "no suite '{name}' in {CONFIG_PATH} (available: {})",
                known.join(", ")
            )
        })
    }
}

impl Suite {
    /// The `cargo-mutants` arguments of this suite. Each default yields to an argument of the
    /// same kind in `selected`, and `-p` also replaces the files, which belong to the packages.
    pub fn arguments(&self, root: &Path, selected: Selected) -> Result<Vec<String>, String> {
        self.check_files(root)?;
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

    /// Fail on an entry of `files` that matches nothing, as after a rename.
    fn check_files(&self, root: &Path) -> Result<(), String> {
        for pattern in &self.files {
            let full = root.join(pattern);
            let mut matches = glob::glob(&full.to_string_lossy())
                .map_err(|e| format!("invalid glob '{pattern}' in {CONFIG_PATH}: {e}"))?;
            if matches.next().is_none() {
                return Err(format!("'{pattern}' in {CONFIG_PATH} matches no file"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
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

    fn root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("src/nested")).expect("mkdir");
        fs::write(dir.path().join("src/lib.rs"), "").expect("write");
        fs::write(dir.path().join("src/nested/mod.rs"), "").expect("write");
        dir
    }

    fn none() -> Selected {
        Selected::in_args(&[])
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_suite_becomes_cargo_mutants_arguments() {
        let suites: Suites = toml::from_str(SAMPLE).unwrap();
        let dir = root();
        assert_eq!(
            suites.diff.arguments(dir.path(), none()).unwrap(),
            strings(&["-p", "a", "-p", "b", "-f", "src/**/*.rs", "--all-features"])
        );
        assert_eq!(
            suites
                .suite("core")
                .unwrap()
                .arguments(dir.path(), none())
                .unwrap(),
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
    }

    #[test]
    fn user_selections_replace_the_defaults_of_their_kind() {
        let suites: Suites = toml::from_str(SAMPLE).unwrap();
        let dir = root();
        let select = |args: &[&str]| Selected::in_args(&strings(args));
        assert_eq!(
            suites
                .diff
                .arguments(dir.path(), select(&["-p", "z"]))
                .unwrap(),
            strings(&["--all-features"])
        );
        assert_eq!(
            suites
                .diff
                .arguments(dir.path(), select(&["--features", "f"]))
                .unwrap(),
            strings(&["-p", "a", "-p", "b", "-f", "src/**/*.rs"])
        );
        assert_eq!(
            suites
                .diff
                .arguments(dir.path(), select(&["-f", "src/lib.rs"]))
                .unwrap(),
            strings(&["-p", "a", "-p", "b", "--all-features"])
        );
    }

    #[test]
    fn unknown_keys_suites_and_unmatched_files_are_errors() {
        assert!(toml::from_str::<Suites>("[suites.a]\npackage = [\"x\"]").is_err());
        assert!(toml::from_str::<Suites>("extra = 1").is_err());

        let suites: Suites = toml::from_str(SAMPLE).unwrap();
        let message = suites.suite("nope").unwrap_err();
        assert!(message.contains("available: core"), "{message}");

        let dir = root();
        let missing = Suite {
            files: strings(&["src/gone.rs"]),
            ..Suite::default()
        };
        let message = missing.arguments(dir.path(), none()).unwrap_err();
        assert!(message.contains("matches no file"), "{message}");
    }
}
