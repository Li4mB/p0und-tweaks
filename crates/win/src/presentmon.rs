//! Wrapper around Intel's PresentMon console tool.
//!
//! p0und measures frame times by running PresentMon as its own child process.
//! PresentMon watches the game through ETW; this app never opens a handle to
//! a game or anti-cheat process. The user places the console exe in
//! `%LOCALAPPDATA%\p0und\tools\` themselves, nothing is downloaded.
//!
//! # Flag names are probed, not assumed
//!
//! The flag names below were written from knowledge of PresentMon 1.x
//! (single dash, for example `-process_name`) and PresentMon 2.x (double dash,
//! for example `--process_name`). No PresentMon was available when this was
//! written, so [`PresentMon::capture`] first asks the exe for its help text,
//! decides the spelling with [`detect_flag_style`] and refuses to guess when
//! the text matches neither. The first real verification of these flags is the
//! run sheet `docs/run-sheets/presentmon-capture.md`; if a flag turns out to
//! be wrong, the child's stderr is part of the error shown to the user.
//!
//! Everything that builds a command line is pure and tested; the child is
//! started without a shell, with every argument as its own argv item.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::paths::local_data_dir;

/// How long `--help` may take before the probe gives up.
const HELP_TIMEOUT: Duration = Duration::from_secs(10);
/// Time allowed on top of the requested capture length before the child is
/// killed (ETW session start-up, shutdown and writing the file).
const CAPTURE_GRACE: Duration = Duration::from_secs(45);
/// Longest capture accepted; matches the bench limit with some headroom.
const MAX_SECONDS: u32 = 3600;
/// How much child output is kept in an error message.
const MAX_ERROR_TEXT: usize = 2000;

/// Which flag spelling an installed PresentMon uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagStyle {
    /// PresentMon 1.x: `-process_name`.
    SingleDash,
    /// PresentMon 2.x console: `--process_name`.
    DoubleDash,
}

#[derive(Debug, thiserror::Error)]
pub enum PresentMonError {
    #[error("could not run PresentMon: {0}")]
    Io(#[from] io::Error),
    #[error(
        "this PresentMon does not list the options p0und needs (process_name, timed, \
         terminate_after_timed, output_file); use PresentMon 1.x or 2.x console"
    )]
    UnsupportedVersion,
    #[error("invalid capture request: {0}")]
    InvalidArgument(String),
    #[error(
        "PresentMon needs an elevated terminal or membership in the Performance Log Users group"
    )]
    NeedsElevation,
    #[error("PresentMon exited with {}: {stderr}", code_text(*.code))]
    Failed { code: Option<i32>, stderr: String },
    #[error("PresentMon did not finish within {waited_secs} s and was stopped")]
    Timeout { waited_secs: u64 },
    #[error(
        "no frames captured: is the game running and presenting? If PresentMon was not started \
         elevated it may have exited early; try an elevated terminal or add yourself to the \
         Performance Log Users group."
    )]
    NoData,
    /// Like [`PresentMonError::NoData`], but PresentMon exited cleanly in less
    /// than half the requested time, which points at it having restarted
    /// itself elevated (PresentMon 1.x does that) or quit for another reason.
    #[error(
        "no frames captured: is the game running and presenting? If PresentMon was not started \
         elevated it may have exited early; try an elevated terminal or add yourself to the \
         Performance Log Users group. PresentMon exited after {exited_after_secs} s although a \
         capture of {requested_secs} s was requested."
    )]
    NoDataEarlyExit {
        exited_after_secs: u64,
        requested_secs: u32,
    },
}

fn code_text(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("code {c}"),
        None => "no exit code".to_string(),
    }
}

/// An installed PresentMon console exe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentMon {
    pub exe: PathBuf,
}

impl PresentMon {
    /// The newest PresentMon console exe in `%LOCALAPPDATA%\p0und\tools`.
    pub fn locate() -> Option<PresentMon> {
        locate().map(|exe| PresentMon { exe })
    }

    /// Runs the exe's help (`--help`, then `-help`, then `-?` if the earlier
    /// ones print nothing) and returns stdout and stderr text.
    fn probe_help(&self) -> io::Result<String> {
        for flag in ["--help", "-help", "-?"] {
            let run = run_with_timeout(&self.exe, &[flag.to_string()], HELP_TIMEOUT)?;
            let text = format!("{}\n{}", run.stdout, run.stderr);
            if !text.trim().is_empty() {
                return Ok(text);
            }
        }
        Ok(String::new())
    }

