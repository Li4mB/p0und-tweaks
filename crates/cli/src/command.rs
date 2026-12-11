//! Command-line grammar. Adding a subcommand is one [`Command`] variant plus
//! one arm in [`parse_args`] (and a line in [`usage`]).

use std::path::PathBuf;

use p0und_core::bench::is_safe_file_stem;
use p0und_core::game::Game;
use p0und_core::ipc::Request;

use crate::devload::DEVLOAD_MINUTES;

/// Capture lengths accepted by `bench capture`; the same range as `BenchSpec`.
const BENCH_SECONDS: std::ops::RangeInclusive<u32> = 10..=600;

/// Load-phase lengths accepted by `bench net --bufferbloat`.
pub const NET_SECONDS: std::ops::RangeInclusive<u32> = 10..=120;
/// Load-phase length when `--seconds` is not given.
pub const DEFAULT_NET_SECONDS: u32 = 30;

/// Runs per set accepted by `bench tweak`.
pub const TWEAK_RUNS: std::ops::RangeInclusive<usize> = 3..=10;
/// Runs per set when `--runs` is not given.
pub const DEFAULT_TWEAK_RUNS: usize = 3;

/// What the user asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Status,
    RevertAll,
    /// Put a game's `GameUserSettings.ini.p0und.bak` back. `yes == false`
    /// only prints what would change.
    RestoreConfig {
        game: Game,
        yes: bool,
    },
    /// `yes == false` is the dry run: print the plan, change nothing.
    /// `allow_user_writable` acknowledges registering an agent in a folder
    /// that non-administrators may be able to write to.
    Install {
        yes: bool,
        allow_user_writable: bool,
    },
    /// `yes == false` is the dry run: print the plan, change nothing.
    Uninstall {
        yes: bool,
    },
    /// Capture frame times of a running game with PresentMon.
    BenchCapture {
        game: Game,
        seconds: u32,
        label: String,
    },
    /// A/B test of one tweak: baseline runs, tweak on, candidate runs.
    BenchTweak {
        tweak_id: String,
        game: Game,
        runs: usize,
    },
    /// Ping probe of the gateway, public resolvers and configured hosts;
    /// with `bufferbloat`, also the opt-in upload-load test. `seconds`, when
    /// given, sets the pings per target (5 per second) and the length of the
    /// load phase (default [`DEFAULT_NET_SECONDS`]); without it the config's
    /// `ping_count` applies.
    BenchNet {
        seconds: Option<u32>,
        bufferbloat: bool,
    },
    /// Synthetic dev load for `minutes` of wall clock (see
    /// [`crate::devload`]); `repo` is an existing directory containing
    /// `.git`, searched and `git status`ed each iteration.
    DevLoad {
        minutes: u32,
        repo: Option<PathBuf>,
    },
    /// Read-only hardware report and advice; `json` prints JSON.
    Hw {
        json: bool,
    },
    /// Compare the starting snapshot with the current state and write the
    /// report (`out` overrides the default file; `json` prints JSON).
    /// Write the gaming VS Code profile file (default folder or `out`).
    VscodeProfile {
        out: Option<PathBuf>,
    },
    Report {
        out: Option<PathBuf>,
        json: bool,
    },
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CliError {
    /// Bad command line. The text is the complaint plus the usage text.
    #[error("{0}")]
    Usage(String),
    /// A valid command that could not be carried out.
    #[error("{0}")]
    Failed(String),
}

impl CliError {
    /// Process exit code: 2 for usage errors, 1 for runtime failures.
    pub fn exit_code(&self) -> i32 {
        match self {
            CliError::Usage(_) => 2,
            CliError::Failed(_) => 1,
        }
    }
}

