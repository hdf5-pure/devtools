use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use er::{Er, ErContextExt as _, ErResult};
use serde::Deserialize;

#[derive(Clone, Eq, Er, PartialEq)]
pub enum ConfigError {
    Read { path: PathBuf },
    Parse { path: PathBuf },
    Invalid { detail: String },
}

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

impl CorpusConfig {
    pub fn load(path: &Path) -> ErResult<Self, ConfigError> {
        let text = fs::read_to_string(path).er(|| ConfigError::read(path))?;
        Self::parse(&text, path)
    }

    pub fn parse(text: &str, path: &Path) -> ErResult<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text).er(|| ConfigError::parse(path))?;
        validate_settings(&raw.corpus)?;
        Ok(Self {
            corpus: raw.corpus,
            ignore: index_entries("ignore", raw.ignore)?,
            expected_error: index_entries("expected_error", raw.expected_error)?,
        })
    }
}

fn validate_settings(s: &CorpusSettings) -> ErResult<(), ConfigError> {
    if s.repository.trim().is_empty() {
        return Err(ConfigError::invalid("corpus.repository must be non-empty").into());
    }
    if s.commit.len() != 40
        || !s
            .commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(ConfigError::invalid(format!(
            "corpus.commit must be a 40-char lowercase hex SHA, got {:?}",
            s.commit
        ))
        .into());
    }
    if s.h5py_version.trim().is_empty() {
        return Err(ConfigError::invalid("corpus.h5py_version must be non-empty").into());
    }
    if s.timeout_seconds == 0 {
        return Err(ConfigError::invalid("corpus.timeout_seconds must be > 0").into());
    }
    if s.virtual_memory_kib == 0 {
        return Err(ConfigError::invalid("corpus.virtual_memory_kib must be > 0").into());
    }
    Ok(())
}

fn index_entries(
    section: &str,
    entries: Vec<PathEntry>,
) -> ErResult<BTreeMap<String, PathEntry>, ConfigError> {
    let mut map = BTreeMap::new();
    for entry in entries {
        if entry.path.trim().is_empty() || entry.reason.trim().is_empty() {
            return Err(ConfigError::invalid(format!(
                "[[{section}]] entry requires non-empty path and reason"
            ))
            .into());
        }
        if map.insert(entry.path.clone(), entry).is_some() {
            return Err(ConfigError::invalid(format!("duplicate [[{section}]] path")).into());
        }
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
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
    fn parses_valid_config_and_rejects_bad_commit() {
        let path = Path::new("h5lens.toml");
        let cfg = CorpusConfig::parse(SAMPLE, path).unwrap_or_else(|e| panic!("{}", e.er_report()));
        assert_eq!(cfg.corpus.timeout_seconds, 5);
        assert!(
            cfg.expected_error
                .contains_key("h5policy/tests/valid/vds.h5")
        );

        let bad = SAMPLE.replace("bd0ef6a1fa77c72c530043492f606a298e838e8a", "not-a-sha");
        assert!(CorpusConfig::parse(&bad, path).is_err());
    }
}
