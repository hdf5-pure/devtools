use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use er::{Er, ErContextExt as _, ErResult};
use wait_timeout::ChildExt as _;

#[derive(Clone, Eq, Er, PartialEq)]
pub enum ProcessError {
    Spawn { program: PathBuf },
    Wait { program: PathBuf },
}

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

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProbeExec<T> {
    Output(T),
    Failed(String),
    TimedOut {
        timeout_seconds: u64,
        detail: String,
    },
}

impl<T> ProbeExec<T> {
    pub fn into_result(self) -> Result<T, String> {
        match self {
            Self::Output(v) => Ok(v),
            Self::Failed(msg) => Err(msg),
            Self::TimedOut {
                timeout_seconds,
                detail,
            } => {
                if detail.is_empty() {
                    Err(format!("timed out after {timeout_seconds}s"))
                } else {
                    Err(format!("timed out after {timeout_seconds}s: {detail}"))
                }
            }
        }
    }
}

pub fn run_bounded_command<S: AsRef<OsStr>>(
    program: &Path,
    args: &[S],
    bounds: ProcessBounds,
) -> ErResult<ProbeExec<Vec<u8>>, ProcessError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    configure_rlimit_as(&mut cmd, bounds.virtual_memory_kib);

    let mut child = cmd.spawn().er(|| ProcessError::spawn(program))?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_reader = thread::spawn(move || read_pipe(stdout_pipe.as_mut()));
    let err_reader = thread::spawn(move || read_pipe(stderr_pipe.as_mut()));

    let timeout = Duration::from_secs(bounds.timeout_seconds);
    let status = match child
        .wait_timeout(timeout)
        .er(|| ProcessError::wait(program))?
    {
        Some(status) => Some(status),
        None => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    let detail = String::from_utf8_lossy(&stderr).trim().to_owned();

    match status {
        None => Ok(ProbeExec::TimedOut {
            timeout_seconds: bounds.timeout_seconds,
            detail,
        }),
        Some(s) if s.success() => Ok(ProbeExec::Output(stdout)),
        Some(s) => Ok(ProbeExec::Failed(format_exit_failure(s, &detail))),
    }
}

fn read_pipe(pipe: Option<&mut impl std::io::Read>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(p) = pipe {
        let _ = p.read_to_end(&mut buf);
    }
    buf
}

fn format_exit_failure(status: ExitStatus, stderr: &str) -> String {
    let base = match status.code() {
        Some(code) => format!("exited with status {code}"),
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt as _;
                match status.signal() {
                    Some(sig) => format!("killed by signal {sig}"),
                    None => "terminated abnormally".to_owned(),
                }
            }
            #[cfg(not(unix))]
            {
                "terminated abnormally".to_owned()
            }
        }
    };
    if stderr.is_empty() {
        base
    } else {
        format!("{base}: {stderr}")
    }
}

#[cfg(target_os = "linux")]
fn configure_rlimit_as(cmd: &mut Command, virtual_memory_kib: u64) {
    use std::io;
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
    use super::*;

    #[test]
    fn enforces_timeout_and_returns_stdout() {
        let ok = run_bounded_command(
            Path::new("/bin/sh"),
            &["-c", "printf hello"],
            ProcessBounds::default(),
        )
        .unwrap_or_else(|e| panic!("{}", e.er_report()));
        assert_eq!(ok, ProbeExec::Output(b"hello".to_vec()));

        let timed_out = run_bounded_command(
            Path::new("/bin/sh"),
            &["-c", "exec sleep 5"],
            ProcessBounds {
                timeout_seconds: 1,
                virtual_memory_kib: 1_048_576,
            },
        )
        .unwrap_or_else(|e| panic!("{}", e.er_report()));
        assert!(matches!(
            timed_out,
            ProbeExec::TimedOut {
                timeout_seconds: 1,
                ..
            }
        ));
    }
}
