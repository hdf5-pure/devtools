use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use er::{Er, ErContextExt as _, ErResult, er_bail};
use serde::Deserialize;

use crate::cli::SemverArgs;
use crate::util;

const FACADE: &str = "hdf5-pure";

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

#[derive(Debug, Deserialize)]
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

#[derive(Er)]
pub struct SemverError;

pub fn run(args: SemverArgs) -> ErResult<(), SemverError> {
    let root = util::repo_root().er(())?;
    check_all(
        &root,
        args.release_type.as_str(),
        None,
        args.package.as_deref(),
        args.profile.as_deref(),
    )
    .er(())
}

#[derive(Er)]
pub struct CheckAllError {
    pub release_type: String,
}

pub fn check_all(
    root: &Path,
    release_type: &str,
    expected_baseline: Option<&str>,
    package: Option<&str>,
    profile_name: Option<&str>,
) -> ErResult<(), CheckAllError> {
    let crates = load_crates(root).er(release_type)?;
    let selected = select_checks(&crates, package, profile_name).er(release_type)?;
    let candidate_version = candidate_version(root).er(release_type)?;

    // Resolve each package's published baseline once before any profile runs.
    let mut baselines = HashMap::new();
    for &(name, _) in &selected {
        if let Entry::Vacant(slot) = baselines.entry(name) {
            let latest = released_version(name).er(release_type)?;
            let baseline = comparison_baseline(
                name,
                latest.as_deref(),
                expected_baseline,
                &candidate_version,
            )
            .er(release_type)?;
            slot.insert(baseline);
        }
    }

    for (name, profile) in selected {
        check_api(root, name, profile, release_type, &baselines[name]).er(release_type)?;
    }

    Ok(())
}

#[derive(Er)]
pub struct LoadCratesError {
    pub path: PathBuf,
}

fn load_crates(root: &Path) -> ErResult<Vec<CrateProfiles>, LoadCratesError> {
    let path = root.join(".config").join("api-profiles.toml");
    let text = fs::read_to_string(&path).er(&path)?;
    let config: ApiProfilesFile = toml::from_str(&text).er(&path)?;

    Ok(config.crates)
}

#[derive(Er)]
pub struct CandidateVersionError {
    pub path: PathBuf,
}

fn candidate_version(root: &Path) -> ErResult<String, CandidateVersionError> {
    let path = root.join("Cargo.toml");
    let text = fs::read_to_string(&path).er(&path)?;
    let manifest: WorkspaceManifest = toml::from_str(&text).er(&path)?;

    Ok(manifest.workspace.package.version)
}

#[derive(Er)]
pub struct NoApiProfileError {
    pub package: Option<String>,
    pub profile: Option<String>,
    pub guaranteed_crates: Vec<String>,
}

fn select_checks<'a>(
    crates: &'a [CrateProfiles],
    package: Option<&str>,
    profile_name: Option<&str>,
) -> ErResult<Vec<(&'a str, &'a ApiProfile)>, NoApiProfileError> {
    let mut out = Vec::new();
    for entry in crates {
        if package.is_some_and(|p| p != entry.package) {
            continue;
        }
        for profile in &entry.profiles {
            if profile_name.is_some_and(|p| p != profile.name) {
                continue;
            }
            out.push((entry.package.as_str(), profile));
        }
    }

    if out.is_empty() {
        let guaranteed: Vec<_> = crates.iter().map(|c| c.package.clone()).collect();
        er_bail!((
            package.map(str::to_owned),
            profile_name.map(str::to_owned),
            guaranteed
        ));
    }

    Ok(out)
}

#[derive(Er)]
pub struct ReleasedVersionError {
    pub package: String,
}

fn released_version(package: &str) -> ErResult<Option<String>, ReleasedVersionError> {
    let url = format!("https://crates.io/api/v1/crates/{package}");
    let Some(body) = util::http_get_optional(&url, "hdf5-pure-api-check").er(package)? else {
        return Ok(None);
    };

    let parsed: CratesIoResponse = serde_json::from_str(&body).er(package)?;

    Ok(parsed.krate.max_stable_version)
}

#[derive(Er)]
pub struct BaselineError {
    pub package: String,
    pub msg: &'static str,
    #[er(default)]
    pub published: Option<String>,
    #[er(default)]
    pub release_tag: Option<String>,
}

fn comparison_baseline(
    package: &str,
    latest: Option<&str>,
    expected: Option<&str>,
    candidate: &str,
) -> ErResult<String, BaselineError> {
    let latest = latest.er((package, "no published stable version"))?;
    let Some(expected) = expected else {
        return Ok(latest.to_owned());
    };

    if latest != expected && latest != candidate {
        er_bail!((package, "published version mismatch", latest, expected));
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

#[derive(Er)]
pub struct CheckApiError {
    pub package: String,
    pub profile: String,
    pub baseline: String,
}

fn check_api(
    root: &Path,
    package: &str,
    profile: &ApiProfile,
    release_type: &str,
    baseline: &str,
) -> ErResult<(), CheckApiError> {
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
        run_cargo(root, &args).er((package, &profile.name, baseline))?;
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
    run_cargo(root, &args).er((package, &profile.name, baseline))
}

#[derive(Er)]
pub struct RunCargoError {
    pub args: Vec<String>,
}

fn run_cargo(root: &Path, args: &[String]) -> ErResult<(), RunCargoError> {
    let status = Command::new("cargo")
        .args(args)
        .current_dir(root)
        .status()
        .er(args)?;
    util::check_status(status).er(args)
}

#[cfg(test)]
mod tests {
    use er::{ErTest, er_assert_err};

    use super::*;

    #[test]
    fn comparison_baseline_accepts_expected_or_candidate() -> ErTest {
        assert_eq!(
            comparison_baseline("hdf5-pure", Some("0.48.0"), Some("0.47.0"), "0.48.0")?,
            "0.47.0"
        );

        let error = er_assert_err!(comparison_baseline(
            "hdf5-pure",
            Some("0.49.0"),
            Some("0.47.0"),
            "0.48.0"
        ));
        assert_eq!(error.top.published.as_deref(), Some("0.49.0"));

        let error = er_assert_err!(comparison_baseline("hdf5-pure", None, None, "0.48.0"));
        assert_eq!(error.top.published, None);

        Ok(())
    }

    #[test]
    fn unknown_profile_lists_the_guaranteed_crates() -> ErTest {
        let crates = vec![CrateProfiles {
            package: "hdf5-pure".to_owned(),
            profiles: vec![ApiProfile {
                name: "default".to_owned(),
                default_features: true,
                features: vec![],
            }],
        }];

        let error = er_assert_err!(select_checks(&crates, Some("hdf5-pure-format"), None));
        assert_eq!(error.top.guaranteed_crates, ["hdf5-pure"]);

        er_assert_err!(
            select_checks(&crates, Some("hdf5-pure"), Some("missing")),
            NoApiProfileError { .. }
        );

        Ok(())
    }
}
