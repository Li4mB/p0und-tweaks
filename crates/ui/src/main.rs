//! `p0und-ui`: opens the window and returns when it is closed.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::time::Duration;

use p0und_ui::RunOptions;

/// `--smoke-exit-after-ms N` closes the window after N milliseconds. It
/// exists so the build can be checked by opening and closing the window
/// without a person; there are no other options.
fn parse_args(args: &[String]) -> Result<RunOptions, String> {
    let mut opts = RunOptions::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--smoke-exit-after-ms" => {
                let ms = it
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or("--smoke-exit-after-ms needs a number of milliseconds")?;
                opts.exit_after = Some(Duration::from_millis(ms));
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(opts)
}

/// Every option on the command line. A demo build picks the demo's own
/// arguments out first; the installed app has none of those.
fn options_from(args: &[String]) -> Result<RunOptions, String> {
    #[cfg(feature = "demo")]
    {
        let (demo, rest) = p0und_ui::demo::DemoOptions::from_args(args)?;
        let mut opts = parse_args(&rest)?;
        opts.demo = demo;
        Ok(opts)
    }
    #[cfg(not(feature = "demo"))]
    parse_args(args)
}

/// Whether this run is the window a person uses (and so the only one).
fn is_user_window(opts: &RunOptions) -> bool {
    #[cfg(feature = "demo")]
    if opts.demo.is_some() {
        return false;
    }
    opts.exit_after.is_none()
}

/// Mutex name that keeps one window per Windows session.
const INSTANCE_NAME: &str = "p0und-ui-single-instance";

fn main() {
    // Release builds have no console: failures go to ui-error.log.
    // No data folder: nothing is logged (never into the working directory).
    let log_dir = p0und_win::paths::local_data_dir().ok();
    if let Some(dir) = &log_dir {
        p0und_ui::errorlog::install_panic_hook(dir.clone());
    }
    let log = |text: &str| {
        if let Some(dir) = &log_dir {
            p0und_ui::errorlog::write_error_log(dir, text);
        }
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match options_from(&args) {
        Ok(o) => o,
        Err(e) => {
            log(&format!("arguments: {e}"));
            eprintln!("p0und-ui: {e}");
            std::process::exit(2);
        }
    };
    // One window: a second start brings the first to the front and exits.
    // (A smoke run or a demo is not a user window and skips the check.)
    let _instance = if is_user_window(&opts) {
        match p0und_win::instance::acquire(INSTANCE_NAME) {
            p0und_win::instance::Instance::AlreadyRunning => {
                p0und_win::instance::bring_window_to_front(p0und_ui::TITLE);
                return;
            }
            p0und_win::instance::Instance::First(g) => Some(g),
            p0und_win::instance::Instance::Unavailable(_) => None,
        }
    } else {
        None
    };
    if let Err(e) = p0und_ui::run(opts) {
        log(&format!("window: {e}"));
        eprintln!("p0und-ui: {e}");
        std::process::exit(1);
    }
}
