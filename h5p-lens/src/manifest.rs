use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProbeLimits {
    pub max_depth: usize,
    pub max_groups: usize,
    pub max_datasets: usize,
    pub max_attributes_per_object: usize,
    pub max_dataset_bytes: u64,
    pub max_total_bytes: u64,
    pub max_vlen_elements: usize,
}

impl Default for ProbeLimits {
    fn default() -> Self {
        Self {
            max_depth: 128,
            max_groups: 2_048,
            max_datasets: 2_048,
            max_attributes_per_object: 256,
            max_dataset_bytes: 16 * 1024 * 1024,
            max_total_bytes: 64 * 1024 * 1024,
            max_vlen_elements: 1_000_000,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProbeSummary {
    pub groups: usize,
    pub datasets: usize,
    pub attributes: usize,
    pub bytes_read: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProbeOutput {
    pub schema_version: u32,
    #[serde(flatten)]
    pub report: ProbeReport,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeReport {
    Ok {
        summary: ProbeSummary,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manifest: Option<Manifest>,
    },
    OpenError(String),
    WalkError(String),
}

impl ProbeReport {
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::Ok { .. } => "ok",
            Self::OpenError(_) => "err:open",
            Self::WalkError(_) => "err:walk",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeManifestReport {
    Error(String),
    Ok(Manifest),
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Manifest {
    pub groups: BTreeSet<String>,
    pub datasets: BTreeMap<String, DatasetEntry>,
    pub attributes: BTreeMap<String, BTreeMap<String, AttributeEntry>>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DatasetEntry {
    pub shape: Vec<u64>,
    pub datatype_class: DatatypeClass,
    pub element_size: Option<u64>,
    pub logical_bytes: Option<u64>,
    pub content: DatasetContent,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DatatypeClass {
    Array,
    Bitfield,
    Complex,
    Compound,
    Enumeration,
    FixedPoint,
    FloatingPoint,
    Opaque,
    Reference,
    String,
    Time,
    Unknown,
    Vlen,
    VlenString,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    ExceedsReadCap,
    VlenSequence,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DatasetContent {
    Raw { len: u64, digest: String },
    Skipped { reason: SkipReason },
    VlenStrings { values: Vec<String> },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AttributeEntry {
    pub shape: Vec<u64>,
    pub datatype_class: DatatypeClass,
    pub value: AttributeManifestValue,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "values", rename_all = "snake_case")]
pub enum AttributeManifestValue {
    FloatBits(Vec<u64>),
    Opaque,
    Signed(Vec<i64>),
    Strings(Vec<String>),
    Unsigned(Vec<u64>),
}

pub fn canonical_f64_bits(value: f64) -> u64 {
    if value.is_nan() {
        f64::NAN.to_bits()
    } else {
        value.to_bits()
    }
}

pub fn fnv1a_128_hex(bytes: &[u8]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}")
}

pub fn diff_manifests(pure: &Manifest, reference: &Manifest) -> Vec<String> {
    let mut diffs = Vec::new();
    if pure.truncated != reference.truncated {
        diffs.push(format!(
            "truncated: pure={} reference={}",
            pure.truncated, reference.truncated
        ));
    }
    if pure.groups != reference.groups {
        diffs.push(format!(
            "groups: pure={:?} reference={:?}",
            pure.groups, reference.groups
        ));
    }
    diff_map("dataset", &pure.datasets, &reference.datasets, &mut diffs);
    diff_map(
        "attributes",
        &pure.attributes,
        &reference.attributes,
        &mut diffs,
    );
    diffs
}

fn diff_map<V: std::fmt::Debug + PartialEq>(
    kind: &str,
    pure: &BTreeMap<String, V>,
    reference: &BTreeMap<String, V>,
    diffs: &mut Vec<String>,
) {
    let keys: BTreeSet<&String> = pure.keys().chain(reference.keys()).collect();
    for key in keys {
        match (pure.get(key), reference.get(key)) {
            (Some(p), Some(r)) if p != r => {
                diffs.push(format!("{kind} {key}: pure={p:?} reference={r:?}"));
            }
            (Some(_), None) => diffs.push(format!("{kind} {key}: only in pure")),
            (None, Some(_)) => diffs.push(format!("{kind} {key}: only in reference")),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_output_roundtrip_and_diff_detects_mismatch() {
        let mut pure = Manifest {
            groups: BTreeSet::from(["/".to_owned()]),
            ..Manifest::default()
        };
        pure.datasets.insert(
            "/d".into(),
            DatasetEntry {
                shape: vec![2],
                datatype_class: DatatypeClass::FixedPoint,
                element_size: Some(4),
                logical_bytes: Some(8),
                content: DatasetContent::Raw {
                    len: 8,
                    digest: fnv1a_128_hex(&[1, 2, 3, 4, 5, 6, 7, 8]),
                },
            },
        );
        let out = ProbeOutput {
            schema_version: SCHEMA_VERSION,
            report: ProbeReport::Ok {
                summary: ProbeSummary::default(),
                manifest: Some(pure.clone()),
            },
        };
        let decoded: ProbeOutput =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(decoded, out);

        let mut other = pure.clone();
        other.datasets.get_mut("/d").unwrap().shape = vec![4];
        assert!(diff_manifests(&pure, &pure).is_empty());
        assert_eq!(diff_manifests(&pure, &other).len(), 1);
    }
}
