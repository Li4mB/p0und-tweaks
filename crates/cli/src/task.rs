//! `p0und install` / `p0und uninstall`: register or remove the Scheduled
//! Task `p0und-agent` that starts the agent at logon with highest privileges.
//!
//! Without `--yes` both only print what they would do. Nothing here
//! self-elevates; with `--yes` an unelevated terminal gets an error. The
//! outside world (paths, user, elevation, files, processes) sits behind
//! [`InstallEnv`] so the orchestration is tested with a recording fake.

use std::cell::RefCell;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::command::CliError;

/// Name of the Scheduled Task.
pub const TASK_NAME: &str = "p0und-agent";

/// File name of the agent next to the CLI.
const AGENT_EXE: &str = "p0und-agent.exe";

/// Shown in the dry run in place of the real (unique) temp file name.
const DRY_RUN_XML_PATH: &str = r"%TEMP%\p0und-task-<unique>.xml";

const NEEDS_ELEVATION_INSTALL: &str =
    "Registering a highest-privilege task needs an elevated terminal (Run as administrator).";
const NEEDS_ELEVATION_UNINSTALL: &str =
    "Removing the highest-privilege task needs an elevated terminal (Run as administrator).";

// ------------------------------------------------------------ builders

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Task Scheduler 1.2 XML: at logon of `user`, run `exe` with highest
/// privileges, no time limit, restarted up to three times (one minute apart)
/// if it fails. All interpolated text is XML-escaped.
pub fn task_xml(exe: &Path, user: &str) -> String {
    let command = xml_escape(&exe.to_string_lossy());
    let workdir = xml_escape(&exe.parent().unwrap_or(Path::new("")).to_string_lossy());
    let user = xml_escape(user);
    format!(
        "\
<?xml version=\"1.0\" encoding=\"UTF-16\"?>
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">
  <RegistrationInfo>
    <Description>Starts the p0und tweaks background agent at logon.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id=\"Author\">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <Priority>5</Priority>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context=\"Author\">
    <Exec>
      <Command>{command}</Command>
      <WorkingDirectory>{workdir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"
    )
}

/// `schtasks` arguments that create (or replace) the task from an XML file.
pub fn schtasks_create_args(xml_path: &Path) -> Vec<String> {
    vec![
        "/Create".to_string(),
        "/TN".to_string(),
        TASK_NAME.to_string(),
        "/XML".to_string(),
        xml_path.to_string_lossy().into_owned(),
        "/F".to_string(),
    ]
}

/// `schtasks` arguments that delete the task.
pub fn schtasks_delete_args() -> Vec<String> {
    ["/Delete", "/TN", TASK_NAME, "/F"]
        .map(String::from)
        .to_vec()
}

/// `schtasks` arguments that check whether the task exists.
pub fn schtasks_query_args() -> Vec<String> {
    ["/Query", "/TN", TASK_NAME].map(String::from).to_vec()
}

/// What to tell the user after registering.
pub fn schtasks_run_hint() -> String {
    format!("Log off/on or run: schtasks /Run /TN {TASK_NAME}")
}

/// UTF-16LE with a byte-order mark, the encoding `schtasks /XML` requires.
pub fn utf16le_with_bom(s: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE];
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn command_line(program: &Path, args: &[String]) -> String {
    let mut line = format!("\"{}\"", program.display());
    for a in args {
        if a.contains(' ') {
            line.push_str(&format!(" \"{a}\""));
        } else {
            line.push(' ');
            line.push_str(a);
        }
    }
    line
}

// ------------------------------------------------------- environment

/// What a finished child process left behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl RunOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// The most useful text for an error message.
    fn message(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            self.stdout.trim()
        } else {
            self.stderr.trim()
        };
        let code = self
            .code
            .map_or("no exit code".to_string(), |c| format!("exit code {c}"));
        format!("{text} ({code})")
    }
}

/// Everything install/uninstall need from the machine.
pub trait InstallEnv {
    /// The agent executable (absolute). Errors if it does not exist.
    fn agent_exe(&self) -> io::Result<PathBuf>;
    /// `DOMAIN\user` of the current user.
    fn current_user(&self) -> io::Result<String>;
    fn is_elevated(&self) -> bool;
    /// Whether only administrators can modify `path` (see
    /// [`path_is_admin_protected`]).
    fn is_admin_protected(&self, path: &Path) -> bool;
    /// Full path of `schtasks.exe`.
    fn schtasks_exe(&self) -> PathBuf;
    /// Journal entries not yet reverted, or `None` if the journal cannot be
    /// read (read-only; used by `uninstall` to warn).
    fn pending_journal_entries(&self) -> Option<usize> {
        None
    }
    /// Create a new temp file holding `bytes` and hold it against writers,
    /// deleters and renamers until [`remove_temp_file`](Self::remove_temp_file);
    /// returns its path.
    fn write_temp_file(&self, bytes: &[u8]) -> io::Result<PathBuf>;
    fn remove_temp_file(&self, path: &Path) -> io::Result<()>;
    /// Run `program` directly (no shell) and wait for it.
    fn run(&self, program: &Path, args: &[String]) -> io::Result<RunOutput>;
}