/// The usage text, listing every command.
pub fn usage() -> String {
    "\
usage: p0und <command>

commands:
  p0und status          show the agent state and pending journal entries
  p0und revert --all    undo every pending tweak (asks the agent, or does it
                        directly when no agent is running)
  p0und restore-config fortnite|valorant [--yes]
                        put the game's GameUserSettings.ini.p0und.bak back
                        (undoes the stretched resolution); refuses while the
                        game is running; without --yes it only lists the keys
                        that would change; the backup is kept
  p0und install         show how the p0und-agent logon task would be registered
  p0und install --yes   register it (needs an elevated terminal)
  p0und install --yes --allow-user-writable-path
                        register even though the agent is outside Program Files
                        and Windows (any process running as you could replace
                        it and gain elevation at every logon; not recommended)
  p0und uninstall       show how the task would be removed
  p0und uninstall --yes remove it (needs an elevated terminal)
  p0und bench capture --game fortnite|valorant --seconds N --label NAME
                        measure frame times of the running game with PresentMon
                        (N is 10 to 600; put PresentMon.exe in
                        %LOCALAPPDATA%\\p0und\\tools; results go to
                        %LOCALAPPDATA%\\p0und\\results)
  p0und bench tweak <id> --game fortnite|valorant [--runs N]
                        measure a tweak on this PC: baseline runs, tweak on,
                        candidate runs, tweak off, then a verdict (the game
                        must be running in the scene to test; the agent must
                        be running; N is 3 to 10, default 3; about 90 s per
                        run, see docs/run-sheets/baseline-ab.md)
  p0und bench net [--seconds N]
                        ping the default gateway, 1.1.1.1, 8.8.8.8 and the hosts
                        listed in %APPDATA%\\p0und\\network.toml, 5 pings per
                        second: N seconds each (10 to 120) or, without
                        --seconds, ping_count pings from the file (default 50);
                        prints median, p99, jitter and loss and saves a JSON
                        report in %LOCALAPPDATA%\\p0und\\results
  p0und bench net --bufferbloat [--seconds N]
                        also measure bufferbloat: ping idle, then while
                        uploading zero-filled data for N seconds (default 30)
                        to the endpoint in network.toml. Asks you to type yes
                        first. N also sets the seconds of pings per host
  p0und devload --minutes N [--repo PATH]
                        synthetic dev load for N minutes (1 to 60): a cargo
                        build of a generated crate, a file search, git status
                        in PATH (an existing folder with .git) and a node
                        hashing script, as child processes; prints iterations
                        and iteration times. Start it from a VS Code
                        integrated terminal (docs/run-sheets/dev-load-abc.md)
  p0und hw [--json]     show this PC's hardware (read once, nothing is sent
                        anywhere) and advice such as a full disk or an old BIOS
  p0und report [--out PATH] [--json]
                        compare the starting snapshot (stored by the first
                        standing apply) with the current state, list every
                        tweak with its verdict, anything still applied
                        (FAIL), idle footprint, the A/B/C table and the
                        open run sheets; writes
                        %LOCALAPPDATA%\\p0und\\results\\report-<date>.md
                        (or PATH); --json also prints it as JSON; exit 1
                        when FAIL
  p0und vscode-profile [--out DIR]
                        write p0und-gaming.code-profile to DIR (default
                        %APPDATA%\\p0und\\vscode) and print how to import it in
                        VS Code; VS Code itself is not changed
  p0und help            show this text

exit codes: 0 success, 1 failure, 2 usage error"
        .to_string()
}

fn usage_error(complaint: &str) -> CliError {
    CliError::Usage(format!("p0und: {complaint}\n\n{}", usage()))
}

/// Parse the arguments after the program name.
pub fn parse_args(args: &[String]) -> Result<Command, CliError> {
    let Some((name, rest)) = args.split_first() else {
        return Ok(Command::Help);
    };
    match name.as_str() {
        "help" | "--help" | "-h" => no_args(rest, "help", Command::Help),
        "status" => no_args(rest, "status", Command::Status),
        "revert" => match rest {
            [flag] if flag == "--all" => Ok(Command::RevertAll),
            _ => Err(usage_error("revert needs exactly: revert --all")),
        },
        "restore-config" => parse_restore_config(rest),
        "install" => parse_install_flags(rest),
        "uninstall" => yes_flag(rest, "uninstall").map(|yes| Command::Uninstall { yes }),
        "bench" => parse_bench(rest),
        "devload" => parse_devload(rest),
        "hw" => parse_hw(rest),
        "report" => parse_report(rest),
        "vscode-profile" => parse_vscode_profile(rest),
        other => Err(usage_error(&format!("unknown command '{other}'"))),
    }
}