    /// Captures `seconds` of frames of `process_name` (for example
    /// `FortniteClient-Win64-Shipping.exe`) into `out_csv`.
    ///
    /// Probes the help text, builds the arguments with [`capture_args`], runs
    /// the exe and waits up to `seconds + 45` s. On timeout the child (our own
    /// process) is killed; the next run's `stop_existing_session` flag clears
    /// any trace session left behind. A pre-existing `out_csv` is removed
    /// first so stale data can never pass for a new capture.
    pub fn capture(
        &self,
        process_name: &str,
        seconds: u32,
        out_csv: &Path,
    ) -> Result<(), PresentMonError> {
        self.capture_with_grace(process_name, seconds, out_csv, CAPTURE_GRACE)
    }

    fn capture_with_grace(
        &self,
        process_name: &str,
        seconds: u32,
        out_csv: &Path,
        grace: Duration,
    ) -> Result<(), PresentMonError> {
        validate_process_name(process_name)?;
        if seconds == 0 || seconds > MAX_SECONDS {
            return Err(PresentMonError::InvalidArgument(format!(
                "capture length {seconds} s is outside 1..={MAX_SECONDS}"
            )));
        }
        if out_csv.to_str().is_none() {
            return Err(PresentMonError::InvalidArgument(
                "the output path is not valid Unicode".to_string(),
            ));
        }

        let style = detect_flag_style(&self.probe_help()?)?;
        let args = capture_args(style, process_name, seconds, out_csv);

        match std::fs::remove_file(out_csv) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let timeout = Duration::from_secs(u64::from(seconds)) + grace;
        let started = Instant::now();
        let run = run_with_timeout(&self.exe, &args, timeout)?;
        let elapsed = started.elapsed();
        // No status means the deadline passed and the child was killed.
        let Some(status) = run.status else {
            return Err(PresentMonError::Timeout {
                waited_secs: timeout.as_secs(),
            });
        };
        if !status.success() {
            if is_access_denied(status.code(), &run.stderr) {
                return Err(PresentMonError::NeedsElevation);
            }
            let text = if run.stderr.trim().is_empty() {
                run.stdout
            } else {
                run.stderr
            };
            return Err(PresentMonError::Failed {
                code: status.code(),
                stderr: tail(text.trim(), MAX_ERROR_TEXT),
            });
        }
        match std::fs::metadata(out_csv) {
            Ok(m) if m.len() > 0 => Ok(()),
            _ if exited_early(elapsed, seconds) => Err(PresentMonError::NoDataEarlyExit {
                exited_after_secs: elapsed.as_secs(),
                requested_secs: seconds,
            }),
            _ => Err(PresentMonError::NoData),
        }
    }
}

/// The newest-modified `PresentMon*.exe` console exe in
/// `%LOCALAPPDATA%\p0und\tools` (or under `P0UND_DATA_DIR`). Never downloads.
pub fn locate() -> Option<PathBuf> {
    locate_in(&local_data_dir().ok()?.join("tools"))
}

/// Whether `file_name` looks like a PresentMon console exe.
///
/// Case-insensitive `PresentMon*.exe`, except names containing `Overlay` or
/// `Service`: the release also ships a GUI overlay and a background service
/// that are not the command-line capture tool.
fn is_console_exe_name(file_name: &str) -> bool {
    let n = file_name.to_ascii_lowercase();
    n.starts_with("presentmon")
        && n.ends_with(".exe")
        && !n.contains("overlay")
        && !n.contains("service")
}

fn locate_in(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(is_console_exe_name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        // Newest wins; equal times fall back to the larger path so the choice
        // does not depend on directory order.
        let path = entry.path();
        if best
            .as_ref()
            .is_none_or(|(t, p)| (modified, &path) > (*t, p))
        {
            best = Some((modified, path));
        }
    }
    best.map(|(_, p)| p)
}

/// A plain exe file name: what PresentMon's process filter wants, and nothing
/// that could be read as a path or as another option.
fn validate_process_name(name: &str) -> Result<(), PresentMonError> {
    let bad = |why: &str| {
        Err(PresentMonError::InvalidArgument(format!(
            "process name {name:?} {why}"
        )))
    };
    if name.is_empty() || name.len() > 255 {
        return bad("must be 1 to 255 characters");
    }
    if name.starts_with('-') {
        return bad("must not start with '-'");
    }
    if name
        .chars()
        .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
    {
        return bad("must be a plain file name without path separators");
    }
    if !name.to_ascii_lowercase().ends_with(".exe") || name.len() == 4 {
        return bad("must end with .exe");
    }
    Ok(())
}