/// The real machine.
#[derive(Default)]
pub struct RealEnv {
    /// The private temp directory and the read handle held on the XML while
    /// `schtasks` reads it. The handle shares only READ, so nobody can
    /// modify, replace, rename or delete the file in that window, which
    /// matters because the task runs elevated.
    held: RefCell<Option<(PathBuf, File)>>,
}

/// Name of the XML file inside its private directory.
const TEMP_XML_NAME: &str = "task.xml";

/// Write `bytes` to a new file at `path`, close it, then reopen it
/// read-only sharing only READ and check that the content read back through
/// that handle is exactly `bytes`. The returned handle excludes writers,
/// deleters and renamers for as long as it is open; readers (schtasks) are
/// unaffected whatever sharing they request.
fn write_and_hold(path: &Path, bytes: &[u8]) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    {
        // create_new: never follows or reuses a pre-planted file or link.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        file.write_all(bytes)?;
        file.flush()?;
    }
    let mut held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let mut back = Vec::with_capacity(bytes.len());
    held.read_to_end(&mut back)?;
    if back != bytes {
        return Err(io::Error::other(
            "the task file changed between writing and reading it back",
        ));
    }
    Ok(held)
}

impl InstallEnv for RealEnv {
    fn agent_exe(&self) -> io::Result<PathBuf> {
        let me = std::env::current_exe()?;
        let agent = me.with_file_name(AGENT_EXE);
        if agent.is_file() {
            // The canonical path (links and `..` resolved), so the task and
            // the admin-folder check name the real file.
            Ok(canonical_exe(&agent))
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{AGENT_EXE} not found next to p0und.exe (looked for {})",
                    agent.display()
                ),
            ))
        }
    }

    fn current_user(&self) -> io::Result<String> {
        p0und_win::user::current_user_name()
    }

    fn is_elevated(&self) -> bool {
        p0und_win::elevation::is_elevated()
    }

    fn pending_journal_entries(&self) -> Option<usize> {
        let dir = p0und_win::paths::local_data_dir().ok()?.join("journal");
        p0und_core::journal::Journal::read_pending(&dir)
            .ok()
            .map(|p| p.len())
    }

    fn schtasks_exe(&self) -> PathBuf {
        p0und_win::paths::system_exe("schtasks.exe")
            .unwrap_or_else(|_| PathBuf::from(r"C:\Windows\System32\schtasks.exe"))
    }

    fn is_admin_protected(&self, path: &Path) -> bool {
        path_is_admin_protected(path)
    }

    fn write_temp_file(&self, bytes: &[u8]) -> io::Result<PathBuf> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        // A fresh directory for this run; create_dir fails if it exists.
        let dir =
            std::env::temp_dir().join(format!("p0und-task-{}-{nanos}-{n}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let path = dir.join(TEMP_XML_NAME);
        match write_and_hold(&path, bytes) {
            Ok(file) => {
                *self.held.borrow_mut() = Some((dir, file));
                Ok(path)
            }
            Err(e) => {
                // Do not leave a partial file or directory behind.
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_dir(&dir);
                Err(e)
            }
        }
    }

    fn remove_temp_file(&self, path: &Path) -> io::Result<()> {
        let held = self.held.borrow_mut().take();
        let dir = held.map(|(dir, file)| {
            drop(file);
            dir
        });
        std::fs::remove_file(path)?;
        match dir {
            Some(dir) => std::fs::remove_dir(dir),
            None => Ok(()),
        }
    }

    fn run(&self, program: &Path, args: &[String]) -> io::Result<RunOutput> {
        let out = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        Ok(RunOutput {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

// ------------------------------------------------------ orchestration

/// Options shared by install and uninstall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskOpts {
    /// Actually do it. Without this, only print the plan.
    pub yes: bool,
    /// Register even though the agent is in a folder non-administrators may
    /// be able to write to. Only meaningful for install.
    pub allow_user_writable: bool,
}

// ------------------------------------------------- path protection

/// Absolute `X:\a\b` path as lower-case components (`["x:", "a", "b"]`), or
/// `None` if it is relative, has no drive, or contains `..`. A `\\?\`
/// prefix is stripped, `/` counts as `\`, repeated separators collapse.
fn path_components(path: &Path) -> Option<Vec<String>> {
    let text = path.to_string_lossy().replace('/', "\\");
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    let mut parts = Vec::new();
    for c in text.split('\\') {
        match c {
            "" | "." => {}
            ".." => return None,
            c => parts.push(c.to_lowercase()),
        }
    }
    let drive = parts.first()?;
    let is_drive =
        drive.len() == 2 && drive.ends_with(':') && drive.as_bytes()[0].is_ascii_alphabetic();
    (is_drive && text.as_bytes().get(2) == Some(&b'\\')).then_some(parts)
}

/// True if `path` is strictly inside `%ProgramFiles%`, `%ProgramFiles(x86)%`
/// or `%SystemRoot%`, with `getenv` supplying the variables. Purely lexical:
/// no file system access (see [`path_is_admin_protected`] for the real check).
pub fn path_is_admin_protected_with(
    path: &Path,
    getenv: &dyn Fn(&str) -> Option<OsString>,
) -> bool {
    let Some(p) = path_components(path) else {
        return false;
    };
    ["ProgramFiles", "ProgramFiles(x86)", "SystemRoot"]
        .iter()
        .filter_map(|name| getenv(name))
        .filter_map(|root| path_components(Path::new(&root)))
        // A root of just a drive would cover everything on it: not a root.
        .filter(|root| root.len() >= 2)
        .any(|root| p.len() > root.len() && p[..root.len()] == root[..])
}

/// Heuristic for "only administrators can write here": the canonical
/// absolute path (symlinks and `..` resolved, `\\?\` prefix ignored) lies
/// under `%ProgramFiles%`, `%ProgramFiles(x86)%` or `%SystemRoot%`. Those
/// folders are administrator-writable by default; an administrator can of
/// course have changed that, and some subfolders (such as `Windows\Temp`)
/// are user-writable, so this guards against the common mistake of
/// registering a binary from a user folder; it is not a security proof. A
/// path that cannot be canonicalised (does not exist) is not protected.
pub fn path_is_admin_protected(path: &Path) -> bool {
    match std::fs::canonicalize(path) {
        Ok(canonical) => path_is_admin_protected_with(&canonical, &|name| std::env::var_os(name)),
        Err(_) => false,
    }
}

/// Warning for an agent in a possibly user-writable folder.
fn user_writable_warning(exe: &Path, how_to_proceed: bool) -> String {
    let mut text = format!(
        "WARNING: the agent is not in a folder that only administrators can write to.\n  \
         Agent: {}\n  \
         The task runs this file with the highest privileges at every logon.\n  \
         Any process running as you can replace it, and would then be elevated,\n  \
         without a UAC prompt.\n  \
         Recommended: copy the p0und binaries to C:\\Program Files\\p0und\\ and run\n  \
         install from there.",
        exe.display()
    );
    if how_to_proceed {
        text.push_str(
            "\n  To register this path anyway, add --allow-user-writable-path (not recommended).",
        );
    }
    text
}

fn failed(msg: impl Into<String>) -> CliError {
    CliError::Failed(msg.into())
}

/// Dry run (no `--yes`): the plan as text, no side effects. With `--yes`:
/// write the XML (UTF-16LE with BOM) to a temp file, run `schtasks /Create`,
/// remove the temp file (also when schtasks fails). Needs elevation.
pub fn install(opts: &TaskOpts, env: &dyn InstallEnv) -> Result<String, CliError> {
    let exe = env
        .agent_exe()
        .map_err(|e| failed(format!("p0und: cannot find the agent: {e}")))?;
    let user = env
        .current_user()
        .map_err(|e| failed(format!("p0und: cannot determine the current user: {e}")))?;
    let xml = task_xml(&exe, &user);
    let schtasks = env.schtasks_exe();
    let protected = env.is_admin_protected(&exe);

    if !opts.yes {
        let warning = if protected {
            String::new()
        } else {
            format!("{}\n\n", user_writable_warning(&exe, true))
        };
        let next = if protected {
            "Re-run with --yes to register the task."
        } else {
            "Re-run with --yes --allow-user-writable-path to register the task anyway."
        };
        let line = command_line(
            &schtasks,
            &schtasks_create_args(Path::new(DRY_RUN_XML_PATH)),
        );
        return Ok(format!(
            "p0und install (dry run: nothing was changed)\n\n\
             Task name:        {TASK_NAME}\n\
             Agent executable: {}\n\
             Runs as user:     {user}\n\
             This terminal is elevated: {}\n\n\
             {warning}\
             Task XML (written to a temp file as UTF-16LE, then removed):\n{xml}\n\
             Command that would run:\n  {line}\n\n\
             {next}",
            exe.display(),
            if env.is_elevated() {
                "yes"
            } else {
                "no (--yes needs an elevated terminal)"
            },
        ));
    }

    if !env.is_elevated() {
        return Err(failed(NEEDS_ELEVATION_INSTALL));
    }
    if !protected && !opts.allow_user_writable {
        return Err(failed(format!(
            "{}\n\nRefusing to register. Nothing was changed.",
            user_writable_warning(&exe, true)
        )));
    }
    let path = env
        .write_temp_file(&utf16le_with_bom(&xml))
        .map_err(|e| failed(format!("p0und: cannot write the task file: {e}")))?;
    let ran = env.run(&schtasks, &schtasks_create_args(&path));
    let removed = env.remove_temp_file(&path);

    let out = ran.map_err(|e| failed(format!("p0und: cannot run schtasks: {e}")))?;
    if !out.success() {
        return Err(failed(format!(
            "p0und: schtasks could not register the task: {}",
            out.message()
        )));
    }
    let mut text = format!("Task {TASK_NAME} registered.\n{}", schtasks_run_hint());
    if !protected {
        text.push_str(&format!("\n\n{}", user_writable_warning(&exe, false)));
    }
    if let Err(e) = removed {
        text.push_str(&format!(
            "\nwarning: could not remove {}: {e}",
            path.display()
        ));
    }
    Ok(text)
}

/// Resolve links and `..` in `path`, then drop the `\\?\` prefix that
/// `canonicalize` adds (`schtasks` and the task XML want a plain path).
/// Falls back to `path` itself if it cannot be resolved.
pub fn canonical_exe(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(p) => strip_verbatim(&p),
        Err(_) => path.to_path_buf(),
    }
}

/// `\\?\C:\x` becomes `C:\x`; `\\?\UNC\srv\share` becomes `\\srv\share`.
pub fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => path.to_path_buf(),
    }
}