/// `restore-config <game> [--yes]`.
fn parse_restore_config(rest: &[String]) -> Result<Command, CliError> {
    let err = || usage_error("restore-config needs: restore-config fortnite|valorant [--yes]");
    let (game, yes) = match rest {
        [g] => (g, false),
        [g, f] if f == "--yes" => (g, true),
        _ => return Err(err()),
    };
    let game = match game.as_str() {
        "fortnite" => Game::Fortnite,
        "valorant" => Game::Valorant,
        _ => return Err(err()),
    };
    Ok(Command::RestoreConfig { game, yes })
}

fn no_args(rest: &[String], name: &str, cmd: Command) -> Result<Command, CliError> {
    if rest.is_empty() {
        Ok(cmd)
    } else {
        Err(usage_error(&format!("{name} takes no arguments")))
    }
}

/// Accepts nothing or a single `--yes`.
fn yes_flag(rest: &[String], name: &str) -> Result<bool, CliError> {
    match rest {
        [] => Ok(false),
        [flag] if flag == "--yes" => Ok(true),
        _ => Err(usage_error(&format!(
            "{name} accepts only the optional flag --yes"
        ))),
    }
}

/// `install` takes `--yes` and `--allow-user-writable-path`, each at most
/// once, in either order.
fn parse_install_flags(rest: &[String]) -> Result<Command, CliError> {
    let (mut yes, mut allow_user_writable) = (false, false);
    for flag in rest {
        let seen = match flag.as_str() {
            "--yes" => &mut yes,
            "--allow-user-writable-path" => &mut allow_user_writable,
            _ => return Err(install_flags_error()),
        };
        if *seen {
            return Err(install_flags_error());
        }
        *seen = true;
    }
    Ok(Command::Install {
        yes,
        allow_user_writable,
    })
}

fn install_flags_error() -> CliError {
    usage_error("install accepts only the optional flags --yes and --allow-user-writable-path")
}

fn bench_error(complaint: &str) -> CliError {
    usage_error(&format!(
        "{complaint}\nbench needs: bench capture --game fortnite|valorant --seconds N --label NAME\n\
         or: bench tweak <id> --game fortnite|valorant [--runs N]\n\
         or: bench net [--bufferbloat] [--seconds N]"
    ))
}

/// `bench capture` with `--game`, `--seconds` and `--label`, each exactly
/// once, in any order.
fn parse_bench(rest: &[String]) -> Result<Command, CliError> {
    match rest.split_first() {
        Some((sub, flags)) if sub == "capture" => parse_bench_capture(flags),
        Some((sub, args)) if sub == "tweak" => parse_bench_tweak(args),
        Some((sub, flags)) if sub == "net" => parse_bench_net(flags),
        Some((sub, _)) => Err(bench_error(&format!("unknown bench subcommand '{sub}'"))),
        None => Err(bench_error("bench needs a subcommand")),
    }
}

/// `bench net [--bufferbloat] [--seconds N]`, each flag at most once.
fn parse_bench_net(flags: &[String]) -> Result<Command, CliError> {
    let (mut bufferbloat, mut seconds) = (false, None);
    let mut it = flags.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--bufferbloat" => {
                if std::mem::replace(&mut bufferbloat, true) {
                    return Err(bench_error("--bufferbloat given more than once"));
                }
            }
            "--seconds" => {
                let Some(value) = it.next() else {
                    return Err(bench_error("--seconds needs a value"));
                };
                if seconds.replace(value.as_str()).is_some() {
                    return Err(bench_error("--seconds given more than once"));
                }
            }
            other => return Err(bench_error(&format!("unexpected argument '{other}'"))),
        }
    }
    let seconds = match seconds {
        None => None,
        Some(text) => match text.parse::<u32>() {
            Ok(n) if NET_SECONDS.contains(&n) => Some(n),
            _ => {
                return Err(bench_error(&format!(
                    "--seconds must be a whole number from {} to {}, not '{text}'",
                    NET_SECONDS.start(),
                    NET_SECONDS.end()
                )))
            }
        },
    };
    Ok(Command::BenchNet {
        seconds,
        bufferbloat,
    })
}

