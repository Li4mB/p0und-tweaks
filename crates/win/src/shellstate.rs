//! `StateKey::Shell` backend: NIC advanced properties and DSCP QoS policies,
//! through PowerShell.
//!
//! # Injection safety
//!
//! * The `id` of the key is an ALLOWLIST lookup ([`shell_target`]); an
//!   unknown id is an error and nothing is run.
//! * Every script is one of the fixed `const` templates below. No text from a
//!   key, a value, an adapter or a game is ever put into script text, and
//!   nothing is passed on the command line apart from the fixed script. The
//!   templates contain no double quote (Windows PowerShell 5.1 strips double
//!   quotes inside a quoted `-Command` argument), only single quotes.
//! * The only dynamic inputs are (a) the adapter, named by its description
//!   (found by the backend itself from hardware detection, checked by
//!   [`is_valid_adapter_description`]) or by its interface GUID (checked by
//!   [`is_valid_interface_guid`]), and (b) the value, checked by
//!   [`is_valid_shell_value`] against a closed set per id. All travel in
//!   environment variables (`$env:P0UND_ARG1` ...): an environment variable
//!   needs no quoting or escaping, so no character can end a string or start
//!   a command. (A `param(...)` script block with arguments was the other
//!   option; it still needs a quoted `-Command` string for the arguments, so
//!   the environment is the safer channel.) The policy name and the
//!   executable FILE NAME of the DSCP scripts come from the fixed game table,
//!   not from the caller.
//! * Scripts address exact objects: the adapter by an `-eq` comparison on its
//!   GUID or description, the property by an `-eq` comparison on the registry
//!   keyword, changed through the object itself (never a wildcard keyword).
//!
//! # Adapter identity
//!
//! A NIC read returns `"<registry value>|{InterfaceGuid}"`. The engine
//! journals that text as the ORIGINAL, so the journal names the adapter the
//! original came from. Apply writes a bare value (`"0"`) to the adapter the
//! preceding read returned (remembered for [`CACHE_TTL`]; if there was no
//! recent read, the adapter detected now). A revert writes the journalled
//! `"<value>|{GUID}"`, which selects THAT adapter by GUID and never consults
//! detection. If that adapter no longer exists the write fails with
//! `SysError::NotFound` and the journal entry stays pending: an entry for a
//! removed adapter cannot be reverted by this app (the adapter's registry
//! values went away with it). Every write first resolves the adapter and
//! refuses one whose description does not name Realtek
//! ([`adapter_allowed`], fail closed).
//!
//! # Behaviour
//!
//! * Read: NIC property = `"<registry value>|{GUID}"`; a property the driver
//!   does not expose is `SysError::NotFound` (the tweak is simply not
//!   applicable; nothing is journalled). DSCP policy = the DSCP number, or
//!   `None` when no `p0und-<game>` policy exists; a QoS provider error is an
//!   error, never "absent" (a revert would otherwise remove instead of
//!   restore).
//! * Write: sets the registry value (it must be one the driver lists in
//!   `ValidRegistryValues`, else `SysError::Unsupported`), or creates the
//!   policy. The revert writes back the journalled original, so the exact
//!   original `RegistryValue` is restored (the display text is never used and
//!   so cannot differ between drivers).
//! * Remove: only a DSCP policy can be removed. A NIC property is never
//!   removed (a read never reports it absent).
//! * Writes and removes need an elevated agent; otherwise a clear permission
//!   error is returned before any script runs.
//! * Reads, resolves and QoS calls have a 10 s limit; the NIC write has 30 s
//!   because Windows restarts the adapter ([`script_limit`]). A non-zero exit
//!   is an error carrying the first 200 characters of stderr.
//! * Changing a NIC property restarts the adapter and drops the link for a
//!   few seconds; that is why these tweaks are never applied automatically at
//!   game start.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use p0und_core::catalogue::network::{
    adapter_allowed, format_nic_value, is_valid_adapter_description, is_valid_interface_guid,
    is_valid_shell_value, parse_nic_value, qos_policy_name, shell_target, ShellTarget,
};
use p0und_core::state::SysError;

use crate::pshell::{self, PsError, PsOutput};

/// Time limit for a read, a resolve and the QoS calls.
pub const SCRIPT_TIMEOUT: Duration = Duration::from_secs(10);

/// Time limit for the NIC write (Windows restarts the adapter).
pub const NIC_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the adapter returned by a read is remembered for the write that
/// follows it.
pub const CACHE_TTL: Duration = Duration::from_secs(120);

/// Longest stderr text put into an error.
pub const MAX_STDERR_CHARS: usize = 200;

/// Script exit code: the adapter or the property / object is missing.
const EXIT_NOT_FOUND: i32 = 3;
/// Script exit code: the driver does not list the requested value.
const EXIT_VALUE_NOT_OFFERED: i32 = 4;
/// Script exit code: the QoS policy is still there after removal.
const EXIT_STILL_PRESENT: i32 = 5;

/// Environment variable names (fixed).
const ARG1: &str = "P0UND_ARG1";
const ARG2: &str = "P0UND_ARG2";
const ARG3: &str = "P0UND_ARG3";
const ARG4: &str = "P0UND_ARG4";

// The NIC scripts all start by selecting exactly one adapter: by GUID when
// ARG4 is non-empty, otherwise by description (ARG1). `[string]` turns an
// unset variable into ''.

/// Print `{InterfaceGuid}|InterfaceDescription` of the selected adapter.
/// ARG1 = description or '', ARG4 = GUID or ''.
const NIC_RESOLVE: &str = "$ErrorActionPreference = 'Stop'; \
$g = [string]$env:P0UND_ARG4; $d = [string]$env:P0UND_ARG1; \
try { $ad = @(Get-NetAdapter | Where-Object { ($g -ne '' -and $_.InterfaceGuid -eq $g) -or ($g -eq '' -and $d -ne '' -and $_.InterfaceDescription -eq $d) }) } catch { [Console]::Error.WriteLine('adapter lookup failed'); exit 1 }; \
if ($ad.Count -ne 1) { [Console]::Error.WriteLine('adapter not found'); exit 3 }; \
[Console]::Out.Write([string]$ad[0].InterfaceGuid + '|' + [string]$ad[0].InterfaceDescription)";

