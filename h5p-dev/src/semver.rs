use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use er::{Er, ErContextExt as _, ErResult};
use serde::Deserialize;

use crate::cli::SemverArgs;
use crate::util;

const FACADE: &str = "hdf5-pure";

#[derive(Clone, Eq, Er, PartialEq)]
pub enum SemverError {
    Io { path: PathBuf },
    Parse { path: PathBuf },
    Config { detail: String },
    CratesIo { detail: String },
    CommandFailed { command: String },
    Util,
}

#[derive(Debug, Deserialize)]
struct ApiProfilesFile {
    #[serde(rename = "crate")]
    crates: Vec<CrateProfiles>,
}

#[derive(Debug, Deserialize)]
struct CrateProfiles {
    package: String,
    #[serde(rename = "profile")]
    profiles: Vec<ApiProfile>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiProfile {
    name: String,
    default_features: bool,
    #[serde(default)]
    features: Vec<String>,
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
}

#[derive(Debug, Deserialize)]
struct CratesIoResponse {
    #[serde(rename = "crate")]
    krate: CratesIoCrate,
}

#[derive(Debug, Deserialize)]
struct CratesIoCrate {
    max_stable_version: Option<String>,
}

pub fn run(args: SemverArgs) -> ErResult<(), SemverError> {
    let root = util::repo_root().er(SemverError::util)?;
    check_all(
        &root,
        args.release_type.as_str(),
        None,
        args.package.as_deref(),
        args.profile.as_deref(),
    )
}

pub fn check_all(
    root: &Path,
    release_type: &str,
    expected_baseline: Option<&str>,
    package: Option<&str>,
    profile_name: Option<&str>,
) -> ErResult<(), SemverError> {
    let crates = load_crates(root)?;
    let selected = select_checks(&crates, package, profile_name);
    if selected.is_empty() {
        return Err(
            SemverError::config(missing_profile_message(&crates, package, profile_name)).into(),
        );
    }

    let manifest_path = root.join("Cargo.toml");
    let manifest_text =
        fs::read_to_string(&manifest_path).er(|| SemverError::io(&manifest_path))?;
    let manifest: WorkspaceManifest =
        toml::from_str(&manifest_text).er(|| SemverError::parse(&manifest_path))?;
    let candidate_version = manifest.workspace.package.version;

    // Resolve each package's published baseline once before any profile runs.
    let mut baselines: HashMap<String, String> = HashMap::new();
    for (name, _) in &selected {
        if !baselines.contains_key(name.as_str()) {
            let latest = released_version(name)?;
            let baseline = comparison_baseline(
                name,
                latest.as_deref(),
                expected_baseline,
                &candidate_version,
            )?;
            baselines.insert(name.clone(), baseline);
        }
    }

    for (name, selected_profile) in &selected {
        let profile = find_profile(&crates, name, selected_profile)?;
        let baseline = &baselines[name.as_str()];
        check_api(root, name, profile, release_type, baseline)?;
    }

    Ok(())
}

fn load_crates(root: &Path) -> ErResult<Vec<CrateProfiles>, SemverError> {
    let path = root.join("scripts").join("api-profiles.toml");
    let text = fs::read_to_string(&path).er(|| SemverError::io(&path))?;
    let config: ApiProfilesFile = toml::from_str(&text).er(|| SemverError::parse(&path))?;
    Ok(config.crates)
}

fn select_checks(
    crates: &[CrateProfiles],
    package: Option<&str>,
    profile_name: Option<&str>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in crates {
        if package.is_some_and(|p| p != entry.package) {
            continue;
        }
        for profile in &entry.profiles {
            if profile_name.is_some_and(|p| p != profile.name) {
                continue;
            }
            out.push((entry.package.clone(), profile.name.clone()));
        }
    }
    out
}

fn find_profile<'a>(
    crates: &'a [CrateProfiles],
    package: &str,
    name: &str,
) -> ErResult<&'a ApiProfile, SemverError> {
    crates
        .iter()
        .find(|c| c.package == package)
        .and_then(|c| c.profiles.iter().find(|p| p.name == name))
        .ok_or_else(|| {
            SemverError::config(format!("unknown API profile for {package}: {name}")).into()
        })
}

