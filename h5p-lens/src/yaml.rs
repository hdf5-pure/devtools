use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use er::{Er, ErContextExt as _, ErResult};
use serde::Deserialize;

#[derive(Clone, Eq, Er, PartialEq)]
pub enum YamlError {
    Io { path: PathBuf },
    Parse { path: PathBuf },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FixtureClass {
    Corrupt,
    Other,
    Valid,
}

impl FixtureClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Corrupt => "corrupt",
            Self::Other => "other",
            Self::Valid => "valid",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CorpusMetadata {
    pub expectations: BTreeMap<String, Vec<Expectation>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Expectation {
    pub file: String,
    pub expected_decision: String,
    pub required_findings: Vec<String>,
    pub family: Option<String>,
}

#[derive(Deserialize)]
struct RawExpectation {
    file: String,
    expected_decision: String,
    #[serde(default)]
    required_findings: Vec<String>,
    #[serde(default)]
    h5cve: Option<RawH5Cve>,
}

#[derive(Deserialize)]
struct RawH5Cve {
    #[serde(default)]
    family: Option<String>,
}

impl CorpusMetadata {
    pub fn load(work_dir: &Path) -> ErResult<Self, YamlError> {
        let dir = work_dir.join("h5policy/tests/expected");
        if !dir.is_dir() {
            return Ok(Self::default());
        }
        let mut paths = Vec::new();
        for entry in fs::read_dir(&dir).er(|| YamlError::io(&dir))? {
            let path = entry.er(|| YamlError::io(&dir))?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("yml") {
                paths.push(path);
            }
        }
        paths.sort();

        let mut expectations: BTreeMap<String, Vec<Expectation>> = BTreeMap::new();
        for path in paths {
            let text = fs::read_to_string(&path).er(|| YamlError::io(&path))?;
            let raw: RawExpectation =
                serde_saphyr::from_str(&text).er(|| YamlError::parse(&path))?;
            let file = normalize_fixture_path(&raw.file);
            let exp = Expectation {
                file: file.clone(),
                expected_decision: raw.expected_decision.trim().to_owned(),
                required_findings: raw.required_findings,
                family: raw.h5cve.and_then(|h| h.family),
            };
            expectations.entry(file).or_default().push(exp);
        }
        Ok(Self { expectations })
    }

    pub fn classify(&self, rel_path: &str) -> FixtureClass {
        if rel_path == "examples/file.h5" {
            return FixtureClass::Valid;
        }
        let Some(entries) = self.expectations.get(rel_path) else {
            return FixtureClass::Other;
        };
        if entries
            .iter()
            .any(|e| e.expected_decision == "reject_corrupt")
        {
            return FixtureClass::Corrupt;
        }
        let has_gap = entries
            .iter()
            .any(|e| e.expected_decision == "unsupported_coverage_gap");
        let has_accept = entries.iter().any(|e| {
            matches!(
                e.expected_decision.as_str(),
                "accept" | "accept_with_warnings"
            )
        });
        if !has_gap && has_accept {
            FixtureClass::Valid
        } else {
            FixtureClass::Other
        }
    }

    pub fn format_diagnostic(&self, rel_path: &str) -> Option<String> {
        let entries = self.expectations.get(rel_path)?;
        let decisions: BTreeSet<&str> = entries
            .iter()
            .map(|e| e.expected_decision.as_str())
            .collect();
        let families: BTreeSet<&str> = entries.iter().filter_map(|e| e.family.as_deref()).collect();
        let findings: BTreeSet<&str> = entries
            .iter()
            .flat_map(|e| e.required_findings.iter().map(String::as_str))
            .collect();
        let mut parts = vec![format!("decision={}", Vec::from_iter(decisions).join(","))];
        if !families.is_empty() {
            parts.push(format!("family={}", Vec::from_iter(families).join(",")));
        }
        if !findings.is_empty() {
            parts.push(format!("findings={}", Vec::from_iter(findings).join(",")));
        }
        Some(parts.join(" "))
    }
}

fn normalize_fixture_path(raw: &str) -> String {
    let cleaned = raw.trim().replace('\\', "/");
    let stripped = cleaned.trim_start_matches("./");
    if stripped.starts_with("h5policy/tests/") || stripped.starts_with("examples/") {
        stripped.to_owned()
    } else {
        format!("h5policy/tests/{stripped}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_valid_corrupt_and_gap_expectations() {
        let dir = tempfile::tempdir().unwrap();
        let expected = dir.path().join("h5policy/tests/expected");
        fs::create_dir_all(&expected).unwrap();
        fs::write(
            expected.join("a.yml"),
            "file: valid/ok.h5\nexpected_decision: accept\n",
        )
        .unwrap();
        fs::write(
            expected.join("b.yml"),
            "file: malformed/bad.h5\nexpected_decision: reject_corrupt\nrequired_findings: [H5_BAD]\n",
        )
        .unwrap();
        fs::write(
            expected.join("c.yml"),
            "file: valid/gap.h5\nexpected_decision: unsupported_coverage_gap\n",
        )
        .unwrap();

        let meta = CorpusMetadata::load(dir.path()).unwrap_or_else(|e| panic!("{}", e.er_report()));
        assert_eq!(
            meta.classify("h5policy/tests/valid/ok.h5"),
            FixtureClass::Valid
        );
        assert_eq!(
            meta.classify("h5policy/tests/malformed/bad.h5"),
            FixtureClass::Corrupt
        );
        assert_eq!(
            meta.classify("h5policy/tests/valid/gap.h5"),
            FixtureClass::Other
        );
        assert_eq!(meta.classify("examples/file.h5"), FixtureClass::Valid);
    }
}