fn parse_bench_capture(flags: &[String]) -> Result<Command, CliError> {
    let (mut game, mut seconds, mut label) = (None, None, None);
    let mut it = flags.iter();
    while let Some(flag) = it.next() {
        let name = flag.as_str();
        if !matches!(name, "--game" | "--seconds" | "--label") {
            return Err(bench_error(&format!("unexpected argument '{name}'")));
        }
        let Some(value) = it.next() else {
            return Err(bench_error(&format!("{name} needs a value")));
        };
        let slot = match name {
            "--game" => &mut game,
            "--seconds" => &mut seconds,
            _ => &mut label,
        };
        if slot.replace(value.as_str()).is_some() {
            return Err(bench_error(&format!("{name} given more than once")));
        }
    }
    let (Some(game), Some(seconds), Some(label)) = (game, seconds, label) else {
        return Err(bench_error(
            "bench capture needs all of --game, --seconds and --label",
        ));
    };
    let game = parse_game(game)?;
    let seconds = match seconds.parse::<u32>() {
        Ok(n) if BENCH_SECONDS.contains(&n) => n,
        _ => {
            return Err(bench_error(&format!(
                "--seconds must be a whole number from {} to {}, not '{seconds}'",
                BENCH_SECONDS.start(),
                BENCH_SECONDS.end()
            )))
        }
    };
    if !is_safe_file_stem(label) {
        return Err(bench_error(&format!(
            "--label '{label}' is not usable in a file name: use 1 to 64 characters of \
             A-Z a-z 0-9 _ - . with no leading or trailing dot and no device name like NUL"
        )));
    }
    Ok(Command::BenchCapture {
        game,
        seconds,
        label: label.to_string(),
    })
}

fn parse_game(name: &str) -> Result<Game, CliError> {
    match name {
        "fortnite" => Ok(Game::Fortnite),
        "valorant" => Ok(Game::Valorant),
        other => Err(bench_error(&format!(
            "unknown game '{other}' (use fortnite or valorant)"
        ))),
    }
}

/// Highest run number a label can reach: one warm-up plus the most runs.
fn longest_run_suffix() -> String {
    format!("-candidate-{}", TWEAK_RUNS.end() + 1)
}

/// `bench tweak <id> --game g [--runs N]`: the id first, then the flags in
/// any order, each at most once (`--game` is required).
fn parse_bench_tweak(args: &[String]) -> Result<Command, CliError> {
    let Some((id, flags)) = args.split_first() else {
        return Err(bench_error("bench tweak needs a tweak id"));
    };
    if id.starts_with('-') {
        return Err(bench_error(&format!(
            "bench tweak needs a tweak id first, not '{id}'"
        )));
    }
    // The agent applies the tweak by this id, so it must pass the same rules
    // as on the wire.
    if let Err(e) = (Request::RevertTweakTest {
        tweak_id: id.clone(),
    })
    .validate()
    {
        return Err(bench_error(&e.to_string()));
    }
    // Run labels are `<id>-baseline-<i>` and become file names.
    if !is_safe_file_stem(&format!("{id}{}", longest_run_suffix())) {
        return Err(bench_error(&format!(
            "tweak id '{id}' cannot be used in result file names (at most {} characters, \
             no leading or trailing dot, no device name like NUL)",
            64 - longest_run_suffix().len()
        )));
    }

    let (mut game, mut runs) = (None, None);
    let mut it = flags.iter();
    while let Some(flag) = it.next() {
        let name = flag.as_str();
        if !matches!(name, "--game" | "--runs") {
            return Err(bench_error(&format!("unexpected argument '{name}'")));
        }
        let Some(value) = it.next() else {
            return Err(bench_error(&format!("{name} needs a value")));
        };
        let slot = if name == "--game" {
            &mut game
        } else {
            &mut runs
        };
        if slot.replace(value.as_str()).is_some() {
            return Err(bench_error(&format!("{name} given more than once")));
        }
    }
    let Some(game) = game else {
        return Err(bench_error("bench tweak needs --game"));
    };
    let game = parse_game(game)?;
    let runs = match runs {
        None => DEFAULT_TWEAK_RUNS,
        Some(text) => match text.parse::<usize>() {
            Ok(n) if TWEAK_RUNS.contains(&n) => n,
            _ => {
                return Err(bench_error(&format!(
                    "--runs must be a whole number from {} to {}, not '{text}'",
                    TWEAK_RUNS.start(),
                    TWEAK_RUNS.end()
                )))
            }
        },
    };
    Ok(Command::BenchTweak {
        tweak_id: id.clone(),
        game,
        runs,
    })
}

