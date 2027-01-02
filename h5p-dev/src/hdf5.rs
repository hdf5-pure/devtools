use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use er::{Er, ErContextExt as _, ErResult, er_all, er_bail};
use serde::Deserialize;

use crate::cli::Hdf5Command;
use crate::util;

const STAMP_FILE: &str = ".devtools-sha256";
const MANIFEST_REL: &str = ".config/hdf5-releases.toml";

const SUPPORTED_TARGETS: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
];

#[derive(Debug, Deserialize)]
struct Manifest {
    devtools: DevtoolsConfig,
    series: toml::map::Map<String, toml::Value>,
}

#[derive(Debug, Deserialize)]
struct DevtoolsConfig {
    repository: String,
    release: String,
}

#[derive(Debug, Deserialize)]
struct SeriesEntry {
    version: String,
    feature: String,
    #[serde(default)]
    sha256: BTreeMap<String, String>,
}

#[derive(Er)]
pub struct Hdf5Error;

pub fn run(command: Hdf5Command) -> ErResult<(), Hdf5Error> {
    let root = util::repo_root().er(())?;
    let (devtools, entries) = load_manifest(&root.join(MANIFEST_REL)).er(())?;

    match command {
        Hdf5Command::List { json } => {
            let versions: Vec<&str> = entries.iter().map(|(_, e)| e.version.as_str()).collect();
            if json {
                let encoded = serde_json::to_string(&versions).er(())?;
                println!("{encoded}");
            } else {
                for version in versions {
                    println!("{version}");
                }
            }
            Ok(())
        }
        Hdf5Command::Feature { version } => {
            let entry = resolve_entry(&entries, &version).er(())?;
            println!("{}", entry.feature);
            Ok(())
        }
        Hdf5Command::Env { version } => {
            let entry = resolve_entry(&entries, &version).er(())?;
            let prefix = installed_prefix(&root, entry).er(())?;
            for line in exports(&prefix, env::consts::OS) {
                println!("{line}");
            }
            Ok(())
        }
        Hdf5Command::Install { version } => {
            let entry = resolve_entry(&entries, &version).er(())?;
            let prefix = prefix(&root, entry);
            install(&prefix, &devtools, entry).er(())?;
            println!("==> HDF5 {} under {}", entry.version, prefix.display());
            Ok(())
        }
    }
}

#[derive(Er)]
pub struct SeriesError {
    pub series: String,
}

#[derive(Er)]
pub struct LoadManifestError {
    pub path: PathBuf,
}

fn load_manifest(
    path: &Path,
) -> ErResult<(DevtoolsConfig, Vec<(String, SeriesEntry)>), LoadManifestError> {
    let text = fs::read_to_string(path).er(path)?;
    let manifest: Manifest = toml::from_str(&text).er(path)?;

    let series = manifest.series.into_iter().map(|(key, value)| {
        value
            .try_into()
            .er::<SeriesError>(&key)
            .map(|entry| (key, entry))
    });
    let entries = er_all!(path, series)?;

    Ok((manifest.devtools, entries))
}

#[derive(Er)]
pub struct UnknownVersionError {
    pub version: String,
}

fn resolve_entry<'a>(
    entries: &'a [(String, SeriesEntry)],
    version: &str,
) -> ErResult<&'a SeriesEntry, UnknownVersionError> {
    entries
        .iter()
        .find(|(key, entry)| version == key || version == entry.version)
        .map(|(_, entry)| entry)
        .er(version)
}

fn prefix(root: &Path, entry: &SeriesEntry) -> PathBuf {
    root.join("tmp").join("hdf5").join(&entry.version)
}

#[derive(Er)]
pub struct NotInstalledError {
    pub version: String,
    pub prefix: PathBuf,
}

fn installed_prefix(root: &Path, entry: &SeriesEntry) -> ErResult<PathBuf, NotInstalledError> {
    let prefix = prefix(root, entry);
    if !has_h5dump(&prefix) {
        er_bail!((&entry.version, &prefix));
    }

    Ok(prefix)
}

#[derive(Er)]
pub struct UnsupportedHostError {
    pub os: String,
    pub arch: String,
    #[er(default = SUPPORTED_TARGETS)]
    pub supported: &'static [&'static str],
}

fn host_target(os: &str, arch: &str) -> ErResult<&'static str, UnsupportedHostError> {
    Ok(match (os, arch) {
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        _ => er_bail!((os, arch)),
    })
}

#[derive(Er)]
pub struct MissingSha256Error {
    pub version: String,
    pub target: String,
}

fn archive_sha256<'a>(
    entry: &'a SeriesEntry,
    target: &str,
) -> ErResult<&'a String, MissingSha256Error> {
    entry
        .sha256
        .get(target)
        .filter(|s| !s.is_empty())
        .er((&entry.version, target))
}

