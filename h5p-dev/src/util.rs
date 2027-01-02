use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, ExitStatus, Output};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use er::{Er, ErContextExt as _, ErResult, ErResultSaveExt as _, er_bail, er_until_ok};
use flate2::read::GzDecoder;
use regex::Regex;
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};

use crate::git;

#[derive(Er)]
pub struct RepoRootError;

/// Locate the repository root via `git rev-parse --show-toplevel`, falling back to
/// walking up from the current directory for `.config/hdf5-releases.toml` or `.vale.ini`.
pub fn repo_root() -> ErResult<PathBuf, RepoRootError> {
    let (root, _git_error) = er_until_ok!((), [git::toplevel(), marked_root()])?;
    Ok(root)
}

#[derive(Er)]
pub struct MarkedRootError {
    pub msg: &'static str,
}

fn marked_root() -> ErResult<PathBuf, MarkedRootError> {
    let cwd = env::current_dir().er("no current directory")?;

    cwd.ancestors()
        .find(|dir| {
            dir.join(".config").join("hdf5-releases.toml").is_file()
                || dir.join(".vale.ini").is_file()
        })
        .map(Path::to_path_buf)
        .er("no .config/hdf5-releases.toml or .vale.ini found")
}

pub fn owned_args(args: &[&str]) -> Vec<String> {
    args.iter().map(|&arg| arg.to_owned()).collect()
}

#[derive(Er)]
pub struct WriteStdinError;

pub fn write_stdin(stdin: Option<ChildStdin>, text: &str) -> ErResult<(), WriteStdinError> {
    let mut stdin = stdin.er(())?;
    stdin.write_all(text.as_bytes()).er(())
}

#[derive(Er)]
#[er(fmt_display = "{status}")]
pub struct ExitError {
    pub status: ExitStatus,
}

pub fn check_status(status: ExitStatus) -> ErResult<(), ExitError> {
    if !status.success() {
        er_bail!(status);
    }

    Ok(())
}

pub fn check_output(output: &Output) -> ErResult<(), ExitError> {
    check_status(output.status).er_save("stderr", || stderr(output))
}

pub fn parse_json<T: DeserializeOwned>(output: &Output) -> ErResult<T, serde_json::Error> {
    serde_json::from_slice(&output.stdout).er_save("stderr", || stderr(output))
}

pub fn stderr(output: &Output) -> Option<String> {
    let text = String::from_utf8_lossy(&output.stderr);
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[derive(Er)]
pub struct HttpGetError {
    pub url: String,
    pub msg: &'static str,
    #[er(default)]
    pub status: Option<u16>,
}

/// Fetch `url` with `curl`, returning `Ok(None)` on HTTP 404 and `Ok(Some(body))` on 2xx.
pub fn http_get_optional(url: &str, user_agent: &str) -> ErResult<Option<String>, HttpGetError> {
    let output = Command::new("curl")
        .args([
            "-sS",
            "-L",
            "--retry",
            "3",
            "--retry-delay",
            "1",
            "--connect-timeout",
            "20",
            "--max-time",
            "30",
            "-A",
            user_agent,
            "-w",
            "\n%{http_code}",
            url,
        ])
        .output()
        .er((url, "run curl"))?;
    check_output(&output).er((url, "curl failed"))?;

    let text = String::from_utf8_lossy(&output.stdout);
    let (body, code_str) = text.rsplit_once('\n').er((url, "missing HTTP status"))?;
    let status: u16 = code_str.trim().parse().er((url, "invalid HTTP status"))?;

    if status == 404 {
        Ok(None)
    } else if (200..300).contains(&status) {
        Ok(Some(body.to_owned()))
    } else {
        er_bail!((url, "unexpected HTTP status", status));
    }
}

#[derive(Er)]
pub struct ChecksumError {
    pub archive: String,
    pub actual: String,
    pub expected: String,
}

#[derive(Er)]
pub struct DownloadError {
    pub url: String,
    pub msg: &'static str,
}

/// Download `url` to `dest` with `curl` and verify its SHA-256 digest before returning.
pub fn download_and_verify(
    url: &str,
    archive_name: &str,
    expected_sha256: &str,
    dest: &Path,
) -> ErResult<(), DownloadError> {
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--retry",
            "3",
            "--retry-delay",
            "1",
            "--connect-timeout",
            "30",
            "--max-time",
            "180",
            "-A",
            "h5p-dev",
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .output()
        .er((url, "run curl"))?;
    check_output(&output).er((url, "curl failed"))?;

    let actual = sha256_file(dest).er((url, "hash download"))?;
    if actual != expected_sha256 {
        let mismatch = ChecksumError::new(archive_name, actual, expected_sha256);
        er_bail!((url, "wrong checksum"), [mismatch, fs::remove_file(dest)]);
    }

    Ok(())
}

#[derive(Er)]
pub struct Sha256FileError {
    pub path: PathBuf,
}

pub fn sha256_file(path: &Path) -> ErResult<String, Sha256FileError> {
    let mut file = File::open(path).er(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).er(path)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(hex, "{byte:02x}").er(path)?;
    }

    Ok(hex)
}

#[derive(Er)]
pub struct ExtractError {
    pub archive: PathBuf,
    pub msg: &'static str,
}

/// Safely extract a `.tar.gz` archive into `dest`, preserving permissions and safe relative symlinks.
pub fn extract_tar_gz(archive: &Path, dest: &Path) -> ErResult<(), ExtractError> {
    let file = File::open(archive).er((archive, "open"))?;
    let decoder = GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    tar.set_preserve_permissions(true);

    let entries = tar.entries().er((archive, "read entries"))?;
    for entry in entries {
        let mut entry = entry.er((archive, "read entry"))?;
        entry.unpack_in(dest).er((archive, "extract entry"))?;
    }

    Ok(())
}

/// Find an executable by name on `PATH`.
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let with_exe = dir.join(format!("{name}.exe"));
            if with_exe.is_file() {
                return Some(with_exe);
            }
        }
    }
    None
}

#[derive(Er)]
pub struct ReportedVersionError {
    pub binary: PathBuf,
    pub msg: &'static str,
}

pub fn reported_version(binary: &Path, args: &[&str]) -> ErResult<String, ReportedVersionError> {
    let output = Command::new(binary)
        .args(args)
        .output()
        .er((binary, "start"))?;
    check_output(&output).er((binary, "version check failed"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    normalize_version(&stdout)
        .er((binary, "missing version"))
        .er_save("stdout", || stdout.trim())
}

fn normalize_version(output: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\d+(?:\.\d+)+").expect("valid regex"));
    re.find(output).map(|m| m.as_str().to_owned())
}

/// Current UTC date formatted as `YYYY-MM-DD`.
pub fn today_utc_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_read_from_the_first_dotted_number() {
        assert_eq!(
            normalize_version("cargo-mutants 27.1.0\n").as_deref(),
            Some("27.1.0")
        );
        assert_eq!(normalize_version("nothing"), None);
    }
}
