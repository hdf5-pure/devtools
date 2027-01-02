use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use er::{Er, ErContextExt as _, ErResult, er_all};
use serde::Deserialize;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CorpusConfig {
    pub corpus: CorpusSettings,
    pub ignore: BTreeMap<String, PathEntry>,
    pub expected_error: BTreeMap<String, PathEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CorpusSettings {
    pub repository: String,
    pub commit: String,
    pub h5py_version: String,
    pub python_version: Option<String>,
    pub numpy_version: Option<String>,
    pub pyyaml_version: Option<String>,
    pub timeout_seconds: u64,
    pub virtual_memory_kib: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PathEntry {
    pub path: String,
    pub reason: String,
    pub issue: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    corpus: CorpusSettings,
    #[serde(default)]
    ignore: Vec<PathEntry>,
    #[serde(default)]
    expected_error: Vec<PathEntry>,
}

#[derive(Er)]
pub struct LoadConfigError {
    pub path: PathBuf,
}

#[derive(Er)]
pub struct ParseConfigError;

impl CorpusConfig {
    pub fn load(path: &Path) -> ErResult<Self, LoadConfigError> {
        let text = fs::read_to_string(path).er(path)?;
        Self::parse(&text).er(path)
    }

    pub fn parse(text: &str) -> ErResult<Self, ParseConfigError> {
        let raw: RawConfig = toml::from_str(text).er(())?;
        let ((), ignore, expected_error) = er_all!(
            (),
            [
                validate_settings(&raw.corpus),
                index_entries("ignore", raw.ignore),
                index_entries("expected_error", raw.expected_error),
            ]
        )?;

        Ok(Self {
            corpus: raw.corpus,
            ignore,
            expected_error,
        })
    }
}

#[derive(Er)]
pub enum SettingError {
    Empty(&'static str),
    Zero(&'static str),
    InvalidCommit {
        value: String,
        expected: &'static str,
    },
}

#[derive(Er)]
pub struct ValidateSettingsError;

fn validate_settings(s: &CorpusSettings) -> ErResult<(), ValidateSettingsError> {
    let mut errors = Vec::new();
    if s.repository.trim().is_empty() {
        errors.push(SettingError::empty("corpus.repository"));
    }
    if s.commit.len() != 40
        || !s
            .commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        errors.push(SettingError::invalid_commit(
            &s.commit,
            "40 lowercase hex digits",
        ));
    }
    if s.h5py_version.trim().is_empty() {
        errors.push(SettingError::empty("corpus.h5py_version"));
    }
    if s.timeout_seconds == 0 {
        errors.push(SettingError::zero("corpus.timeout_seconds"));
    }
    if s.virtual_memory_kib == 0 {
        errors.push(SettingError::zero("corpus.virtual_memory_kib"));
    }

    er_all!((), errors)?;

    Ok(())
}

#[derive(Er)]
pub struct EntryError {
    pub entry: usize,
    pub path: String,
    pub msg: &'static str,
}

#[derive(Er)]
pub struct IndexEntriesError {
    pub section: &'static str,
}

fn index_entries(
    section: &'static str,
    entries: Vec<PathEntry>,
) -> ErResult<BTreeMap<String, PathEntry>, IndexEntriesError> {
    let mut map = BTreeMap::new();
    let mut errors = Vec::new();
    for (index, entry) in entries.into_iter().enumerate() {
        let number = index + 1;
        if entry.reason.trim().is_empty() {
            errors.push(EntryError::new(number, &entry.path, "empty reason"));
        }
        if entry.path.trim().is_empty() {
            errors.push(EntryError::new(number, entry.path, "empty path"));
        } else if map.contains_key(&entry.path) {
            errors.push(EntryError::new(number, entry.path, "duplicate path"));
        } else {
            map.insert(entry.path.clone(), entry);
        }
    }

    er_all!(section, errors)?;

    Ok(map)
}

#[cfg(test)]
mod tests {
    use er::{ErTest, er_assert_err};

    use super::*;

    const SAMPLE: &str = r#"
[corpus]
repository = "https://github.com/HDFGroup/h5lens.git"
commit = "bd0ef6a1fa77c72c530043492f606a298e838e8a"
python_version = "3.13"
h5py_version = "3.13.0"
numpy_version = "2.6.0"
pyyaml_version = "6.0.3"
timeout_seconds = 5
virtual_memory_kib = 1048576

[[expected_error]]
path = "h5policy/tests/valid/vds.h5"
reason = "virtual datasets not supported"
"#;

    #[test]
    fn parses_config_and_reports_bad_settings() -> ErTest {
        let cfg = CorpusConfig::parse(SAMPLE)?;
        assert_eq!(cfg.corpus.timeout_seconds, 5);
        assert!(
            cfg.expected_error
                .contains_key("h5policy/tests/valid/vds.h5")
        );

        let bad = SAMPLE
            .replace("bd0ef6a1fa77c72c530043492f606a298e838e8a", "not-a-sha")
            .replace("timeout_seconds = 5", "timeout_seconds = 0");
        let error = er_assert_err!(CorpusConfig::parse(&bad));
        assert_eq!(error.er_find_all::<SettingError>().count(), 2);

        Ok(())
    }
}