/// Print `<registry value>|{InterfaceGuid}` of one NIC property.
/// ARG1 = description or '', ARG4 = GUID or '', ARG2 = registry keyword.
const NIC_READ: &str = "$ErrorActionPreference = 'Stop'; \
$g = [string]$env:P0UND_ARG4; $d = [string]$env:P0UND_ARG1; $k = [string]$env:P0UND_ARG2; \
try { $ad = @(Get-NetAdapter | Where-Object { ($g -ne '' -and $_.InterfaceGuid -eq $g) -or ($g -eq '' -and $d -ne '' -and $_.InterfaceDescription -eq $d) }) } catch { [Console]::Error.WriteLine('adapter lookup failed'); exit 1 }; \
if ($ad.Count -ne 1) { [Console]::Error.WriteLine('adapter not found'); exit 3 }; \
try { $p = @(Get-NetAdapterAdvancedProperty -Name $ad[0].Name | Where-Object { $_.Name -eq $ad[0].Name -and $_.RegistryKeyword -eq $k }) } catch { [Console]::Error.WriteLine('property not exposed'); exit 3 }; \
if ($p.Count -ne 1) { [Console]::Error.WriteLine('property not exposed'); exit 3 }; \
$v = @($p[0].RegistryValue); \
if ($v.Count -lt 1) { exit 3 }; \
[Console]::Out.Write([string]$v[0] + '|' + [string]$ad[0].InterfaceGuid)";

/// Set the registry value of one NIC property (restarts the adapter).
/// ARG4 = GUID (always), ARG2 = registry keyword, ARG3 = value.
const NIC_WRITE: &str = "$ErrorActionPreference = 'Stop'; \
$g = [string]$env:P0UND_ARG4; $k = [string]$env:P0UND_ARG2; \
if ($g -eq '') { [Console]::Error.WriteLine('no adapter given'); exit 3 }; \
try { $ad = @(Get-NetAdapter | Where-Object { $_.InterfaceGuid -eq $g }) } catch { [Console]::Error.WriteLine('adapter lookup failed'); exit 1 }; \
if ($ad.Count -ne 1) { [Console]::Error.WriteLine('adapter not found'); exit 3 }; \
try { $p = @(Get-NetAdapterAdvancedProperty -Name $ad[0].Name | Where-Object { $_.Name -eq $ad[0].Name -and $_.RegistryKeyword -eq $k }) } catch { [Console]::Error.WriteLine('property not exposed'); exit 3 }; \
if ($p.Count -ne 1) { [Console]::Error.WriteLine('property not exposed'); exit 3 }; \
if (@($p[0].ValidRegistryValues) -notcontains $env:P0UND_ARG3) { [Console]::Error.WriteLine('value not offered by the driver'); exit 4 }; \
$p[0] | Set-NetAdapterAdvancedProperty -RegistryValue $env:P0UND_ARG3";

/// Print the DSCP number of the policy named ARG1; print nothing if there is
/// no such policy. Only the provider's "not found" answer means absent; any
/// other error fails the read.
const QOS_READ: &str = "$ErrorActionPreference = 'Stop'; \
$n = [string]$env:P0UND_ARG1; \
try { $p = @(Get-NetQosPolicy -Name $n -ErrorAction Stop | Where-Object { $_.Name -eq $n }) } catch { if ($_.FullyQualifiedErrorId -like 'CmdletizationQuery_NotFound*') { exit 0 }; [Console]::Error.WriteLine('policy lookup failed: ' + $_.Exception.Message); exit 1 }; \
if ($p.Count -lt 1) { exit 0 }; \
$d = [int]$p[0].DSCPAction; \
if ($d -lt 0 -or $d -gt 63) { [Console]::Error.WriteLine('policy has no DSCP action'); exit 1 }; \
[Console]::Out.Write([string]$d)";

/// (Re)create the policy ARG1 for the executable file name ARG2 with DSCP ARG3.
const QOS_WRITE: &str = "$ErrorActionPreference = 'Stop'; \
Remove-NetQosPolicy -Name $env:P0UND_ARG1 -Confirm:$false -ErrorAction SilentlyContinue; \
New-NetQosPolicy -Name $env:P0UND_ARG1 -AppPathNameMatchCondition $env:P0UND_ARG2 -DSCPAction ([sbyte]$env:P0UND_ARG3) | Out-Null";

/// Remove the policy ARG1 and check that it is gone (a provider error other
/// than "not found" fails the check).
const QOS_REMOVE: &str = "$ErrorActionPreference = 'Stop'; \
$n = [string]$env:P0UND_ARG1; \
Remove-NetQosPolicy -Name $n -Confirm:$false -ErrorAction SilentlyContinue; \
try { $left = @(Get-NetQosPolicy -Name $n -ErrorAction Stop) } catch { if ($_.FullyQualifiedErrorId -like 'CmdletizationQuery_NotFound*') { exit 0 }; [Console]::Error.WriteLine('policy lookup failed: ' + $_.Exception.Message); exit 1 }; \
if ($left.Count -gt 0) { [Console]::Error.WriteLine('policy still present'); exit 5 }";

/// Every script this module can run.
pub const SCRIPTS: [&str; 6] = [
    NIC_RESOLVE,
    NIC_READ,
    NIC_WRITE,
    QOS_READ,
    QOS_WRITE,
    QOS_REMOVE,
];

/// The time limit for `script`: 30 s for the NIC write, 10 s for the rest.
pub fn script_limit(script: &str) -> Duration {
    if script == NIC_WRITE {
        NIC_WRITE_TIMEOUT
    } else {
        SCRIPT_TIMEOUT
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Read,
    Write,
    Remove,
}

/// What to run: a fixed script and its environment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Call {
    script: &'static str,
    env: Vec<(&'static str, String)>,
}

/// How a NIC script finds its adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Selector {
    /// The detected description (validated).
    Description(String),
    /// The interface GUID (validated).
    Guid(String),
}