/// `hw` or `hw --json`.
fn parse_hw(rest: &[String]) -> Result<Command, CliError> {
    match rest {
        [] => Ok(Command::Hw { json: false }),
        [flag] if flag == "--json" => Ok(Command::Hw { json: true }),
        _ => Err(usage_error("hw accepts only the optional flag --json")),
    }
}

/// `report [--out PATH] [--json]`, each at most once, in either order.
fn parse_report(rest: &[String]) -> Result<Command, CliError> {
    let bad = || usage_error("report accepts only the optional flags --out PATH and --json");
    let (mut out, mut json) = (None, false);
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--json" if !json => json = true,
            "--out" if out.is_none() => match it.next() {
                Some(p) if !p.is_empty() && !p.starts_with("--") => out = Some(PathBuf::from(p)),
                _ => return Err(bad()),
            },
            _ => return Err(bad()),
        }
    }
    Ok(Command::Report { out, json })
}

fn devload_error(complaint: &str) -> CliError {
    usage_error(&format!(
        "{complaint}
devload needs: devload --minutes N [--repo PATH]"
    ))
}

/// `devload --minutes N [--repo PATH]`, each flag at most once, any order;
/// `--minutes` is required (1 to 60), `--repo` must be an existing
/// directory containing `.git`.
fn parse_devload(flags: &[String]) -> Result<Command, CliError> {
    let (mut minutes, mut repo) = (None, None);
    let mut it = flags.iter();
    while let Some(flag) = it.next() {
        let name = flag.as_str();
        if !matches!(name, "--minutes" | "--repo") {
            return Err(devload_error(&format!("unexpected argument '{name}'")));
        }
        let Some(value) = it.next() else {
            return Err(devload_error(&format!("{name} needs a value")));
        };
        let slot = if name == "--minutes" {
            &mut minutes
        } else {
            &mut repo
        };
        if slot.replace(value.as_str()).is_some() {
            return Err(devload_error(&format!("{name} given more than once")));
        }
    }
    let Some(minutes) = minutes else {
        return Err(devload_error("devload needs --minutes"));
    };
    let minutes = match minutes.parse::<u32>() {
        Ok(n) if DEVLOAD_MINUTES.contains(&n) => n,
        _ => {
            return Err(devload_error(&format!(
                "--minutes must be a whole number from {} to {}, not '{minutes}'",
                DEVLOAD_MINUTES.start(),
                DEVLOAD_MINUTES.end()
            )))
        }
    };
    let repo = match repo {
        None => None,
        Some(text) => {
            let path = PathBuf::from(text);
            if !path.is_dir() || !path.join(".git").exists() {
                return Err(devload_error(&format!(
                    "--repo '{text}' must be an existing folder containing .git"
                )));
            }
            Some(path)
        }
    };
    Ok(Command::DevLoad { minutes, repo })
}

/// `vscode-profile [--out DIR]`.
fn parse_vscode_profile(rest: &[String]) -> Result<Command, CliError> {
    match rest {
        [] => Ok(Command::VscodeProfile { out: None }),
        [flag, dir] if flag == "--out" && !dir.is_empty() && !dir.starts_with("--") => {
            Ok(Command::VscodeProfile {
                out: Some(PathBuf::from(dir)),
            })
        }
        _ => Err(usage_error(
            "vscode-profile accepts only the optional flag --out DIR",
        )),
    }
}