fn missing_profile_message(
    crates: &[CrateProfiles],
    package: Option<&str>,
    profile_name: Option<&str>,
) -> String {
    if let Some(pkg) = package
        && !crates.iter().any(|c| c.package == pkg)
    {
        let names = crates
            .iter()
            .map(|c| c.package.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return format!("{pkg} has no API compatibility profile (guaranteed crates: {names})");
    }
    let target = package.unwrap_or("any crate");
    if let Some(prof) = profile_name {
        return format!("no API profile '{prof}' for {target}");
    }
    format!("no API profiles configured for {target}")
}

fn released_version(package: &str) -> ErResult<Option<String>, SemverError> {
    let url = format!("https://crates.io/api/v1/crates/{package}");
    let Some(body) = util::http_get_optional(&url, "hdf5-pure-api-check").er(SemverError::util)?
    else {
        return Ok(None);
    };
    let parsed: CratesIoResponse = serde_json::from_str(&body)
        .map_err(|e| SemverError::crates_io(format!("invalid crates.io response: {e}")))?;
    Ok(parsed.krate.max_stable_version)
}

fn comparison_baseline(
    package: &str,
    latest: Option<&str>,
    expected: Option<&str>,
    candidate: &str,
) -> ErResult<String, SemverError> {
    let Some(latest) = latest else {
        return Err(
            SemverError::config(format!("{package} has no published stable API baseline")).into(),
        );
    };
    let Some(expected) = expected else {
        return Ok(latest.to_owned());
    };
    if latest != expected && latest != candidate {
        return Err(SemverError::config(format!(
            "published API baseline {latest} differs from release tag {expected}"
        ))
        .into());
    }
    Ok(expected.to_owned())
}

fn feature_args(profile: &ApiProfile) -> Vec<String> {
    let mut args = vec![if profile.default_features {
        "--default-features".to_owned()
    } else {
        "--only-explicit-features".to_owned()
    }];
    if !profile.features.is_empty() {
        args.push("--features".to_owned());
        args.push(profile.features.join(","));
    }
    args
}

fn cargo_feature_args(profile: &ApiProfile) -> Vec<String> {
    let mut args = Vec::new();
    if !profile.default_features {
        args.push("--no-default-features".to_owned());
    }
    if !profile.features.is_empty() {
        args.push("--features".to_owned());
        args.push(profile.features.join(","));
    }
    args
}

fn check_api(
    root: &Path,
    package: &str,
    profile: &ApiProfile,
    release_type: &str,
    baseline: &str,
) -> ErResult<(), SemverError> {
    if package == FACADE {
        let mut args = vec![
            "test".to_owned(),
            "--locked".to_owned(),
            "-p".to_owned(),
            FACADE.to_owned(),
            "--test".to_owned(),
            "format_reexports".to_owned(),
        ];
        args.extend(cargo_feature_args(profile));
        run_cargo(root, &args)?;
    }

    println!("Package: {package}; baseline: {baseline}; allowed change: {release_type}");
    let mut args = vec![
        "semver-checks".to_owned(),
        "-p".to_owned(),
        package.to_owned(),
        "--baseline-version".to_owned(),
        baseline.to_owned(),
        "--release-type".to_owned(),
        release_type.to_owned(),
        "--color".to_owned(),
        "never".to_owned(),
    ];
    args.extend(feature_args(profile));
    run_cargo(root, &args)
}

fn run_cargo(root: &Path, args: &[String]) -> ErResult<(), SemverError> {
    let status = Command::new("cargo")
        .args(args)
        .current_dir(root)
        .status()
        .map_err(|e| SemverError::command_failed(format!("cargo {}: {e}", args.join(" "))))?;
    if !status.success() {
        return Err(SemverError::command_failed(format!("cargo {} failed", args.join(" "))).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison_baseline_accepts_expected_or_candidate() {
        assert_eq!(
            comparison_baseline("hdf5-pure", Some("0.48.0"), Some("0.47.0"), "0.48.0")
                .unwrap_or_else(|e| panic!("{}", e.er_report())),
            "0.47.0"
        );
        assert!(
            comparison_baseline("hdf5-pure", Some("0.49.0"), Some("0.47.0"), "0.48.0").is_err()
        );
        assert!(comparison_baseline("hdf5-pure", None, None, "0.48.0").is_err());
    }

    #[test]
    fn missing_profile_messages_match_contract() {
        let crates = vec![
            CrateProfiles {
                package: "hdf5-pure".to_owned(),
                profiles: vec![ApiProfile {
                    name: "default".to_owned(),
                    default_features: true,
                    features: vec![],
                }],
            },
            CrateProfiles {
                package: "hdf5-pure-core".to_owned(),
                profiles: vec![],
            },
        ];
        assert_eq!(
            missing_profile_message(&crates, Some("hdf5-pure-format"), None),
            "hdf5-pure-format has no API compatibility profile (guaranteed crates: hdf5-pure, hdf5-pure-core)"
        );
        assert_eq!(
            missing_profile_message(&crates, Some("hdf5-pure"), Some("missing")),
            "no API profile 'missing' for hdf5-pure"
        );
    }
}
