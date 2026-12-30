use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use er::{Er, ErContextExt as _, ErResult};
use flate2::read::GzDecoder;
use sha2::{Digest as _, Sha256};

pub const REPRODUCIBLE_DIFF: &[&str] = &[
    "-c",
    "core.attributesFile=",
    "-c",
    "core.quotePath=false",
    "diff",
    "--diff-algorithm=myers",
    "--indent-heuristic",
    "--inter-hunk-context=0",
    "--find-renames",
    "-l0",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

#[derive(Clone, Eq, Er, PartialEq)]
pub enum UtilError {
    RepoRoot {
        detail: String,
    },
    Download {
        url: String,
        detail: String,
    },
    ChecksumMismatch {
        archive: String,
        actual: String,
        expected: String,
    },
    Extract {
        archive: PathBuf,
        detail: String,
    },
    Io {
        path: PathBuf,
    },
}

/// Locate the repository root via `git rev-parse --show-toplevel`, falling back to
/// walking up from the current directory for `scripts/hdf5-releases.toml` or `.vale.ini`.
pub fn repo_root() -> ErResult<PathBuf, UtilError> {
    if let Ok(output) = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        && output.status.success()
    {
        let top = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !top.is_empty() {
            return Ok(PathBuf::from(top));
        }
    }

    let cwd = env::current_dir()
        .map_err(|e| UtilError::repo_root(format!("failed to determine current directory: {e}")))?;
    for dir in cwd.ancestors() {
        if dir.join("scripts").join("hdf5-releases.toml").is_file()
            || dir.join(".vale.ini").is_file()
        {
            return Ok(dir.to_path_buf());
        }
    }

    Err(UtilError::repo_root("not inside a git repository or hdf5-pure checkout").into())
}

/// Fetch `url` with `curl`, returning `Ok(None)` on HTTP 404 and `Ok(Some(body))` on 2xx.
pub fn http_get_optional(url: &str, user_agent: &str) -> ErResult<Option<String>, UtilError> {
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
        .map_err(|e| UtilError::download(url, format!("failed to run curl: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("curl exited with {}", output.status)
        } else {
            stderr
        };
        return Err(UtilError::download(url, detail).into());
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let (body, code_str) = text
        .rsplit_once('\n')
        .ok_or_else(|| UtilError::download(url, "missing HTTP status from curl"))?;
    let status: u16 = code_str
        .trim()
        .parse()
        .map_err(|_| UtilError::download(url, format!("invalid HTTP status '{code_str}'")))?;

    if status == 404 {
        Ok(None)
    } else if (200..300).contains(&status) {
        Ok(Some(body.to_owned()))
    } else {
        Err(UtilError::download(url, format!("HTTP {status}")).into())
    }
}

/// Download `url` to `dest` with `curl` and verify its SHA-256 digest before returning.
pub fn download_and_verify(
    url: &str,
    archive_name: &str,
    expected_sha256: &str,
    dest: &Path,
) -> ErResult<(), UtilError> {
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
        .map_err(|e| UtilError::download(url, format!("failed to run curl: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("curl exited with {}", output.status)
        } else {
            stderr
        };
        return Err(UtilError::download(url, detail).into());
    }

    let actual = sha256_file(dest)?;
    if actual != expected_sha256 {
        let _ = fs::remove_file(dest);
        return Err(UtilError::checksum_mismatch(archive_name, actual, expected_sha256).into());
    }
    Ok(())
}

pub fn sha256_file(path: &Path) -> ErResult<String, UtilError> {
    let mut file = File::open(path).er(|| UtilError::io(path))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).er(|| UtilError::io(path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Safely extract a `.tar.gz` archive into `dest`, preserving permissions and safe relative symlinks.
pub fn extract_tar_gz(archive: &Path, dest: &Path) -> ErResult<(), UtilError> {
    let file = File::open(archive).er(|| UtilError::io(archive))?;
    let decoder = GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    tar.set_preserve_permissions(true);

    let entries = tar
        .entries()
        .map_err(|e| UtilError::extract(archive, format!("failed to read tar entries: {e}")))?;
    for entry in entries {
        let mut entry = entry
            .map_err(|e| UtilError::extract(archive, format!("failed to read tar entry: {e}")))?;
        entry
            .unpack_in(dest)
            .map_err(|e| UtilError::extract(archive, format!("failed to extract entry: {e}")))?;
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