/// Whether lower-case `text` lists the option `name` with exactly `dashes`
/// in front: not preceded by another `-` and not followed by more name
/// characters (so `--timed` does not match `--timed_x` or `---timed`).
fn has_flag(text: &str, dashes: &str, name: &str) -> bool {
    let needle = format!("{dashes}{name}");
    text.match_indices(&needle).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + needle.len()..].chars().next();
        before != Some('-') && !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Chooses the flag spelling from PresentMon's help text.
///
/// `DoubleDash` when the text lists `--process_name`, `--terminate_after_timed`,
/// `--timed` and `--output_file`; `SingleDash` when it lists the same four with
/// one dash; anything else is [`PresentMonError::UnsupportedVersion`].
pub fn detect_flag_style(help_text: &str) -> Result<FlagStyle, PresentMonError> {
    let text = help_text.to_ascii_lowercase();
    let lists_all = |dashes: &str| {
        [
            "process_name",
            "terminate_after_timed",
            "timed",
            "output_file",
        ]
        .iter()
        .all(|name| has_flag(&text, dashes, name))
    };
    if lists_all("--") {
        Ok(FlagStyle::DoubleDash)
    } else if lists_all("-") {
        Ok(FlagStyle::SingleDash)
    } else {
        Err(PresentMonError::UnsupportedVersion)
    }
}

/// Arguments for a timed capture of `process_name` into `out_csv`.
///
/// Process filter, a timed capture of `seconds` that ends the program when
/// done, the output file, no live console statistics, and
/// `stop_existing_session` so a trace session left over from an earlier crash
/// does not block the start. Each value is its own item; nothing is quoted or
/// joined because no shell is involved.
pub fn capture_args(
    style: FlagStyle,
    process_name: &str,
    seconds: u32,
    out_csv: &Path,
) -> Vec<String> {
    let (dashes, no_console) = match style {
        FlagStyle::DoubleDash => ("--", "no_console_stats"),
        // 1.x calls the same switch `no_top` (no live process list).
        FlagStyle::SingleDash => ("-", "no_top"),
    };
    let flag = |name: &str| format!("{dashes}{name}");
    vec![
        flag("process_name"),
        process_name.to_string(),
        flag("timed"),
        seconds.to_string(),
        flag("terminate_after_timed"),
        flag("output_file"),
        out_csv.to_string_lossy().into_owned(),
        flag("stop_existing_session"),
        flag(no_console),
    ]
}

/// Win32 `ERROR_ACCESS_DENIED`, which a process often returns as its exit
/// code when it lacks a privilege; independent of the display language.
const EXIT_ACCESS_DENIED: i32 = 5;

/// Whether a failed run means PresentMon lacks privileges: exit code 5, or
/// stderr that says so. Only stderr is searched, and only with phrases that
/// are specific to a refusal: help text (also printed when a flag is
/// rejected) says things like "elevate privilege", which must not match.
fn is_access_denied(code: Option<i32>, stderr: &str) -> bool {
    code == Some(EXIT_ACCESS_DENIED) || stderr_mentions_elevation(stderr)
}

fn stderr_mentions_elevation(stderr: &str) -> bool {
    let t = stderr.to_ascii_lowercase();
    [
        "access is denied",
        "access denied",
        "requires administrator",
        "must be run as administrator",
        "run as administrator",
        "insufficient privilege",
        "performance log users",
    ]
    .iter()
    .any(|k| t.contains(k))
}

/// A clean exit before half the requested capture time has passed.
fn exited_early(elapsed: Duration, requested_secs: u32) -> bool {
    elapsed * 2 < Duration::from_secs(u64::from(requested_secs))
}

/// The last `max` characters of `s`.
fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        format!("...{}", s.chars().skip(n - max).collect::<String>())
    }
}

struct Run {
    /// `None` when the child was killed on timeout.
    status: Option<ExitStatus>,
    stdout: String,
    stderr: String,
}

/// Reads a pipe to the end on its own thread so a full pipe never blocks the
/// child.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    rx
}