fn nic_call(
    script: &'static str,
    sel: &Selector,
    keyword: Option<&str>,
    value: Option<&str>,
) -> Call {
    let (desc, guid) = match sel {
        Selector::Description(d) => (d.clone(), String::new()),
        Selector::Guid(g) => (String::new(), g.clone()),
    };
    let mut env = vec![(ARG1, desc), (ARG4, guid)];
    if let Some(k) = keyword {
        env.push((ARG2, k.to_string()));
    }
    if let Some(v) = value {
        env.push((ARG3, v.to_string()));
    }
    Call { script, env }
}

fn perm_error() -> SysError {
    SysError::Other(
        "permission denied: changing network settings needs an elevated (administrator) agent"
            .to_string(),
    )
}

/// Validate the id (and, for a write, the value). No process is started.
fn check(op: Op, id: &str, value: Option<&str>) -> Result<ShellTarget, SysError> {
    let target = shell_target(id)
        .ok_or_else(|| SysError::Unsupported(format!("unknown shell id {id:?}")))?;
    if op == Op::Write {
        let v = value.unwrap_or_default();
        if !is_valid_shell_value(id, v) {
            return Err(SysError::Unsupported(format!(
                "value {v:?} is not allowed for {id}"
            )));
        }
    }
    if op == Op::Remove && matches!(target, ShellTarget::NicProperty { .. }) {
        return Err(SysError::Unsupported(
            "a network adapter property cannot be removed".to_string(),
        ));
    }
    Ok(target)
}

/// The QoS call for `op` on the policy of `game`.
fn qos_call(op: Op, game: p0und_core::game::Game, value: Option<&str>) -> Call {
    let name = qos_policy_name(game);
    match op {
        Op::Read => Call {
            script: QOS_READ,
            env: vec![(ARG1, name)],
        },
        Op::Write => Call {
            script: QOS_WRITE,
            // The executable FILE NAME only, from the game table.
            env: vec![
                (ARG1, name),
                (ARG2, game.process_image().to_string()),
                (ARG3, value.unwrap_or_default().to_string()),
            ],
        },
        Op::Remove => Call {
            script: QOS_REMOVE,
            env: vec![(ARG1, name)],
        },
    }
}

/// First [`MAX_STDERR_CHARS`] characters of `stderr`, trimmed, with line
/// breaks and control characters turned into spaces.
pub fn trim_stderr(stderr: &str) -> String {
    let flat: String = stderr
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_STDERR_CHARS)
        .collect();
    flat.trim().to_string()
}

/// Turn a failed run into the error the engine sees.
fn failure(out: &PsOutput) -> SysError {
    match out.code {
        Some(EXIT_NOT_FOUND) => SysError::NotFound(
            "the network adapter or its setting was not found: not applicable on this PC, or the adapter has been removed (an entry journalled for a removed adapter cannot be reverted)"
                .to_string(),
        ),
        Some(EXIT_VALUE_NOT_OFFERED) => SysError::Unsupported(
            "the network driver does not offer that value (not applicable on this PC)".to_string(),
        ),
        Some(EXIT_STILL_PRESENT) => {
            SysError::Other("the QoS policy is still present after removal".to_string())
        }
        Some(code) => SysError::Other(format!(
            "powershell exited with {code}: {}",
            trim_stderr(&out.stderr)
        )),
        None => SysError::Other(format!(
            "powershell ended without an exit code: {}",
            trim_stderr(&out.stderr)
        )),
    }
}

/// What the real machine provides.
pub(crate) trait Host {
    fn run(
        &self,
        script: &'static str,
        env: &[(&str, &str)],
        limit: Duration,
    ) -> Result<PsOutput, PsError>;
    /// Description of the primary wired adapter, from hardware detection.
    fn nic(&self) -> Option<String>;
    fn elevated(&self) -> bool;
    /// The adapter GUID a NIC read of `id` returned recently.
    fn cached_guid(&self, id: &str) -> Option<String>;
    fn cache_guid(&self, id: &str, guid: &str);
}

/// (shell id, GUID, when it was read).
static READ_CACHE: Mutex<Vec<(String, String, Instant)>> = Mutex::new(Vec::new());

struct RealHost;

impl Host for RealHost {
    fn run(
        &self,
        script: &'static str,
        env: &[(&str, &str)],
        limit: Duration,
    ) -> Result<PsOutput, PsError> {
        pshell::run_script(script, env, limit)
    }
    fn nic(&self) -> Option<String> {
        crate::hwdetect::primary_nic_description()
    }
    fn elevated(&self) -> bool {
        crate::elevation::is_elevated()
    }
    fn cached_guid(&self, id: &str) -> Option<String> {
        let cache = READ_CACHE.lock().ok()?;
        cache
            .iter()
            .find(|(i, _, at)| i == id && at.elapsed() <= CACHE_TTL)
            .map(|(_, g, _)| g.clone())
    }
    fn cache_guid(&self, id: &str, guid: &str) {
        if let Ok(mut cache) = READ_CACHE.lock() {
            cache.retain(|(i, _, _)| i != id);
            cache.push((id.to_string(), guid.to_string(), Instant::now()));
        }
    }
}

fn run_call(host: &dyn Host, call: &Call) -> Result<PsOutput, SysError> {
    debug_assert!(SCRIPTS.contains(&call.script));
    let env: Vec<(&str, &str)> = call.env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let limit = script_limit(call.script);
    match host.run(call.script, &env, limit) {
        Ok(out) if out.success() => Ok(out),
        Ok(out) => Err(failure(&out)),
        Err(PsError::TimedOut) => Err(SysError::Io(format!(
            "powershell did not finish within {} s",
            limit.as_secs()
        ))),
        Err(PsError::NoSystemRoot) => Err(SysError::Io(
            "powershell was not found (SystemRoot is not set)".to_string(),
        )),
        Err(PsError::Spawn(e)) => Err(SysError::Io(format!("could not start powershell: {e}"))),
    }
}

