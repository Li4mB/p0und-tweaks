//! The one place a child PowerShell is started.
//!
//! Safety rules, shared by every caller:
//!
//! * The program is Windows PowerShell 5.1 at an absolute path under
//!   `%SystemRoot%` (never found through `PATH`).
//! * The script text is a FIXED string chosen by the caller (a `const`); this
//!   module never builds script text. Data reaches the script only through
//!   environment variables (`$env:NAME`), which involve no quoting at all.
//! * No profile, no window, no console input (stdin is null).
//! * stdout and stderr are read on their own threads (a full pipe can never
//!   block the child) and capped at [`MAX_OUTPUT_BYTES`] each.
//! * After `limit` the spawned child, and only that child, is ended with
//!   `Child::kill`.

use std::io::{self, Read};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// `CREATE_NO_WINDOW`.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Output beyond this many bytes (per stream) is dropped.
pub const MAX_OUTPUT_BYTES: u64 = 64 * 1024;

/// What a finished script printed and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsOutput {
    /// Exit code (`None` if the system gave none).
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl PsOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Why a script produced no [`PsOutput`].
#[derive(Debug)]
pub enum PsError {
    /// The system directory could not be found, so PowerShell cannot be located.
    NoSystemRoot,
    /// The process could not be started.
    Spawn(io::Error),
    /// It ran past the limit and was ended.
    TimedOut,
}

/// Absolute path of Windows PowerShell, from the system directory
/// (`GetSystemDirectoryW`, not the environment).
pub fn powershell_exe() -> Option<PathBuf> {
    let dir = crate::paths::system_directory().ok()?;
    Some(
        dir.join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe"),
    )
}

/// The fixed argument list for a script: no profile, no prompts, the script
/// as one `-Command` argument.
pub fn command_args(script: &str) -> [&str; 4] {
    ["-NoProfile", "-NonInteractive", "-Command", script]
}

/// Keep the first [`MAX_OUTPUT_BYTES`] of `r` and read (and discard) the
/// rest, so a chatty child can never fill the pipe and block until the
/// timeout.
fn collect_capped<R: Read>(mut r: R) -> String {
    let mut bytes = Vec::new();
    let _ = r.by_ref().take(MAX_OUTPUT_BYTES).read_to_end(&mut bytes);
    let _ = io::copy(&mut r, &mut io::sink());
    String::from_utf8_lossy(&bytes).into_owned()
}

fn drain<R: Read + Send + 'static>(r: R) -> JoinHandle<String> {
    std::thread::spawn(move || collect_capped(r))
}

/// Run `script` (fixed text) with `env` set for the child, waiting at most
/// `limit`.
pub fn run_script(
    script: &str,
    env: &[(&str, &str)],
    limit: Duration,
) -> Result<PsOutput, PsError> {
    let exe = powershell_exe().ok_or(PsError::NoSystemRoot)?;
    let mut cmd = Command::new(exe);
    cmd.args(command_args(script));
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(PsError::Spawn)?;
    let out = child.stdout.take().map(drain);
    let err = child.stderr.take().map(drain);
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                // The spawned child only: nothing else is ever ended here.
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = out.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err.and_then(|h| h.join().ok()).unwrap_or_default();
    match status {
        Some(st) => Ok(PsOutput {
            code: st.code(),
            stdout,
            stderr,
        }),
        None => Err(PsError::TimedOut),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_fixed_and_carry_the_script_as_one_argument() {
        let a = command_args("Write-Output 'a b'; exit 3");
        assert_eq!(a[0], "-NoProfile");
        assert_eq!(a[1], "-NonInteractive");
        assert_eq!(a[2], "-Command");
        assert_eq!(a[3], "Write-Output 'a b'; exit 3");
        assert_eq!(a.len(), 4);
    }

    #[test]
    fn the_program_path_is_absolute_under_the_system_directory() {
        if let Some(p) = powershell_exe() {
            assert!(p.is_absolute(), "{p:?}");
            assert!(p
                .to_string_lossy()
                .to_lowercase()
                .ends_with(r"system32\windowspowershell\v1.0\powershell.exe"));
        }
    }

    /// A reader that yields `total` bytes of `b'x'` and counts what was read.
    struct Chatty {
        left: u64,
        read: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl Read for Chatty {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = (buf.len() as u64).min(self.left) as usize;
            buf[..n].fill(b'x');
            self.left -= n as u64;
            self.read
                .fetch_add(n as u64, std::sync::atomic::Ordering::SeqCst);
            Ok(n)
        }
    }

    #[test]
    fn output_is_capped_but_the_whole_stream_is_consumed() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;
        let total = 5 * MAX_OUTPUT_BYTES + 123;
        let read = Arc::new(AtomicU64::new(0));
        let text = drain(Chatty {
            left: total,
            read: read.clone(),
        })
        .join()
        .unwrap();
        assert_eq!(text.len() as u64, MAX_OUTPUT_BYTES);
        // Everything the child wrote was read, so it can never block on a
        // full pipe.
        assert_eq!(read.load(Ordering::SeqCst), total);
        // Short output is returned whole.
        let short = collect_capped(&b"hello"[..]);
        assert_eq!(short, "hello");
    }

    #[test]
    fn success_means_exit_code_zero() {
        let mk = |code| PsOutput {
            code,
            stdout: String::new(),
            stderr: String::new(),
        };
        assert!(mk(Some(0)).success());
        assert!(!mk(Some(1)).success());
        assert!(!mk(None).success());
    }
}
