use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use er::{Er, ErContextExt as _, ErResult};
use serde::Deserialize;

use crate::cli::Hdf5Command;
use crate::util;

const STAMP_FILE: &str = ".devtools-sha256";
const MANIFEST_REL: &str = "scripts/hdf5-releases.toml";

const SUPPORTED_TARGETS: &str =
    "x86_64-unknown-linux-gnu, aarch64-apple-darwin, x86_64-pc-windows-msvc";

#[derive(Clone, Eq, Er, PartialEq)]
pub enum Hdf5Error {
    ReadManifest { path: PathBuf },
    ParseManifest { path: PathBuf },
    UnsupportedHost { os: String, arch: String },
    UnknownVersion { version: String },
    MissingSha256 { version: String, target: String },
    NotInstalled { prefix: PathBuf, version: String },
    MissingH5dump { archive: String },
    Io { path: PathBuf },
    Serialize,
    Util,
}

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

pub fn run(command: Hdf5Command) -> ErResult<(), Hdf5Error> {
    let root = util::repo_root().er(Hdf5Error::util)?;
    let manifest_path = root.join(MANIFEST_REL);
    let text =
        fs::read_to_string(&manifest_path).er(|| Hdf5Error::read_manifest(&manifest_path))?;
    let manifest: Manifest =
        toml::from_str(&text).er(|| Hdf5Error::parse_manifest(&manifest_path))?;

    let mut entries: Vec<(String, SeriesEntry)> = Vec::with_capacity(manifest.series.len());
    for (key, value) in manifest.series {
        let entry: SeriesEntry = value
            .try_into()
            .er(|| Hdf5Error::parse_manifest(&manifest_path))?;
        entries.push((key, entry));
    }

    match command {
        Hdf5Command::List { json } => {
            let versions: Vec<&str> = entries.iter().map(|(_, e)| e.version.as_str()).collect();
            if json {
                let encoded = serde_json::to_string(&versions).er(Hdf5Error::serialize)?;
                println!("{encoded}");
            } else {
                for version in versions {
                    println!("{version}");
                }
            }
            Ok(())
        }
        Hdf5Command::Feature { version } => {
            let entry = resolve_entry(&entries, &version)?;
            println!("{}", entry.feature);
            Ok(())
        }
        Hdf5Command::Env { version } => {
            let entry = resolve_entry(&entries, &version)?;
            let prefix = root.join("tmp").join("hdf5").join(&entry.version);
            if !has_h5dump(&prefix) {
                return Err(Hdf5Error::not_installed(&prefix, &entry.version).into());
            }
            for line in exports(&prefix, env::consts::OS) {
                println!("{line}");
            }
            Ok(())
        }
        Hdf5Command::Install { version } => {
            let entry = resolve_entry(&entries, &version)?;
            let prefix = root.join("tmp").join("hdf5").join(&entry.version);
            install(&prefix, &manifest.devtools, entry)?;
            println!("==> HDF5 {} under {}", entry.version, prefix.display());
            Ok(())
        }
    }
}

fn resolve_entry<'a>(
    entries: &'a [(String, SeriesEntry)],
    version: &str,
) -> ErResult<&'a SeriesEntry, Hdf5Error> {
    entries
        .iter()
        .find(|(key, entry)| version == key || version == entry.version)
        .map(|(_, entry)| entry)
        .ok_or_else(|| Hdf5Error::unknown_version(version).into())
}

fn host_target(os: &str, arch: &str) -> ErResult<&'static str, Hdf5Error> {
    match (os, arch) {
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("windows", "x86_64") => Ok("x86_64-pc-windows-msvc"),
        _ => Err(Hdf5Error::unsupported_host(
            os,
            format!("{arch}; supported targets: {SUPPORTED_TARGETS}"),
        )
        .into()),
    }
}

fn has_h5dump(prefix: &Path) -> bool {
    let bin = prefix.join("bin");
    bin.join("h5dump").is_file() || bin.join("h5dump.exe").is_file()
}

fn install(
    prefix: &Path,
    devtools: &DevtoolsConfig,
    entry: &SeriesEntry,
) -> ErResult<(), Hdf5Error> {
    let target = host_target(env::consts::OS, env::consts::ARCH)?;
    let sha256 = entry
        .sha256
        .get(target)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Hdf5Error::missing_sha256(&entry.version, target))?;

    let stamp = prefix.join(STAMP_FILE);
    if stamp.is_file()
        && fs::read_to_string(&stamp)
            .map(|s| s.trim() == sha256)
            .unwrap_or(false)
        && has_h5dump(prefix)
    {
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
        .er(|| Hdf5Error::io(env::temp_dir()))?;
    let archive_path = tmp_dir.path().join(&archive_name);

    println!("==> downloading {archive_name}");
    let _ = io::stdout().flush();
    util::download_and_verify(&url, &archive_name, sha256, &archive_path).er(Hdf5Error::util)?;

    println!("==> extracting {archive_name}");
    let _ = io::stdout().flush();
    if prefix.exists() {
        fs::remove_dir_all(prefix).er(|| Hdf5Error::io(prefix))?;
    }
    fs::create_dir_all(prefix).er(|| Hdf5Error::io(prefix))?;
    util::extract_tar_gz(&archive_path, prefix).er(Hdf5Error::util)?;

    if !has_h5dump(prefix) {
        return Err(Hdf5Error::missing_h5dump(archive_name).into());
    }
    fs::write(&stamp, format!("{sha256}\n")).er(|| Hdf5Error::io(&stamp))?;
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
