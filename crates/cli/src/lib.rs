//! The `p0und` command-line tool: the recovery and bench path that must keep
//! working even when the UI or the agent is broken.
//!
//! `main.rs` is a thin wrapper around [`run`]. Everything with logic lives
//! here so it can be tested without a console: argument parsing
//! ([`command`]), status and revert flows ([`status`], [`revert`]),
//! PresentMon frame capture and tweak A/B tests ([`bench`]) and Scheduled Task registration
//! ([`task`]), the network probe ([`net`]), the hardware report ([`hw`]), the synthetic dev load
//! ([`devload`]) and the end-to-end report ([`report`]).

pub(crate) mod agent;
pub mod bench;
pub mod command;
pub mod devload;
pub mod hw;
pub mod net;
pub mod report;
pub mod restore_config;
pub mod revert;
pub mod status;
pub mod task;
pub mod vscode;

use std::io::Write;

pub use bench::{
    agent_status_check, bench_capture, bench_capture_command, bench_tweak, bench_tweak_command,
    capture_run, game_is_running, missing_presentmon_message, verdict_word, CaptureRunner,
    CaptureSummary, Capturer, IpcSwitch, TweakBenchArgs, TWEAK_RUN_SECONDS,
};
pub use command::{parse_args, usage, CliError, Command};
pub use hw::{format_hw, hw_command};
pub use net::{
    bench_net, bench_net_command, bench_net_with_config, bloat_grade, BloatRunner, NetBenchArgs,
};
pub use revert::{revert_all_command, revert_all_direct};
pub use status::{format_pending, format_status, status_command};
pub use task::{
    install, path_is_admin_protected, path_is_admin_protected_with, schtasks_create_args,
    schtasks_delete_args, schtasks_query_args, schtasks_run_hint, task_xml, uninstall,
    utf16le_with_bom, InstallEnv, RealEnv, RunOutput, TaskOpts,
};

/// Run the CLI with the arguments after the program name; returns the exit
/// code (0 success, 1 runtime failure, 2 usage error).
pub fn run(args: &[String]) -> i32 {
    // Whatever this run does without the agent (undoing everything, for
    // one) must leave the added games' programs alone, as the agent does.
    if let Ok(dir) = p0und_win::paths::app_data_dir() {
        protect_added_games(&dir);
    }
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let code = dispatch(args, &mut out, &mut err);
    let _ = out.flush();
    code
}

/// Make the games in `settings_dir`'s saved list the ones in use, which
/// also protects their programs and folders from process control. A list
/// that cannot be read protects nothing more and changes nothing on disk.
pub fn protect_added_games(settings_dir: &std::path::Path) {
    if let Ok((list, _)) = p0und_core::games::GameList::load(settings_dir) {
        p0und_core::games::activate(&list.games);
    }
}

fn dispatch(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let cmd = match parse_args(args) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(err, "{e}");
            return e.exit_code();
        }
    };
    match cmd {
        Command::Help => {
            let _ = writeln!(out, "{}", usage());
            0
        }
        Command::Status => match real_paths() {
            Ok((pipe, journal)) => {
                let code = status_command(&pipe, &journal, out, err);
                if code == 0 {
                    let mut files = restore_config::config_files(p0und_core::game::Game::Fortnite);
                    files.extend(restore_config::config_files(
                        p0und_core::game::Game::Valorant,
                    ));
                    let _ = writeln!(out, "{}", restore_config::differing_line(&files));
                }
                code
            }
            Err(e) => data_dir_failed(e, err),
        },
        Command::RevertAll => match real_paths() {
            Ok((pipe, journal)) => revert_all_command(
                &pipe,
                &journal,
                p0und_win::sysstate::WinSystem::new,
                out,
                err,
            ),
            Err(e) => data_dir_failed(e, err),
        },
        Command::RestoreConfig { game, yes } => {
            restore_config::restore_config_command(game, yes, out, err)
        }
        Command::Install {
            yes,
            allow_user_writable,
        } => {
            let opts = TaskOpts {
                yes,
                allow_user_writable,
            };
            report(install(&opts, &RealEnv::default()), out, err)
        }
        Command::BenchCapture {
            game,
            seconds,
            label,
        } => bench_capture_command(game, seconds, &label, out, err),
        Command::BenchTweak {
            tweak_id,
            game,
            runs,
        } => bench_tweak_command(&tweak_id, game, runs, out, err),
        Command::BenchNet {
            seconds,
            bufferbloat,
        } => bench_net_command(seconds, bufferbloat, out, err),
        Command::DevLoad { minutes, repo } => devload::devload_command(minutes, repo, out, err),
        Command::Hw { json } => hw_command(p0und_win::hwdetect::detect, json, out, err),
        Command::VscodeProfile { out: dir } => match p0und_win::paths::app_data_dir() {
            Ok(app) => {
                vscode::vscode_profile_command(&app.join("vscode"), dir.as_deref(), out, err)
            }
            Err(e) => data_dir_failed(e, err),
        },
        Command::Report { out: path, json } => match p0und_win::paths::local_data_dir() {
            Ok(local) => report::report_command(
                &local,
                &p0und_win::sysstate::WinSystem::new(),
                p0und_win::hwdetect::detect,
                &report::today_utc(),
                path.as_deref(),
                json,
                out,
                err,
            ),
            Err(e) => data_dir_failed(e, err),
        },
        Command::Uninstall { yes } => {
            let opts = TaskOpts {
                yes,
                allow_user_writable: false,
            };
            report(uninstall(&opts, &RealEnv::default()), out, err)
        }
    }
}

/// The real pipe name and journal directory.
fn real_paths() -> std::io::Result<(String, std::path::PathBuf)> {
    let local = p0und_win::paths::local_data_dir()?;
    Ok((p0und_win::pipe::default_pipe_name(), local.join("journal")))
}

fn data_dir_failed(e: std::io::Error, err: &mut dyn Write) -> i32 {
    let _ = writeln!(err, "p0und: cannot find the data folder: {e}");
    1
}

fn report(r: Result<String, CliError>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match r {
        Ok(text) => {
            let _ = writeln!(out, "{text}");
            0
        }
        Err(e) => {
            let _ = writeln!(err, "{e}");
            e.exit_code()
        }
    }
}
