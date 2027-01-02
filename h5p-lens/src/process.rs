use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, ScopedJoinHandle};
use std::time::Duration;

use er::{Er, ErContextExt as _, ErPanicExt as _, ErResult, ErResultSaveExt as _, er_all, er_bail};
use serde::de::DeserializeOwned;
use wait_timeout::ChildExt as _;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessBounds {
    pub timeout_seconds: u64,
    pub virtual_memory_kib: u64,
}

impl Default for ProcessBounds {
    fn default() -> Self {
        Self {
            timeout_seconds: 5,
            virtual_memory_kib: 1_048_576,
        }
    }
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

#[derive(Er)]
pub enum RunBoundedError {
    Fail { program: PathBuf },
    Json { program: PathBuf },
    Spawn { program: PathBuf },
    Timeout { program: PathBuf, seconds: u64 },
    Wait { program: PathBuf },
}

pub fn run_bounded_json<T: DeserializeOwned>(
    program: &Path,
    args: &[impl AsRef<OsStr>],
    bounds: ProcessBounds,
) -> ErResult<T, RunBoundedError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    configure_rlimit_as(&mut cmd, bounds.virtual_memory_kib);

    let mut child = cmd.spawn().er(|| RunBoundedError::spawn(program))?;

    let fail = || RunBoundedError::fail(program);

    let mut stdout_pipe = child.stdout.take().er(fail)?;
    let mut stderr_pipe = child.stderr.take().er(fail)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();

    let result = thread::scope(|scope| -> ErResult<(), RunBoundedError> {
        let out = scope.spawn(|| stdout_pipe.read_to_end(&mut stdout));
        let err = scope.spawn(|| stderr_pipe.read_to_end(&mut stderr));

        let status = child.wait_timeout(Duration::from_secs(bounds.timeout_seconds));
        let cleanup = match status {
            Ok(Some(_)) => Ok(()),
            Ok(None) | Err(_) => stop_child(&mut child),
        };

        let out = join_reader(out, "stdout");
        let err = join_reader(err, "stderr");
        match status {
            Ok(Some(status)) => {
                er_all!(fail, [check_status(status), out, err])?;
                Ok(())
            }
            Ok(None) => er_bail!(
                RunBoundedError::timeout(program, bounds.timeout_seconds),
                [cleanup, out, err]
            ),
            Err(error) => er_bail!(RunBoundedError::wait(program), [error, cleanup, out, err]),
        }
    });

    result
        .and_then(|()| serde_json::from_slice(&stdout).er(|| RunBoundedError::json(program)))
        .er_save("stderr", || {
            let text = String::from_utf8_lossy(&stderr);
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        })
}

#[derive(Er)]
pub struct JoinReaderError {
    pub stream: &'static str,
}

fn join_reader(
    reader: ScopedJoinHandle<'_, io::Result<usize>>,
    stream: &'static str,
) -> ErResult<usize, JoinReaderError> {
    reader.join().er_panic(stream)?.er(stream)
}

#[derive(Er)]
pub struct StopChildError;

fn stop_child(child: &mut Child) -> ErResult<(), StopChildError> {
    er_all!((), [child.kill(), child.wait()])?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn configure_rlimit_as(cmd: &mut Command, virtual_memory_kib: u64) {
    use std::os::unix::process::CommandExt as _;

    let requested = virtual_memory_kib.saturating_mul(1024);
    // SAFETY: `pre_exec` calls only async-signal-safe `getrlimit` and `setrlimit`.
    unsafe {
        cmd.pre_exec(move || {
            let mut cur = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_AS, &raw mut cur) != 0 {
                return Err(io::Error::last_os_error());
            }
            let target = requested.min(cur.rlim_max);
            let limit = libc::rlimit {
                rlim_cur: target,
                rlim_max: cur.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &raw const limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use er::{ErTest, er_assert_err};

    use super::*;

    #[test]
    fn decodes_json_and_enforces_timeout() -> ErTest {
        let value: u32 = run_bounded_json(
            Path::new("/bin/sh"),
            &["-c", "printf 42"],
            ProcessBounds::default(),
        )?;
        assert_eq!(value, 42);

        let timed_out = run_bounded_json::<()>(
            Path::new("/bin/sh"),
            &["-c", "exec sleep 5"],
            ProcessBounds {
                timeout_seconds: 1,
                virtual_memory_kib: 1_048_576,
            },
        );
        er_assert_err!(timed_out, RunBoundedError::Timeout { .. });

        Ok(())
    }
}