fn has_h5dump(prefix: &Path) -> bool {
    let bin = prefix.join("bin");
    bin.join("h5dump").is_file() || bin.join("h5dump.exe").is_file()
}

#[derive(Er)]
pub struct InstallError {
    pub version: String,
    pub prefix: PathBuf,
    pub msg: &'static str,
}

fn install(
    prefix: &Path,
    devtools: &DevtoolsConfig,
    entry: &SeriesEntry,
) -> ErResult<(), InstallError> {
    let e = |msg| (&entry.version, prefix, msg);

    let target = host_target(env::consts::OS, env::consts::ARCH).er(e("select archive"))?;
    let sha256 = archive_sha256(entry, target).er(e("look up checksum"))?;

    let stamp = prefix.join(STAMP_FILE);
    if fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == sha256) && has_h5dump(prefix) {
        return Ok(());
    }

    let archive_name = format!("libhdf5-{}-{target}.tar.gz", entry.version);
    let url = format!(
        "https://github.com/{}/releases/download/{}/{archive_name}",
        devtools.repository, devtools.release
    );

    let tmp_dir = tempfile::Builder::new()
        .prefix(&format!("hdf5-{}-", entry.version))
        .tempdir()
        .er(e("create temporary directory"))?;
    let archive_path = tmp_dir.path().join(&archive_name);

    println!("==> downloading {archive_name}");
    util::download_and_verify(&url, &archive_name, sha256, &archive_path)
        .er(e("download archive"))?;

    println!("==> extracting {archive_name}");

    if prefix.exists() {
        fs::remove_dir_all(prefix).er(e("remove old install"))?;
    }

    fs::create_dir_all(prefix).er(e("create prefix"))?;
    util::extract_tar_gz(&archive_path, prefix).er(e("extract archive"))?;

    if !has_h5dump(prefix) {
        er_bail!(e("missing bin/h5dump"));
    }

    fs::write(&stamp, format!("{sha256}\n")).er(e("write stamp"))?;

    Ok(())
}

fn as_forward_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn posix_path(path: &Path, os: &str) -> String {
    let text = as_forward_slashes(path);
    if os == "windows" {
        let bytes = text.as_bytes();
        if bytes.len() > 1 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            return format!("/{drive}{}", &text[2..]);
        }
    }
    text
}

fn exports(prefix: &Path, os: &str) -> Vec<String> {
    let dir = as_forward_slashes(prefix);
    let mut lines = vec![format!("export HDF5_DIR=\"{dir}\"")];
    if os == "linux" {
        lines.push(format!(
            "export LD_LIBRARY_PATH=\"{dir}/lib${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}\""
        ));
    } else if os == "macos" {
        lines.push(format!(
            "export RUSTFLAGS=\"-C force-frame-pointers=yes -C link-args=-Wl,-rpath,{dir}/lib\""
        ));
    }
    let bin = prefix.join("bin");
    lines.push(format!("export PATH=\"{}:$PATH\"", posix_path(&bin, os)));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_path_converts_windows_drive_letter() {
        assert_eq!(
            posix_path(Path::new(r"C:\repo\tmp\hdf5\2.3.1\bin"), "windows"),
            "/c/repo/tmp/hdf5/2.3.1/bin"
        );
        assert_eq!(
            posix_path(Path::new("/home/user/tmp/hdf5/2.3.1/bin"), "linux"),
            "/home/user/tmp/hdf5/2.3.1/bin"
        );
    }

    #[test]
    fn exports_match_platform_conventions() {
        let linux = exports(Path::new("/repo/tmp/hdf5/2.3.1"), "linux");
        assert_eq!(
            linux,
            vec![
                r#"export HDF5_DIR="/repo/tmp/hdf5/2.3.1""#,
                r#"export LD_LIBRARY_PATH="/repo/tmp/hdf5/2.3.1/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}""#,
                r#"export PATH="/repo/tmp/hdf5/2.3.1/bin:$PATH""#,
            ]
        );

        let macos = exports(Path::new("/repo/tmp/hdf5/2.3.1"), "macos");
        assert_eq!(
            macos,
            vec![
                r#"export HDF5_DIR="/repo/tmp/hdf5/2.3.1""#,
                r#"export RUSTFLAGS="-C force-frame-pointers=yes -C link-args=-Wl,-rpath,/repo/tmp/hdf5/2.3.1/lib""#,
                r#"export PATH="/repo/tmp/hdf5/2.3.1/bin:$PATH""#,
            ]
        );

        let windows = exports(Path::new(r"C:\repo\tmp\hdf5\2.3.1"), "windows");
        assert_eq!(
            windows,
            vec![
                r#"export HDF5_DIR="C:/repo/tmp/hdf5/2.3.1""#,
                r#"export PATH="/c/repo/tmp/hdf5/2.3.1/bin:$PATH""#,
            ]
        );
    }
}