/// The detected adapter description, validated.
fn detected_description(host: &dyn Host) -> Result<String, SysError> {
    let d = host
        .nic()
        .ok_or_else(|| SysError::NotFound("no wired network adapter was found".to_string()))?;
    if !is_valid_adapter_description(&d) {
        return Err(SysError::Unsupported(
            "the adapter description has characters that are not allowed".to_string(),
        ));
    }
    Ok(d)
}

/// Split the resolve script's `{GUID}|description` answer.
fn parse_resolved(text: &str) -> Option<(String, String)> {
    let (guid, desc) = text.trim().split_once('|')?;
    is_valid_interface_guid(guid).then(|| (guid.to_string(), desc.to_string()))
}

pub(crate) fn read_with(host: &dyn Host, id: &str) -> Result<Option<String>, SysError> {
    let target = check(Op::Read, id, None)?;
    match target {
        ShellTarget::NicProperty { keyword, values } => {
            let sel = Selector::Description(detected_description(host)?);
            let call = nic_call(NIC_READ, &sel, Some(keyword), None);
            let out = run_call(host, &call)?;
            let text = out.stdout.trim();
            if text.is_empty() {
                return Err(SysError::NotFound(
                    "the network adapter reported no value for that setting".to_string(),
                ));
            }
            match parse_nic_value(text) {
                Some((v, Some(guid))) if values.contains(&v) => {
                    // Apply's write follows this read: remember the adapter
                    // so both use the same one.
                    host.cache_guid(id, guid);
                    Ok(Some(format_nic_value(v, guid)))
                }
                _ => Err(SysError::Other(format!(
                    "unexpected value {:?} read for {id}; it cannot be restored, so it is not changed",
                    trim_stderr(text)
                ))),
            }
        }
        ShellTarget::QosDscp { game } => {
            let out = run_call(host, &qos_call(Op::Read, game, None))?;
            let text = out.stdout.trim();
            match text {
                "" => Ok(None),
                t if is_valid_shell_value(id, t) => Ok(Some(t.to_string())),
                t => Err(SysError::Other(format!(
                    "unexpected value {:?} read for {id}; it cannot be restored, so it is not changed",
                    trim_stderr(t)
                ))),
            }
        }
    }
}

pub(crate) fn write_with(host: &dyn Host, id: &str, value: &str) -> Result<(), SysError> {
    let target = check(Op::Write, id, Some(value))?;
    match target {
        ShellTarget::NicProperty { keyword, .. } => {
            // Checked by `check`, so the parse cannot fail.
            let (v, guid) = parse_nic_value(value)
                .ok_or_else(|| SysError::Unsupported(format!("bad value {value:?}")))?;
            // Which adapter: the journalled one (revert), else the one the
            // preceding read returned (apply), else the detected one.
            let sel = match guid {
                Some(g) => Selector::Guid(g.to_string()),
                None => match host.cached_guid(id) {
                    Some(g) if is_valid_interface_guid(&g) => Selector::Guid(g),
                    _ => Selector::Description(detected_description(host)?),
                },
            };
            if !host.elevated() {
                return Err(perm_error());
            }
            let resolved = run_call(host, &nic_call(NIC_RESOLVE, &sel, None, None))?;
            let (resolved_guid, description) =
                parse_resolved(&resolved.stdout).ok_or_else(|| {
                    SysError::Other("could not read the adapter's identity".to_string())
                })?;
            if let Selector::Guid(g) = &sel {
                if !g.eq_ignore_ascii_case(&resolved_guid) {
                    return Err(SysError::Other(
                        "the adapter found does not match the one asked for".to_string(),
                    ));
                }
            }
            if !adapter_allowed(&description) {
                return Err(SysError::Unsupported(
                    "refusing to change a network adapter that is not a Realtek adapter"
                        .to_string(),
                ));
            }
            let write = nic_call(
                NIC_WRITE,
                &Selector::Guid(resolved_guid),
                Some(keyword),
                Some(v),
            );
            run_call(host, &write).map(|_| ())
        }
        ShellTarget::QosDscp { game } => {
            if !host.elevated() {
                return Err(perm_error());
            }
            run_call(host, &qos_call(Op::Write, game, Some(value))).map(|_| ())
        }
    }
}

pub(crate) fn remove_with(host: &dyn Host, id: &str) -> Result<(), SysError> {
    let target = check(Op::Remove, id, None)?;
    if !host.elevated() {
        return Err(perm_error());
    }
    match target {
        ShellTarget::QosDscp { game } => {
            run_call(host, &qos_call(Op::Remove, game, None)).map(|_| ())
        }
        // `check` already refused it.
        ShellTarget::NicProperty { .. } => Err(SysError::Unsupported(
            "a network adapter property cannot be removed".to_string(),
        )),
    }
}

/// Read a `StateKey::Shell` value.
pub(crate) fn read(id: &str) -> Result<Option<String>, SysError> {
    read_with(&RealHost, id)
}

/// Write a `StateKey::Shell` value.
pub(crate) fn write(id: &str, value: &str) -> Result<(), SysError> {
    write_with(&RealHost, id, value)
}