/// What `uninstall` tells the user about unreverted changes. It never
/// reverts anything itself.
fn pending_note(env: &dyn InstallEnv) -> String {
    match env.pending_journal_entries() {
        Some(0) => "Pending journal entries: 0 (nothing left to revert).".to_string(),
        Some(n) => format!(
            "Pending journal entries: {n}. Removing the task does not undo them. \
             Run `p0und revert --all` first, then uninstall."
        ),
        None => "Pending journal entries: unknown (the journal could not be read). \
                 Run `p0und status`, and `p0und revert --all` if anything is pending, \
                 before uninstalling."
            .to_string(),
    }
}

/// Dry run (no `--yes`): the plan as text. With `--yes`: run
/// `schtasks /Delete`. A task that does not exist is reported, not an error.
pub fn uninstall(opts: &TaskOpts, env: &dyn InstallEnv) -> Result<String, CliError> {
    let schtasks = env.schtasks_exe();
    let args = schtasks_delete_args();

    if !opts.yes {
        return Ok(format!(
            "p0und uninstall (dry run: nothing was changed)\n\n\
             Task name: {TASK_NAME}\n\
             This terminal is elevated: {}\n\n\
             {}\n\n\
             Command that would run:\n  {}\n\n\
             Re-run with --yes to remove the task.",
            if env.is_elevated() {
                "yes"
            } else {
                "no (--yes needs an elevated terminal)"
            },
            pending_note(env),
            command_line(&schtasks, &args),
        ));
    }

    if !env.is_elevated() {
        return Err(failed(NEEDS_ELEVATION_UNINSTALL));
    }
    let out = env
        .run(&schtasks, &args)
        .map_err(|e| failed(format!("p0und: cannot run schtasks: {e}")))?;
    if out.success() {
        return Ok(format!(
            "Task {TASK_NAME} removed. An agent that is already running keeps running until it is quit or you log off.\n{}",
            pending_note(env)
        ));
    }
    // schtasks messages are localised, so do not parse them: ask whether the
    // task exists at all.
    let exists = env
        .run(&schtasks, &schtasks_query_args())
        .is_ok_and(|q| q.success());
    if exists {
        Err(failed(format!(
            "p0und: schtasks could not remove the task: {}",
            out.message()
        )))
    } else {
        Ok(format!(
            "Task {TASK_NAME} is not registered; nothing to remove."
        ))
    }
}