/// Runs `exe` with `args` (no shell, stdin closed), waits up to `timeout` and
/// kills the child if it is still running.
fn run_with_timeout(exe: &Path, args: &[String], timeout: Duration) -> io::Result<Run> {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out_rx = drain(child.stdout.take());
    let err_rx = drain(child.stderr.take());

    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if start.elapsed() >= timeout {
            // Our own child. Kill errors mean it already exited.
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    // A grandchild can keep the pipe open after the child is gone, so the wait
    // for the output is bounded.
    let patience = if status.is_none() {
        Duration::from_millis(300)
    } else {
        Duration::from_secs(2)
    };
    let stdout = out_rx.recv_timeout(patience).unwrap_or_default();
    let stderr = err_rx.recv_timeout(patience).unwrap_or_default();
    Ok(Run {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    // Written from knowledge of PresentMon 1.x (about 1.8 to 1.10); the exact
    // wording is approximate, the option names are what matter.
    const HELP_1X: &str = "\
PresentMon 1.10.0

command line options:
    -captureall                Record all processes (default).
    -process_name [exe name]   Record only processes with the provided exe name.
                               This argument can be repeated to capture multiple
                               processes.
    -exclude [exe name]        Don't record processes with the provided exe name.
    -process_id [integer]      Record only the process specified by ID.
    -etl_file [path]           Consume events from an ETW log file instead of
                               running processes.
    -output_file [path]        Write CSV output to the specified path.
    -output_stdout             Write CSV output to STDOUT.
    -multi_csv                 Create a separate CSV file for each captured process.
    -no_csv                    Do not create any CSV file.
    -no_top                    Don't display active process statistics in the console.
    -hotkey [key]              Use specified key to start and stop recording.
    -delay [seconds]           Wait for specified time before starting to record.
    -timed [seconds]           Stop recording after the specified amount of time.
    -terminate_after_timed     Exit PresentMon after the timed recording ends.
    -terminate_on_proc_exit    Exit PresentMon when all the target processes exit.
    -simple                    Disable advanced tracking features.
    -verbose                   Adds additional data to output not relevant to normal usage.
    -session_name [name]       Use the specified name to start a new realtime ETW session.
    -stop_existing_session     If a trace session with the same name is already running,
                               stop the existing session before starting a new one.
    -dont_restart_as_admin     Don't try to elevate privilege.
";

    // Written from knowledge of the PresentMon 2.x console application.
    const HELP_2X: &str = "\
PresentMon 2.6.0

Usage: PresentMon [OPTIONS]

Options:
  -h, --help                 Print this help message and exit.
  --version                  Print version information and exit.

Capture Target Options:
  --process_name NAME        Capture only processes with the specified exe name.
                             Can be repeated.
  --exclude NAME             Do not capture processes with the specified exe name.
  --process_id ID            Capture only the process with the specified ID.
  --etl_file PATH            Process an ETW log file instead of a live session.
  --session_name NAME        Name of the ETW session to use.
  --stop_existing_session    Stop an existing session with the same name first.
  --terminate_existing_session
                             Terminate any existing PresentMon session and exit.

Output Options:
  --output_file PATH         Write CSV output to the specified path.
  --output_stdout            Write CSV output to stdout.
  --no_csv                   Do not create a CSV file.
  --no_console_stats         Do not display live statistics in the console.

Recording Options:
  --hotkey KEY               Use the specified key to start and stop recording.
  --delay SECONDS            Wait before starting to record.
  --timed SECONDS            Stop recording after the specified amount of time.
  --terminate_after_timed    Exit PresentMon after the timed recording ends.
  --terminate_on_proc_exit   Exit PresentMon when all target processes exit.
";

    fn args_of(style: FlagStyle) -> Vec<String> {
        capture_args(
            style,
            "FortniteClient-Win64-Shipping.exe",
            90,
            Path::new(r"C:\Users\me\AppData\Local\p0und\results\run one-20260101-000000.csv"),
        )
    }

    // ----------------------------------------------------- style detection

    #[test]
    fn help_2x_is_double_dash() {
        assert_eq!(detect_flag_style(HELP_2X).unwrap(), FlagStyle::DoubleDash);
    }

    #[test]
    fn help_1x_is_single_dash() {
        assert_eq!(detect_flag_style(HELP_1X).unwrap(), FlagStyle::SingleDash);
    }

    #[test]
    fn unrelated_or_empty_help_is_unsupported() {
        for text in [
            "",
            "   \n",
            "Usage: foo [options]",
            // Only some of the options.
            "--process_name x\n--timed n\n",
            "-process_name x\n-output_file p\n",
            // Triple dashes and longer names are not the flags.
            "---process_name ---timed ---terminate_after_timed ---output_file",
            "--process_name_x --timed_x --terminate_after_timed_x --output_file_x",
        ] {
            assert!(
                matches!(
                    detect_flag_style(text),
                    Err(PresentMonError::UnsupportedVersion)
                ),
                "{text:?}"
            );
        }
    }

    #[test]
    fn detection_ignores_case() {
        assert_eq!(
            detect_flag_style(&HELP_2X.to_uppercase()).unwrap(),
            FlagStyle::DoubleDash
        );
    }

    // ---------------------------------------------------------- arguments

    #[test]
    fn double_dash_args_are_exact() {
        let a = args_of(FlagStyle::DoubleDash);
        assert_eq!(
            a,
            [
                "--process_name",
                "FortniteClient-Win64-Shipping.exe",
                "--timed",
                "90",
                "--terminate_after_timed",
                "--output_file",
                r"C:\Users\me\AppData\Local\p0und\results\run one-20260101-000000.csv",
                "--stop_existing_session",
                "--no_console_stats",
            ]
        );
    }

    #[test]
    fn single_dash_args_are_exact() {
        let a = args_of(FlagStyle::SingleDash);
        assert_eq!(
            a,
            [
                "-process_name",
                "FortniteClient-Win64-Shipping.exe",
                "-timed",
                "90",
                "-terminate_after_timed",
                "-output_file",
                r"C:\Users\me\AppData\Local\p0und\results\run one-20260101-000000.csv",
                "-stop_existing_session",
                "-no_top",
            ]
        );
    }

    #[test]
    fn every_emitted_flag_appears_in_the_matching_help_fixture() {
        for (style, help) in [
            (FlagStyle::DoubleDash, HELP_2X),
            (FlagStyle::SingleDash, HELP_1X),
        ] {
            let lower = help.to_ascii_lowercase();
            for a in args_of(style).iter().filter(|a| a.starts_with('-')) {
                let (dashes, name) = if let Some(n) = a.strip_prefix("--") {
                    ("--", n)
                } else {
                    ("-", &a[1..])
                };
                assert!(has_flag(&lower, dashes, name), "{style:?}: {a} not in help");
            }
        }
    }

    #[test]
    fn path_with_spaces_stays_one_item_and_is_not_quoted() {
        let a = args_of(FlagStyle::DoubleDash);
        assert!(a
            .iter()
            .any(|x| x.contains("run one-") && !x.starts_with('"')));
    }

    // ---------------------------------------------------- name validation

    #[test]
    fn process_names_must_be_plain_exe_file_names() {
        for ok in [
            "FortniteClient-Win64-Shipping.exe",
            "VALORANT-Win64-Shipping.EXE",
            "a b.exe",
        ] {
            assert!(validate_process_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            ".exe",
            "game",
            "game.exe.txt",
            r"C:\Games\game.exe",
            r"dir\game.exe",
            "dir/game.exe",
            "--output_file.exe",
            "-x.exe",
            "a*.exe",
            "a\"b.exe",
            "a\nb.exe",
            "a|b.exe",
            &format!("{}.exe", "a".repeat(260)),
        ] {
            assert!(
                matches!(
                    validate_process_name(bad),
                    Err(PresentMonError::InvalidArgument(_))
                ),
                "{bad:?}"
            );
        }
    }

    // -------------------------------------------------------------- locate

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> TempDir {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "p0und-pm-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn touch(dir: &Path, name: &str, age_secs: u64) {
        let f = std::fs::File::create(dir.join(name)).unwrap();
        let t = std::time::SystemTime::now() - Duration::from_secs(age_secs);
        f.set_modified(t).unwrap();
    }

    #[test]
    fn locate_picks_the_newest_console_exe() {
        let d = TempDir::new();
        touch(&d.0, "PresentMon-1.10.0-x64.exe", 1000);
        touch(&d.0, "presentmon-2.6.0-x64.EXE", 500);
        touch(&d.0, "PresentMon-2.0.0-x64.exe", 900);
        // Newer, but not the console tool or not an exe.
        touch(&d.0, "PresentMonService.exe", 10);
        touch(&d.0, "PresentMon-Overlay.exe", 10);
        touch(&d.0, "presentmon-2.7.0.zip", 10);
        touch(&d.0, "PresentMon.exe.txt", 10);
        touch(&d.0, "other.exe", 10);
        std::fs::create_dir(d.0.join("PresentMon-dir.exe")).unwrap();
        assert_eq!(locate_in(&d.0), Some(d.0.join("presentmon-2.6.0-x64.EXE")));
    }

    #[test]
    fn locate_without_candidates_or_folder_is_none() {
        let d = TempDir::new();
        assert_eq!(locate_in(&d.0), None);
        touch(&d.0, "PresentMonService.exe", 1);
        assert_eq!(locate_in(&d.0), None);
        assert_eq!(locate_in(&d.0.join("missing")), None);
    }

    #[test]
    fn console_exe_name_rules() {
        assert!(is_console_exe_name("PresentMon.exe"));
        assert!(is_console_exe_name("PresentMon-2.6.0-x64.exe"));
        assert!(!is_console_exe_name("PresentMon_Service.exe"));
        assert!(!is_console_exe_name("MyPresentMon.exe"));
    }

    #[test]
    fn helpers_behave() {
        for yes in [
            "Error: Access is denied.",
            "access denied",
            "This program requires administrator rights",
            "must be run as Administrator",
            "Please run as administrator.",
            "Insufficient privilege",
            "add yourself to the Performance Log Users group",
        ] {
            assert!(stderr_mentions_elevation(yes), "{yes}");
        }
        // Words that appear in ordinary help text must not count.
        for no in [
            "cannot access the output file",
            "-dont_restart_as_admin     Don't try to elevate privilege.",
            "privilege",
            "elevate",
            "administrator",
            "",
        ] {
            assert!(!stderr_mentions_elevation(no), "{no}");
        }
        assert!(is_access_denied(
            Some(5),
            "anything, even Zugriff verweigert"
        ));
        assert!(!is_access_denied(Some(1), "Zugriff verweigert"));
        assert!(!is_access_denied(None, ""));
        assert_eq!(tail("abcdef", 3), "...def");
        assert_eq!(tail("abc", 3), "abc");
    }

    // ------------------------------------------- capture with a fake exe

    /// Writes `fake-presentmon.cmd`: `--help` prints a double-dash help text
    /// (only when the first argument is `help_flag`); otherwise it records its
    /// arguments in `args.txt`, finds the path after `--output_file` and runs
    /// `tail`.
    fn fake_exe(dir: &Path, help_flag: &str, tail: &str) -> PresentMon {
        let script = format!(
            "@echo off\r\n\
             if \"%~1\"==\"{help_flag}\" goto help\r\n\
             goto run\r\n\
             :help\r\n\
             echo PresentMon 2.6.0 stand-in\r\n\
             echo   --process_name NAME\r\n\
             echo   --timed SECONDS\r\n\
             echo   --terminate_after_timed\r\n\
             echo   --output_file PATH\r\n\
             echo   --stop_existing_session\r\n\
             echo   --no_console_stats\r\n\
             exit /b 0\r\n\
             :run\r\n\
             echo %*> \"%~dp0args.txt\"\r\n\
             set \"OUT=\"\r\n\
             :loop\r\n\
             if \"%~1\"==\"\" goto done\r\n\
             if \"%~1\"==\"--output_file\" set \"OUT=%~2\"\r\n\
             shift\r\n\
             goto loop\r\n\
             :done\r\n\
             {tail}\r\n"
        );
        let exe = dir.join("fake-presentmon.cmd");
        std::fs::write(&exe, script).unwrap();
        PresentMon { exe }
    }

    const WRITE_CSV: &str = "echo MsBetweenPresents,Application> \"%OUT%\"\r\n\
         echo 16.7,a.exe>> \"%OUT%\"\r\n\
         exit /b 0";

    #[test]
    fn capture_success_passes_the_expected_arguments() {
        let d = TempDir::new();
        let pm = fake_exe(&d.0, "--help", WRITE_CSV);
        let out = d.0.join("out.csv");
        pm.capture_with_grace(
            "VALORANT-Win64-Shipping.exe",
            5,
            &out,
            Duration::from_secs(20),
        )
        .unwrap();
        let csv = std::fs::read_to_string(&out).unwrap();
        assert!(csv.contains("MsBetweenPresents"), "{csv}");
        let args = std::fs::read_to_string(d.0.join("args.txt")).unwrap();
        for want in [
            "--process_name VALORANT-Win64-Shipping.exe",
            "--timed 5",
            "--terminate_after_timed",
            "--output_file",
            "--stop_existing_session",
            "--no_console_stats",
        ] {
            assert!(args.contains(want), "{want} missing from {args}");
        }
    }

    #[test]
    fn probe_falls_back_to_the_next_help_flag() {
        let d = TempDir::new();
        // Only `-help` is answered; `--help` runs the capture branch and
        // prints nothing.
        let pm = fake_exe(&d.0, "-help", "exit /b 0");
        let text = pm.probe_help().unwrap();
        assert_eq!(detect_flag_style(&text).unwrap(), FlagStyle::DoubleDash);
    }

    const NO_DATA_TEXT: &str = "no frames captured: is the game running and presenting? \
        If PresentMon was not started elevated it may have exited early; try an elevated \
        terminal or add yourself to the Performance Log Users group.";

    #[test]
    fn a_full_length_capture_without_data_is_plain_no_data() {
        let d = TempDir::new();
        // Runs for about 2 s of a requested 2 s: not an early exit.
        let pm = fake_exe(&d.0, "--help", "ping -n 3 127.0.0.1 > nul\r\nexit /b 0");
        let out = d.0.join("out.csv");
        let e = pm
            .capture_with_grace("a.exe", 2, &out, Duration::from_secs(20))
            .unwrap_err();
        assert!(matches!(e, PresentMonError::NoData), "{e:?}");
        assert_eq!(e.to_string(), NO_DATA_TEXT);
        assert!(!e.to_string().contains("exited after"), "{e}");
    }

    #[test]
    fn an_early_clean_exit_without_data_says_how_early() {
        let d = TempDir::new();
        // Exits at once with status 0 although 60 s were requested, the way a
        // self-elevating 1.x launcher does.
        let pm = fake_exe(&d.0, "--help", "exit /b 0");
        let out = d.0.join("out.csv");
        let e = pm
            .capture_with_grace("a.exe", 60, &out, Duration::from_secs(20))
            .unwrap_err();
        let PresentMonError::NoDataEarlyExit {
            exited_after_secs,
            requested_secs,
        } = e
        else {
            panic!("expected NoDataEarlyExit, got {e:?}");
        };
        assert!(exited_after_secs < 30, "{exited_after_secs}");
        assert_eq!(requested_secs, 60);
        let msg = e.to_string();
        assert!(msg.starts_with(NO_DATA_TEXT), "{msg}");
        assert!(
            msg.ends_with(&format!(
                "PresentMon exited after {exited_after_secs} s although a capture of 60 s was requested."
            )),
            "{msg}"
        );
    }

    #[test]
    fn early_exit_rule_is_less_than_half_the_requested_time() {
        assert!(exited_early(Duration::from_millis(0), 10));
        assert!(exited_early(Duration::from_millis(4999), 10));
        assert!(!exited_early(Duration::from_secs(5), 10));
        assert!(!exited_early(Duration::from_secs(10), 10));
    }

    #[test]
    fn an_empty_output_file_is_no_data_and_a_stale_one_is_not_reused() {
        let d = TempDir::new();
        let out = d.0.join("out.csv");
        std::fs::write(&out, "stale,data\n1,2\n").unwrap();
        let no_data = |e: &PresentMonError| {
            matches!(
                e,
                PresentMonError::NoData | PresentMonError::NoDataEarlyExit { .. }
            )
        };
        let pm = fake_exe(&d.0, "--help", "exit /b 0");
        let e = pm
            .capture_with_grace("a.exe", 5, &out, Duration::from_secs(20))
            .unwrap_err();
        assert!(no_data(&e), "{e:?}");
        let pm = fake_exe(&d.0, "--help", "type nul> \"%OUT%\"\r\nexit /b 0");
        let e = pm
            .capture_with_grace("a.exe", 5, &out, Duration::from_secs(20))
            .unwrap_err();
        assert!(no_data(&e), "{e:?}");
    }

    #[test]
    fn access_denied_text_on_stderr_maps_to_needs_elevation() {
        let d = TempDir::new();
        // Exit code 1, so only the text can decide.
        let pm = fake_exe(&d.0, "--help", "echo Access is denied. 1>&2\r\nexit /b 1");
        let e = pm
            .capture_with_grace("a.exe", 5, &d.0.join("o.csv"), Duration::from_secs(20))
            .unwrap_err();
        assert!(matches!(e, PresentMonError::NeedsElevation), "{e:?}");
        let msg = e.to_string();
        assert!(msg.contains("elevated terminal"), "{msg}");
        assert!(msg.contains("Performance Log Users"), "{msg}");
    }

    #[test]
    fn exit_code_5_is_needs_elevation_whatever_the_text() {
        let d = TempDir::new();
        let pm = fake_exe(&d.0, "--help", "echo Zugriff verweigert 1>&2\r\nexit /b 5");
        let e = pm
            .capture_with_grace("a.exe", 5, &d.0.join("o.csv"), Duration::from_secs(20))
            .unwrap_err();
        assert!(matches!(e, PresentMonError::NeedsElevation), "{e:?}");
        // No text at all.
        let pm = fake_exe(&d.0, "--help", "exit /b 5");
        let e = pm
            .capture_with_grace("a.exe", 5, &d.0.join("o.csv"), Duration::from_secs(20))
            .unwrap_err();
        assert!(matches!(e, PresentMonError::NeedsElevation), "{e:?}");
    }

    #[test]
    fn a_rejected_flag_that_prints_1x_help_is_failed_not_needs_elevation() {
        let d = TempDir::new();
        // The 1.x help text mentions "elevate privilege"; a tool that rejects
        // a flag prints it on stderr and exits non-zero. That is a wrong-flag
        // error and must reach the user as such.
        let tail = "echo error: unknown option --no_console_stats 1>&2\r\n\
                    echo     -dont_restart_as_admin     Don't try to elevate privilege. 1>&2\r\n\
                    exit /b 1";
        let pm = fake_exe(&d.0, "--help", tail);
        let e = pm
            .capture_with_grace("a.exe", 5, &d.0.join("o.csv"), Duration::from_secs(20))
            .unwrap_err();
        match &e {
            PresentMonError::Failed { code, stderr } => {
                assert_eq!(*code, Some(1));
                assert!(stderr.contains("unknown option"), "{stderr}");
                assert!(stderr.contains("elevate privilege"), "{stderr}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn elevation_phrases_on_stdout_only_do_not_trigger_needs_elevation() {
        let d = TempDir::new();
        let tail = "echo Access is denied. requires administrator. Performance Log Users\r\n\
                    exit /b 1";
        let pm = fake_exe(&d.0, "--help", tail);
        let e = pm
            .capture_with_grace("a.exe", 5, &d.0.join("o.csv"), Duration::from_secs(20))
            .unwrap_err();
        match &e {
            PresentMonError::Failed { code, stderr } => {
                assert_eq!(*code, Some(1));
                // With stderr empty, the stdout text is shown instead.
                assert!(stderr.contains("Access is denied"), "{stderr}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn other_failures_carry_code_and_stderr() {
        let d = TempDir::new();
        let pm = fake_exe(&d.0, "--help", "echo boom happened 1>&2\r\nexit /b 3");
        let e = pm
            .capture_with_grace("a.exe", 5, &d.0.join("o.csv"), Duration::from_secs(20))
            .unwrap_err();
        match &e {
            PresentMonError::Failed { code, stderr } => {
                assert_eq!(*code, Some(3));
                assert!(stderr.contains("boom happened"), "{stderr}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(e.to_string().contains("code 3: boom"), "{e}");
    }

    #[test]
    fn a_hung_child_is_killed_after_the_deadline() {
        let d = TempDir::new();
        let pm = fake_exe(&d.0, "--help", "ping -n 12 127.0.0.1 > nul\r\nexit /b 0");
        let started = Instant::now();
        let e = pm
            .capture_with_grace("a.exe", 1, &d.0.join("o.csv"), Duration::from_secs(1))
            .unwrap_err();
        assert!(
            matches!(e, PresentMonError::Timeout { waited_secs: 2 }),
            "{e:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn unsupported_help_stops_before_capturing() {
        let d = TempDir::new();
        let script =
            "@echo off\r\necho nothing useful here\r\necho ran> \"%~dp0ran.txt\"\r\nexit /b 0\r\n";
        let exe = d.0.join("fake-presentmon.cmd");
        std::fs::write(&exe, script).unwrap();
        let pm = PresentMon { exe };
        let e = pm
            .capture_with_grace("a.exe", 5, &d.0.join("o.csv"), Duration::from_secs(20))
            .unwrap_err();
        assert!(matches!(e, PresentMonError::UnsupportedVersion), "{e:?}");
    }

    #[test]
    fn invalid_arguments_are_rejected_before_running_anything() {
        let pm = PresentMon {
            exe: PathBuf::from(r"C:\does\not\exist.exe"),
        };
        let out = Path::new("o.csv");
        for (name, secs) in [
            ("game", 5),
            (r"C:\x\game.exe", 5),
            ("game.exe", 0),
            ("game.exe", 99_999),
        ] {
            let e = pm.capture(name, secs, out).unwrap_err();
            assert!(
                matches!(e, PresentMonError::InvalidArgument(_)),
                "{name} {secs}: {e:?}"
            );
        }
        // A missing exe is an io error, not a panic.
        let e = pm.capture("game.exe", 5, out).unwrap_err();
        assert!(matches!(e, PresentMonError::Io(_)), "{e:?}");
    }
}