/// Remove a `StateKey::Shell` value (a DSCP policy).
pub(crate) fn remove(id: &str) -> Result<(), SysError> {
    remove_with(&RealHost, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const ADAPTER: &str = "Realtek PCIe Test Controller";
    const G1: &str = "{11111111-1111-1111-1111-111111111111}";
    const G2: &str = "{22222222-2222-2222-2222-222222222222}";

    type RecordedCall = (&'static str, Vec<(String, String)>, Duration);

    /// Records every call and replies with a scripted result.
    struct Fake {
        nic: RefCell<Option<String>>,
        nic_asked: RefCell<usize>,
        elevated: bool,
        reply: RefCell<Vec<Result<PsOutput, PsError>>>,
        calls: RefCell<Vec<RecordedCall>>,
        cache: RefCell<Vec<(String, String)>>,
    }

    impl Fake {
        fn new(reply: Vec<Result<PsOutput, PsError>>) -> Fake {
            Fake {
                nic: RefCell::new(Some(ADAPTER.to_string())),
                nic_asked: RefCell::new(0),
                elevated: true,
                reply: RefCell::new(reply),
                calls: RefCell::new(Vec::new()),
                cache: RefCell::new(Vec::new()),
            }
        }
        fn with_nic(self, nic: Option<&str>) -> Fake {
            *self.nic.borrow_mut() = nic.map(str::to_string);
            self
        }
        fn not_elevated(mut self) -> Fake {
            self.elevated = false;
            self
        }
        fn ok(stdout: &str) -> Result<PsOutput, PsError> {
            Ok(PsOutput {
                code: Some(0),
                stdout: stdout.to_string(),
                stderr: String::new(),
            })
        }
        fn exit(code: i32, stderr: &str) -> Result<PsOutput, PsError> {
            Ok(PsOutput {
                code: Some(code),
                stdout: String::new(),
                stderr: stderr.to_string(),
            })
        }
        fn ran(&self) -> usize {
            self.calls.borrow().len()
        }
        fn env_of(&self, call: usize, name: &str) -> Option<String> {
            self.calls.borrow()[call]
                .1
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
        /// The resolve answer for `guid` and `desc`.
        fn resolved(guid: &str, desc: &str) -> Result<PsOutput, PsError> {
            Fake::ok(&format!("{guid}|{desc}"))
        }
    }

    impl Host for Fake {
        fn run(
            &self,
            script: &'static str,
            env: &[(&str, &str)],
            limit: Duration,
        ) -> Result<PsOutput, PsError> {
            self.calls.borrow_mut().push((
                script,
                env.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                limit,
            ));
            self.reply.borrow_mut().remove(0)
        }
        fn nic(&self) -> Option<String> {
            *self.nic_asked.borrow_mut() += 1;
            self.nic.borrow().clone()
        }
        fn elevated(&self) -> bool {
            self.elevated
        }
        fn cached_guid(&self, id: &str) -> Option<String> {
            self.cache
                .borrow()
                .iter()
                .find(|(i, _)| i == id)
                .map(|(_, g)| g.clone())
        }
        fn cache_guid(&self, id: &str, guid: &str) {
            self.cache
                .borrow_mut()
                .push((id.to_string(), guid.to_string()));
        }
    }

    // ---------------------------------------------------- id allowlist

    #[test]
    fn unknown_ids_are_refused_and_nothing_runs() {
        for bad in [
            "",
            "x",
            "nic.other",
            "nic.eee; calc",
            "NIC.EEE",
            "Get-Process",
            "qos.dscp.fortnite.exe",
            r"qos.dscp.C:\x\FortniteClient-Win64-Shipping.exe",
        ] {
            let f = Fake::new(vec![]);
            assert!(
                matches!(read_with(&f, bad), Err(SysError::Unsupported(_))),
                "{bad}"
            );
            assert!(
                matches!(write_with(&f, bad, "0"), Err(SysError::Unsupported(_))),
                "{bad}"
            );
            assert!(
                matches!(remove_with(&f, bad), Err(SysError::Unsupported(_))),
                "{bad}"
            );
            assert_eq!(f.ran(), 0, "{bad}");
        }
    }

    // ---------------------------------------------------- the script text is fixed

    #[test]
    fn script_text_never_contains_dynamic_data() {
        // Whatever the inputs, the script handed to PowerShell is one of the
        // constants; the dynamic data is only in the environment.
        let f = Fake::new(vec![
            Fake::resolved(G1, ADAPTER),
            Fake::ok(""),
            Fake::ok(""),
        ]);
        write_with(&f, "nic.eee", "0").unwrap();
        write_with(&f, "qos.dscp.fortnite", "46").unwrap();
        for (script, env, _) in f.calls.borrow().iter() {
            assert!(SCRIPTS.contains(script));
            for (_, v) in env {
                // The short values ("0", "46") occur in any text; the
                // adapter, GUID, keyword, policy and file names must not.
                if v.len() > 3 {
                    assert!(!script.contains(v.as_str()), "{v} is in the script");
                }
            }
        }
    }

    #[test]
    fn scripts_read_only_the_fixed_environment_variables() {
        for s in SCRIPTS {
            // Only the four fixed names appear after `$env:`.
            for part in s.split("$env:").skip(1) {
                let name: String = part
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                assert!(
                    ["P0UND_ARG1", "P0UND_ARG2", "P0UND_ARG3", "P0UND_ARG4"]
                        .contains(&name.as_str()),
                    "{name}"
                );
            }
            // No dynamic-execution constructs.
            for bad in [
                "Invoke-Expression",
                "iex ",
                "Start-Process",
                "-EncodedCommand",
            ] {
                assert!(!s.contains(bad), "{bad}");
            }
            // No path-like text or game executables inside a template.
            assert!(!s.contains(".exe"));
            assert!(!s.contains('\\'));
            // Windows PowerShell 5.1 strips double quotes inside a quoted
            // -Command argument: the templates use single quotes only.
            assert!(!s.contains('"'), "double quote in a script: {s}");
        }
    }

    #[test]
    fn nic_selection_is_exact_never_a_wildcard() {
        for s in [NIC_RESOLVE, NIC_READ, NIC_WRITE] {
            assert!(s.contains("$_.InterfaceGuid -eq $g"));
            assert!(!s.contains("-InterfaceDescription"));
            assert!(
                !s.contains("-RegistryKeyword"),
                "no wildcard keyword lookup"
            );
            assert!(s.contains("$ad.Count -ne 1"));
        }
        for s in [NIC_READ, NIC_WRITE] {
            assert!(s.contains("$_.RegistryKeyword -eq $k"));
            assert!(s.contains("$p.Count -ne 1"));
        }
        assert!(NIC_WRITE.contains("$p[0] | Set-NetAdapterAdvancedProperty -RegistryValue"));
        // The write never selects by description.
        assert!(!NIC_WRITE.contains("InterfaceDescription"));
    }

    #[test]
    fn qos_scripts_tell_not_found_from_other_errors() {
        for s in [QOS_READ, QOS_REMOVE] {
            assert!(s.contains("CmdletizationQuery_NotFound"));
            assert!(s.contains("exit 1"));
        }
        // The read no longer swallows errors.
        assert!(!QOS_READ.contains("SilentlyContinue"));
    }

    #[test]
    fn only_the_nic_write_gets_the_long_limit() {
        assert_eq!(script_limit(NIC_WRITE), Duration::from_secs(30));
        for s in [NIC_RESOLVE, NIC_READ, QOS_READ, QOS_WRITE, QOS_REMOVE] {
            assert_eq!(script_limit(s), Duration::from_secs(10));
        }
        assert_eq!(SCRIPT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(NIC_WRITE_TIMEOUT, Duration::from_secs(30));
    }

    // ---------------------------------------------------- calls

    #[test]
    fn nic_read_passes_the_description_and_keyword_in_the_environment() {
        let f = Fake::new(vec![Fake::ok(&format!("1|{G1}"))]);
        read_with(&f, "nic.eee").unwrap();
        assert_eq!(f.calls.borrow()[0].0, NIC_READ);
        assert_eq!(f.env_of(0, ARG1).as_deref(), Some(ADAPTER));
        assert_eq!(f.env_of(0, ARG2).as_deref(), Some("*EEE"));
        assert_eq!(f.env_of(0, ARG4).as_deref(), Some(""));
        assert_eq!(f.calls.borrow()[0].2, Duration::from_secs(10));
    }

    #[test]
    fn dscp_write_uses_the_exe_file_name_and_policy_name_from_the_game_table() {
        let f = Fake::new(vec![Fake::ok("")]);
        write_with(&f, "qos.dscp.valorant", "46").unwrap();
        assert_eq!(f.calls.borrow()[0].0, QOS_WRITE);
        assert_eq!(f.env_of(0, ARG1).as_deref(), Some("p0und-valorant"));
        assert_eq!(
            f.env_of(0, ARG2).as_deref(),
            Some("VALORANT-Win64-Shipping.exe")
        );
        assert_eq!(f.env_of(0, ARG3).as_deref(), Some("46"));
        for (_, v) in &f.calls.borrow()[0].1 {
            assert!(
                !v.contains('\\') && !v.contains('/') && !v.contains(':'),
                "{v}"
            );
        }
        let f = Fake::new(vec![Fake::ok("")]);
        remove_with(&f, "qos.dscp.fortnite").unwrap();
        assert_eq!(f.calls.borrow()[0].0, QOS_REMOVE);
        assert_eq!(f.env_of(0, ARG1).as_deref(), Some("p0und-fortnite"));
    }

    #[test]
    fn injection_strings_in_the_adapter_name_are_refused_before_any_run() {
        for bad in [
            "Eth'; calc; '",
            "Eth\"; calc",
            "Eth`n calc",
            "Eth$(calc)",
            "Eth$env:P0UND_ARG3",
            "Eth;calc",
            "Eth|calc",
            "Eth\ncalc",
            "Eth\r\ncalc",
            "Eth&&calc",
            "Eth > x",
            "",
            " ",
            "Eth\u{0}",
            "Eth*",
            "Eth[0]",
        ] {
            let f = Fake::new(vec![]).with_nic(Some(bad));
            assert!(read_with(&f, "nic.eee").is_err(), "{bad:?}");
            assert!(write_with(&f, "nic.eee", "0").is_err(), "{bad:?}");
            assert_eq!(f.ran(), 0, "{bad:?}");
        }
    }

    #[test]
    fn values_outside_the_closed_set_are_refused_before_any_run() {
        for (id, bad) in [
            ("nic.eee", "2"),
            ("nic.eee", "Disabled"),
            ("nic.eee", "0; calc"),
            ("nic.eee", "$true"),
            ("nic.eee", ""),
            ("nic.eee", "0|garbage"),
            ("nic.eee", "0|{11111111-1111-1111-1111-11111111111}"),
            ("nic.eee", "0|{11111111-1111-1111-1111-111111111111}; calc"),
            ("nic.interrupt_moderation", "-1"),
            ("nic.flow_control", "5"),
            ("qos.dscp.fortnite", "64"),
            ("qos.dscp.fortnite", "46 "),
            ("qos.dscp.fortnite", "046"),
            (
                "qos.dscp.fortnite",
                "46|{11111111-1111-1111-1111-111111111111}",
            ),
            ("qos.dscp.valorant", "x"),
            ("qos.dscp.valorant", "-1"),
        ] {
            let f = Fake::new(vec![]);
            assert!(
                matches!(write_with(&f, id, bad), Err(SysError::Unsupported(_))),
                "{id}={bad:?}"
            );
            assert_eq!(f.ran(), 0);
        }
    }

    #[test]
    fn no_adapter_found_is_not_found_and_nothing_runs() {
        let f = Fake::new(vec![]).with_nic(None);
        assert!(matches!(
            read_with(&f, "nic.eee"),
            Err(SysError::NotFound(_))
        ));
        assert!(matches!(
            write_with(&f, "nic.eee", "0"),
            Err(SysError::NotFound(_))
        ));
        assert_eq!(f.ran(), 0);
        // DSCP does not need an adapter.
        let f = Fake::new(vec![Fake::ok("")]).with_nic(None);
        assert_eq!(read_with(&f, "qos.dscp.fortnite"), Ok(None));
    }

    // ---------------------------------------------------- read

    #[test]
    fn nic_read_returns_the_value_with_the_adapter_guid_and_remembers_it() {
        let f = Fake::new(vec![Fake::ok(&format!("1|{G1}\r\n"))]);
        let v = read_with(&f, "nic.eee").unwrap();
        assert_eq!(v, Some(format!("1|{G1}")));
        assert_eq!(f.cached_guid("nic.eee").as_deref(), Some(G1));
    }

    #[test]
    fn nic_property_not_exposed_is_not_found_not_an_error_loop() {
        let f = Fake::new(vec![Fake::exit(3, "property not exposed")]);
        assert!(matches!(
            read_with(&f, "nic.eee"),
            Err(SysError::NotFound(_))
        ));
        let f = Fake::new(vec![Fake::ok("")]);
        assert!(matches!(
            read_with(&f, "nic.flow_control"),
            Err(SysError::NotFound(_))
        ));
        assert!(f.cache.borrow().is_empty());
    }

    #[test]
    fn nic_read_of_an_unlisted_value_or_a_missing_guid_is_refused() {
        for out in [
            "7|{11111111-1111-1111-1111-111111111111}",
            "Enabled|{11111111-1111-1111-1111-111111111111}",
            "1",
            "1|",
            "1|garbage",
            "1|{11111111-1111-1111-1111-111111111111}|x",
        ] {
            let f = Fake::new(vec![Fake::ok(out)]);
            assert!(
                matches!(read_with(&f, "nic.eee"), Err(SysError::Other(_))),
                "{out}"
            );
            assert!(f.cache.borrow().is_empty());
        }
    }

    #[test]
    fn dscp_read_is_none_without_a_policy_and_the_number_with_one() {
        let f = Fake::new(vec![Fake::ok("")]);
        assert_eq!(read_with(&f, "qos.dscp.fortnite"), Ok(None));
        let f = Fake::new(vec![Fake::ok("46")]);
        assert_eq!(
            read_with(&f, "qos.dscp.valorant"),
            Ok(Some("46".to_string()))
        );
        let f = Fake::new(vec![Fake::ok("99")]);
        assert!(read_with(&f, "qos.dscp.valorant").is_err());
    }

    #[test]
    fn a_qos_provider_error_is_a_read_failure_not_absent() {
        // Exit 1 is what the script returns for any error other than the
        // provider's "not found" answer.
        let f = Fake::new(vec![Fake::exit(1, "policy lookup failed: provider down")]);
        match read_with(&f, "qos.dscp.fortnite") {
            Err(SysError::Other(m)) => assert!(m.contains("provider down"), "{m}"),
            other => panic!("{other:?}"),
        }
        let f = Fake::new(vec![Fake::exit(1, "policy lookup failed")]);
        assert!(remove_with(&f, "qos.dscp.fortnite").is_err());
    }

    #[test]
    fn reads_do_not_need_elevation() {
        let f = Fake::new(vec![Fake::ok(&format!("0|{G1}"))]).not_elevated();
        assert!(read_with(&f, "nic.eee").is_ok());
    }

    // ---------------------------------------------------- adapter identity

    #[test]
    fn apply_writes_the_adapter_the_read_returned_and_revert_targets_the_journalled_guid() {
        // Apply: read (journalled original carries G1), then a bare write.
        let f = Fake::new(vec![
            Fake::ok(&format!("1|{G1}")),
            Fake::resolved(G1, ADAPTER),
            Fake::ok(""),
        ]);
        let original = read_with(&f, "nic.eee").unwrap().unwrap();
        assert_eq!(original, format!("1|{G1}"));
        // The detected adapter changes before the write: the write still
        // goes to the adapter the read returned.
        *f.nic.borrow_mut() = Some("Realtek Other Controller".to_string());
        let asked = *f.nic_asked.borrow();
        write_with(&f, "nic.eee", "0").unwrap();
        assert_eq!(*f.nic_asked.borrow(), asked, "no second detection");
        assert_eq!(f.calls.borrow()[1].0, NIC_RESOLVE);
        assert_eq!(f.env_of(1, ARG4).as_deref(), Some(G1));
        assert_eq!(f.env_of(1, ARG1).as_deref(), Some(""));
        assert_eq!(f.calls.borrow()[2].0, NIC_WRITE);
        assert_eq!(f.env_of(2, ARG4).as_deref(), Some(G1));
        assert_eq!(f.env_of(2, ARG3).as_deref(), Some("0"));
        assert_eq!(f.env_of(2, ARG2).as_deref(), Some("*EEE"));
        assert_eq!(f.calls.borrow()[2].2, Duration::from_secs(30));

        // Revert: the journalled original goes to G1 whatever is detected
        // now, and detection is not consulted at all.
        let g = Fake::new(vec![Fake::resolved(G1, ADAPTER), Fake::ok("")])
            .with_nic(Some("Realtek Some Other Controller"));
        write_with(&g, "nic.eee", &original).unwrap();
        assert_eq!(*g.nic_asked.borrow(), 0);
        assert_eq!(g.env_of(0, ARG4).as_deref(), Some(G1));
        assert_eq!(g.env_of(1, ARG4).as_deref(), Some(G1));
        assert_eq!(
            g.env_of(1, ARG3).as_deref(),
            Some("1"),
            "the original value"
        );
    }

    #[test]
    fn a_bare_write_without_a_recent_read_uses_the_detected_adapter() {
        let f = Fake::new(vec![Fake::resolved(G2, ADAPTER), Fake::ok("")]);
        write_with(&f, "nic.flow_control", "0").unwrap();
        assert_eq!(f.env_of(0, ARG1).as_deref(), Some(ADAPTER));
        assert_eq!(f.env_of(0, ARG4).as_deref(), Some(""));
        // The write goes to the resolved GUID.
        assert_eq!(f.env_of(1, ARG4).as_deref(), Some(G2));
    }

    #[test]
    fn a_removed_adapter_cannot_be_reverted_and_the_error_says_so() {
        let f = Fake::new(vec![Fake::exit(3, "adapter not found")]);
        match write_with(&f, "nic.eee", &format!("1|{G1}")) {
            Err(SysError::NotFound(m)) => {
                assert!(m.contains("adapter has been removed"), "{m}");
                assert!(m.contains("cannot be reverted"), "{m}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(f.ran(), 1, "nothing was written");
    }

    #[test]
    fn a_resolved_guid_that_differs_from_the_requested_one_is_refused() {
        let f = Fake::new(vec![Fake::resolved(G2, ADAPTER)]);
        assert!(write_with(&f, "nic.eee", &format!("1|{G1}")).is_err());
        assert_eq!(f.ran(), 1);
    }

    #[test]
    fn a_non_realtek_adapter_is_never_written() {
        for desc in [
            "Intel(R) Test Ethernet Controller",
            "",
            "Realtek'; calc; '",
            "Microsoft Hyper-V Network Adapter",
        ] {
            let f = Fake::new(vec![Fake::resolved(G1, desc)]);
            assert!(
                matches!(
                    write_with(&f, "nic.eee", &format!("1|{G1}")),
                    Err(SysError::Unsupported(_))
                ),
                "{desc:?}"
            );
            assert_eq!(f.ran(), 1, "only the resolve ran for {desc:?}");
        }
        // A garbled resolve answer fails closed too.
        for out in ["", "garbage", "notaguid|Realtek PCIe Test Controller"] {
            let f = Fake::new(vec![Fake::ok(out)]);
            assert!(write_with(&f, "nic.eee", "0").is_err(), "{out:?}");
            assert_eq!(f.ran(), 1);
        }
    }

    // ---------------------------------------------------- write / remove

    #[test]
    fn writes_and_removes_need_elevation_and_say_so() {
        let f = Fake::new(vec![]).not_elevated();
        for r in [
            write_with(&f, "nic.eee", "0"),
            write_with(&f, "nic.eee", &format!("0|{G1}")),
            write_with(&f, "qos.dscp.fortnite", "46"),
            remove_with(&f, "qos.dscp.fortnite"),
        ] {
            match r {
                Err(SysError::Other(m)) => {
                    assert!(
                        m.contains("permission denied") && m.contains("administrator"),
                        "{m}"
                    )
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(f.ran(), 0);
    }

    #[test]
    fn a_driver_that_does_not_list_the_value_is_unsupported() {
        let f = Fake::new(vec![
            Fake::resolved(G1, ADAPTER),
            Fake::exit(4, "value not offered by the driver"),
        ]);
        assert!(matches!(
            write_with(&f, "nic.interrupt_moderation", "0"),
            Err(SysError::Unsupported(_))
        ));
        let f = Fake::new(vec![
            Fake::resolved(G1, ADAPTER),
            Fake::exit(3, "property not exposed"),
        ]);
        assert!(matches!(
            write_with(&f, "nic.eee", "0"),
            Err(SysError::NotFound(_))
        ));
    }

    #[test]
    fn a_nic_property_cannot_be_removed() {
        let f = Fake::new(vec![]);
        for id in ["nic.eee", "nic.flow_control", "nic.interrupt_moderation"] {
            assert!(matches!(remove_with(&f, id), Err(SysError::Unsupported(_))));
        }
        assert_eq!(f.ran(), 0);
    }

    #[test]
    fn dscp_remove_reports_a_leftover() {
        let f = Fake::new(vec![Fake::exit(5, "policy still present")]);
        assert!(matches!(
            remove_with(&f, "qos.dscp.valorant"),
            Err(SysError::Other(_))
        ));
    }

    // ---------------------------------------------------- failures

    #[test]
    fn nonzero_exit_carries_stderr_trimmed_to_200_chars() {
        let long = format!("  {}\r\nsecond line  ", "e".repeat(500));
        let f = Fake::new(vec![Fake::exit(1, &long)]);
        match write_with(&f, "qos.dscp.fortnite", "46") {
            Err(SysError::Other(m)) => {
                assert!(m.starts_with("powershell exited with 1: "), "{m}");
                let tail = m.trim_start_matches("powershell exited with 1: ");
                assert_eq!(tail.chars().count(), 200, "{m}");
                assert!(!m.contains('\n') && !m.contains('\r'));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn trim_stderr_handles_short_empty_and_multibyte_text() {
        assert_eq!(trim_stderr(""), "");
        assert_eq!(trim_stderr("  boom \r\n"), "boom");
        assert_eq!(trim_stderr("a\nb"), "a b");
        let s = "\u{e9}".repeat(300);
        assert_eq!(trim_stderr(&s).chars().count(), 200);
    }

    #[test]
    fn timeout_and_spawn_failures_are_io_errors() {
        let f = Fake::new(vec![Err(PsError::TimedOut)]);
        match read_with(&f, "qos.dscp.fortnite") {
            Err(SysError::Io(m)) => assert!(m.contains("10 s"), "{m}"),
            other => panic!("{other:?}"),
        }
        // The NIC write reports its own, longer limit.
        let f = Fake::new(vec![Fake::resolved(G1, ADAPTER), Err(PsError::TimedOut)]);
        match write_with(&f, "nic.eee", "0") {
            Err(SysError::Io(m)) => assert!(m.contains("30 s"), "{m}"),
            other => panic!("{other:?}"),
        }
        let f = Fake::new(vec![Err(PsError::NoSystemRoot)]);
        assert!(matches!(read_with(&f, "nic.eee"), Err(SysError::Io(_))));
        let f = Fake::new(vec![Err(PsError::Spawn(std::io::Error::other("x")))]);
        assert!(matches!(read_with(&f, "nic.eee"), Err(SysError::Io(_))));
    }

    #[test]
    fn exit_without_a_code_is_an_error() {
        let f = Fake::new(vec![Ok(PsOutput {
            code: None,
            stdout: String::new(),
            stderr: "boom".into(),
        })]);
        assert!(matches!(
            write_with(&f, "qos.dscp.fortnite", "46"),
            Err(SysError::Other(_))
        ));
    }
}
