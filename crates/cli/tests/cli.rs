//! CLI tests: argument parsing, formatting, Scheduled Task generation and
//! orchestration against a recording fake, and the revert/status flows with
//! `FakeSystem`, a temp journal and a private test pipe (never the real one).

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_cli::{
    format_pending, format_status, install, parse_args, path_is_admin_protected,
    path_is_admin_protected_with, revert_all_command, revert_all_direct, schtasks_create_args,
    schtasks_delete_args, schtasks_query_args, schtasks_run_hint, status_command, task_xml,
    uninstall, usage, utf16le_with_bom, CliError, Command, InstallEnv, RunOutput, TaskOpts,
};
use p0und_core::game::Game;
use p0und_core::ipc::{decode, encode, Request, Response, StatusInfo};
use p0und_core::journal::{Journal, JournalEntry, NewEntry, Scope};
use p0und_core::state::{FakeSystem, Hive, StateKey, SysError, SystemState};
use p0und_win::pipe::PipeServer;

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

// ------------------------------------------------------------- parsing

#[test]
fn revert_all_parses() {
    assert_eq!(
        parse_args(&args(&["revert", "--all"])).unwrap(),
        Command::RevertAll
    );
}

#[test]
fn install_without_yes_is_the_dry_run() {
    assert_eq!(
        parse_args(&args(&["install"])).unwrap(),
        Command::Install {
            yes: false,
            allow_user_writable: false
        }
    );
}

#[test]
fn unknown_subcommand_errors_with_usage_text() {
    let e = parse_args(&args(&["frobnicate"])).unwrap_err();
    let CliError::Usage(text) = &e else {
        panic!("expected a usage error, got {e:?}");
    };
    assert!(text.contains("frobnicate"), "{text}");
    for word in ["status", "revert --all", "install", "uninstall", "help"] {
        assert!(text.contains(word), "usage lacks {word}: {text}");
    }
}

#[test]
fn every_command_and_flag_combination() {
    let ok: &[(&[&str], Command)] = &[
        (&[], Command::Help),
        (&["help"], Command::Help),
        (&["--help"], Command::Help),
        (&["-h"], Command::Help),
        (&["status"], Command::Status),
        (&["revert", "--all"], Command::RevertAll),
        (
            &["install"],
            Command::Install {
                yes: false,
                allow_user_writable: false,
            },
        ),
        (
            &["install", "--yes"],
            Command::Install {
                yes: true,
                allow_user_writable: false,
            },
        ),
        (
            &["install", "--allow-user-writable-path"],
            Command::Install {
                yes: false,
                allow_user_writable: true,
            },
        ),
        (
            &["install", "--yes", "--allow-user-writable-path"],
            Command::Install {
                yes: true,
                allow_user_writable: true,
            },
        ),
        (
            &["install", "--allow-user-writable-path", "--yes"],
            Command::Install {
                yes: true,
                allow_user_writable: true,
            },
        ),
        (&["uninstall"], Command::Uninstall { yes: false }),
        (&["uninstall", "--yes"], Command::Uninstall { yes: true }),
    ];
    for (a, want) in ok {
        assert_eq!(&parse_args(&args(a)).unwrap(), want, "args {a:?}");
    }

    let bad: &[&[&str]] = &[
        &["revert"],
        &["revert", "--all", "extra"],
        &["revert", "--everything"],
        &["INSTALL"],
        &["Status"],
        &["install", "--force"],
        &["install", "--yes", "--yes"],
        &["uninstall", "yes"],
        &["uninstall", "--allow-user-writable-path"],
        &[
            "install",
            "--allow-user-writable-path",
            "--allow-user-writable-path",
        ],
        &["status", "--all"],
        &["help", "me"],
        &["--yes"],
        &[""],
    ];
    for a in bad {
        assert!(
            matches!(parse_args(&args(a)), Err(CliError::Usage(_))),
            "args {a:?} should be a usage error"
        );
    }
}

#[test]
fn usage_lists_every_command() {
    let u = usage();
    for word in [
        "p0und status",
        "p0und revert --all",
        "p0und install",
        "p0und uninstall",
        "p0und help",
        "p0und bench capture --game fortnite|valorant --seconds N --label NAME",
        "--yes",
    ] {
        assert!(u.contains(word), "usage lacks {word}: {u}");
    }
}

#[test]
fn bench_capture_parses_flags_in_any_order() {
    let want = Command::BenchCapture {
        game: Game::Fortnite,
        seconds: 90,
        label: "pm-check".to_string(),
    };
    for a in [
        [
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "90",
            "--label",
            "pm-check",
        ],
        [
            "bench",
            "capture",
            "--label",
            "pm-check",
            "--seconds",
            "90",
            "--game",
            "fortnite",
        ],
        [
            "bench",
            "capture",
            "--seconds",
            "90",
            "--game",
            "fortnite",
            "--label",
            "pm-check",
        ],
    ] {
        assert_eq!(parse_args(&args(&a)).unwrap(), want, "{a:?}");
    }
    assert_eq!(
        parse_args(&args(&[
            "bench",
            "capture",
            "--game",
            "valorant",
            "--seconds",
            "10",
            "--label",
            "a.b_c-1",
        ]))
        .unwrap(),
        Command::BenchCapture {
            game: Game::Valorant,
            seconds: 10,
            label: "a.b_c-1".to_string(),
        }
    );
    assert!(matches!(
        parse_args(&args(&[
            "bench",
            "capture",
            "--game",
            "valorant",
            "--seconds",
            "600",
            "--label",
            "x",
        ])),
        Ok(Command::BenchCapture { seconds: 600, .. })
    ));
}

#[test]
fn bench_capture_rejects_bad_command_lines_with_usage() {
    let bad: &[&[&str]] = &[
        &["bench"],
        &["bench", "run"],
        &["bench", "capture"],
        &["bench", "capture", "--game", "fortnite", "--seconds", "90"],
        &["bench", "capture", "--game", "fortnite", "--label", "x"],
        &["bench", "capture", "--seconds", "90", "--label", "x"],
        &[
            "bench",
            "capture",
            "--game",
            "csgo",
            "--seconds",
            "90",
            "--label",
            "x",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "Fortnite",
            "--seconds",
            "90",
            "--label",
            "x",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "9",
            "--label",
            "x",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "601",
            "--label",
            "x",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "abc",
            "--label",
            "x",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "-5",
            "--label",
            "x",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "90",
            "--label",
            "..",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "90",
            "--label",
            "a/b",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "90",
            "--label",
            "nul",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "90",
            "--label",
            "COM1.x",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "90",
            "--label",
            "a.",
        ],
        // Repeated, unknown, valueless and stray arguments.
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--game",
            "valorant",
            "--seconds",
            "90",
            "--label",
            "x",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "90",
            "--label",
            "x",
            "--extra",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "90",
            "--label",
        ],
        &[
            "bench",
            "capture",
            "--game",
            "fortnite",
            "--seconds",
            "90",
            "--label",
            "x",
            "y",
        ],
    ];
    for a in bad {
        let e = parse_args(&args(a)).unwrap_err();
        let CliError::Usage(text) = &e else {
            panic!("args {a:?}: expected usage error, got {e:?}");
        };
        assert!(text.contains("bench capture"), "args {a:?}: {text}");
        assert_eq!(e.exit_code(), 2);
    }
}

#[test]
fn bench_tweak_parses_with_default_and_explicit_runs() {
    assert_eq!(
        parse_args(&args(&[
            "bench",
            "tweak",
            "timer.res",
            "--game",
            "fortnite"
        ]))
        .unwrap(),
        Command::BenchTweak {
            tweak_id: "timer.res".to_string(),
            game: Game::Fortnite,
            runs: 3,
        }
    );
    for (n, want) in [("3", 3), ("5", 5), ("10", 10)] {
        for a in [
            [
                "bench", "tweak", "net_x-1", "--game", "valorant", "--runs", n,
            ],
            [
                "bench", "tweak", "net_x-1", "--runs", n, "--game", "valorant",
            ],
        ] {
            assert_eq!(
                parse_args(&args(&a)).unwrap(),
                Command::BenchTweak {
                    tweak_id: "net_x-1".to_string(),
                    game: Game::Valorant,
                    runs: want,
                },
                "{a:?}"
            );
        }
    }
}

#[test]
fn bench_tweak_rejects_bad_command_lines_with_usage() {
    let long_id = "a".repeat(129);
    // Fits the IPC id limit but cannot make a safe result file name.
    let id_too_long_for_labels = "a".repeat(60);
    let bad: &[&[&str]] = &[
        &["bench", "tweak"],
        &["bench", "tweak", "--game", "fortnite"],
        &["bench", "tweak", "t1"],
        &["bench", "tweak", "t1", "--runs", "3"],
        &["bench", "tweak", "t1", "--game"],
        &["bench", "tweak", "t1", "--game", "chess"],
        &[
            "bench", "tweak", "t1", "--game", "fortnite", "--game", "valorant",
        ],
        &["bench", "tweak", "t1", "--game", "fortnite", "--runs", "2"],
        &["bench", "tweak", "t1", "--game", "fortnite", "--runs", "11"],
        &["bench", "tweak", "t1", "--game", "fortnite", "--runs", "0"],
        &["bench", "tweak", "t1", "--game", "fortnite", "--runs", "-3"],
        &[
            "bench", "tweak", "t1", "--game", "fortnite", "--runs", "many",
        ],
        &["bench", "tweak", "t1", "--game", "fortnite", "--runs"],
        &[
            "bench", "tweak", "t1", "--game", "fortnite", "--runs", "3", "--runs", "4",
        ],
        &["bench", "tweak", "t1", "t2", "--game", "fortnite"],
        &[
            "bench",
            "tweak",
            "t1",
            "--game",
            "fortnite",
            "--seconds",
            "90",
        ],
        &["bench", "tweak", "", "--game", "fortnite"],
        &["bench", "tweak", "a/b", "--game", "fortnite"],
        &["bench", "tweak", r"a", "--game", "fortnite"],
        &["bench", "tweak", "a b", "--game", "fortnite"],
        &["bench", "tweak", "..", "--game", "fortnite"],
        &["bench", "tweak", "con.x", "--game", "fortnite"],
        &["bench", "tweak", "-x", "--game", "fortnite"],
        &["bench", "tweak", long_id.as_str(), "--game", "fortnite"],
        &[
            "bench",
            "tweak",
            id_too_long_for_labels.as_str(),
            "--game",
            "fortnite",
        ],
    ];
    for a in bad {
        let e = parse_args(&args(a)).unwrap_err();
        let CliError::Usage(text) = &e else {
            panic!("args {a:?}: expected usage error, got {e:?}");
        };
        assert!(text.contains("bench tweak"), "args {a:?}: {text}");
        assert_eq!(e.exit_code(), 2);
    }
}

#[test]
fn usage_lists_bench_tweak() {
    assert!(
        usage().contains("p0und bench tweak <id> --game fortnite|valorant [--runs N]"),
        "{}",
        usage()
    );
}

#[test]
fn exit_codes() {
    assert_eq!(CliError::Usage("x".into()).exit_code(), 2);
    assert_eq!(CliError::Failed("x".into()).exit_code(), 1);
}

// ---------------------------------------------------------- formatting

fn entry(id: u64, tweak: &str, scope: Scope) -> JournalEntry {
    JournalEntry {
        id,
        tweak_id: tweak.to_string(),
        scope,
        key: "k".to_string(),
        original: None,
        applied: "1".to_string(),
        ts_unix: 1_700_000_000,
        reverted: false,
    }
}

#[test]
fn format_status_shows_version_game_and_pending() {
    let idle = format_status(&StatusInfo {
        agent_version: "1.2.3".to_string(),
        active_game: None,
        pending_entries: 0,
        ..Default::default()
    });
    assert!(idle.contains("agent: running (version 1.2.3)"), "{idle}");
    assert!(idle.contains("active game: none"), "{idle}");
    assert!(idle.contains("pending journal entries: 0"), "{idle}");

    let busy = format_status(&StatusInfo {
        agent_version: "1.2.3".to_string(),
        active_game: Some(Game::Valorant),
        pending_entries: 4,
        ..Default::default()
    });
    assert!(busy.contains("active game: valorant"), "{busy}");
    assert!(busy.contains("pending journal entries: 4"), "{busy}");

    let full = format_status(&StatusInfo {
        agent_version: "1.2.3".to_string(),
        elevated: true,
        adapter_guid: Some("{AAAA}".to_string()),
        active_scheme: Some("381b4222".to_string()),
        test_tweak: Some("timer_res".to_string()),
        armed_stretch: Some(Game::Fortnite),
        capabilities: p0und_core::ipc::Capabilities {
            bench_tweak: true,
            ..Default::default()
        },
        ..Default::default()
    });
    for want in [
        "elevated: yes",
        "adapter: {AAAA}",
        "power scheme: 381b4222",
        "test tweak applied: timer_res",
        "stretch armed for: fortnite",
        "test tweaks yes",
        "vibrance no",
    ] {
        assert!(full.contains(want), "{want}: {full}");
    }
    assert!(
        idle.contains("elevated: no") && idle.contains("adapter: not known yet"),
        "{idle}"
    );
}

#[test]
fn format_pending_lists_ids_and_scopes() {
    assert_eq!(format_pending(&[]), "pending journal entries: 0");
    let text = format_pending(&[
        entry(
            3,
            "timer-res",
            Scope::Session {
                game: Game::Fortnite,
            },
        ),
        entry(7, "power-plan", Scope::Standing),
    ]);
    assert!(text.starts_with("pending journal entries: 2"), "{text}");
    assert!(text.contains("#3 timer-res (session: fortnite)"), "{text}");
    assert!(text.contains("#7 power-plan (standing)"), "{text}");
}

// ------------------------------------------------------- task XML etc.

const EXE: &str = r"C:\Program Files\p0und\p0und-agent.exe";
const USER: &str = r"DESKTOP-1\testuser";

#[test]
fn task_xml_golden_snapshot() {
    let want = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n",
        "<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n",
        "  <RegistrationInfo>\n",
        "    <Description>Starts the p0und tweaks background agent at logon.</Description>\n",
        "  </RegistrationInfo>\n",
        "  <Triggers>\n",
        "    <LogonTrigger>\n",
        "      <Enabled>true</Enabled>\n",
        "      <UserId>DESKTOP-1\\testuser</UserId>\n",
        "    </LogonTrigger>\n",
        "  </Triggers>\n",
        "  <Principals>\n",
        "    <Principal id=\"Author\">\n",
        "      <UserId>DESKTOP-1\\testuser</UserId>\n",
        "      <LogonType>InteractiveToken</LogonType>\n",
        "      <RunLevel>HighestAvailable</RunLevel>\n",
        "    </Principal>\n",
        "  </Principals>\n",
        "  <Settings>\n",
        "    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n",
        "    <Priority>5</Priority>\n",
        "    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n",
        "    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n",
        "    <StartWhenAvailable>true</StartWhenAvailable>\n",
        "    <Enabled>true</Enabled>\n",
        "    <Hidden>false</Hidden>\n",
        "    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n",
        "    <RestartOnFailure>\n",
        "      <Interval>PT1M</Interval>\n",
        "      <Count>3</Count>\n",
        "    </RestartOnFailure>\n",
        "  </Settings>\n",
        "  <Actions Context=\"Author\">\n",
        "    <Exec>\n",
        "      <Command>C:\\Program Files\\p0und\\p0und-agent.exe</Command>\n",
        "      <WorkingDirectory>C:\\Program Files\\p0und</WorkingDirectory>\n",
        "    </Exec>\n",
        "  </Actions>\n",
        "</Task>\n",
    );
    assert_eq!(task_xml(Path::new(EXE), USER), want);
}

#[test]
fn task_xml_key_settings() {
    let x = task_xml(Path::new(EXE), USER);
    assert!(x.contains("<RunLevel>HighestAvailable</RunLevel>"));
    assert!(x.contains("<LogonTrigger>"));
    assert!(x.contains("<RestartOnFailure>"));
    assert!(x.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
    assert!(x.contains("<LogonType>InteractiveToken</LogonType>"));
    assert!(x.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
    assert!(x.contains("<Count>3</Count>"));
    assert!(x.contains("<Interval>PT1M</Interval>"));
    // No arguments element: the agent takes none for a normal start.
    assert!(!x.contains("<Arguments>"));
}

#[test]
fn task_xml_escapes_path_and_user() {
    let exe = Path::new(r"C:\Tom & Jerry's <apps>\p0und-agent.exe");
    let x = task_xml(exe, r#"PC\o"brien&co"#);
    assert!(x.contains(r"C:\Tom &amp; Jerry&apos;s &lt;apps&gt;\p0und-agent.exe</Command>"));
    assert!(
        x.contains(r"<WorkingDirectory>C:\Tom &amp; Jerry&apos;s &lt;apps&gt;</WorkingDirectory>")
    );
    assert!(x.contains("<UserId>PC\\o&quot;brien&amp;co</UserId>"));
    assert!(!x.contains("Jerry's"));
    assert!(!x.contains("o\"brien"));
}

#[test]
fn schtasks_arguments() {
    assert_eq!(
        schtasks_create_args(Path::new(r"C:\t\x.xml")),
        args(&["/Create", "/TN", "p0und-agent", "/XML", r"C:\t\x.xml", "/F"])
    );
    assert_eq!(
        schtasks_delete_args(),
        args(&["/Delete", "/TN", "p0und-agent", "/F"])
    );
    assert_eq!(
        schtasks_query_args(),
        args(&["/Query", "/TN", "p0und-agent"])
    );
    assert_eq!(
        schtasks_run_hint(),
        "Log off/on or run: schtasks /Run /TN p0und-agent"
    );
}

#[test]
fn utf16le_with_bom_bytes() {
    assert_eq!(utf16le_with_bom(""), vec![0xFF, 0xFE]);
    assert_eq!(
        utf16le_with_bom("A\u{e9}\u{1F600}"),
        vec![0xFF, 0xFE, 0x41, 0x00, 0xE9, 0x00, 0x3D, 0xD8, 0x00, 0xDE]
    );
}

// --------------------------------------------- install orchestration

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Write(Vec<u8>),
    Run(PathBuf, Vec<String>),
    Remove(PathBuf),
}

struct FakeEnv {
    elevated: bool,
    /// Answer of `is_admin_protected` (the fake agent path is arbitrary).
    protected: bool,
    agent: io::Result<PathBuf>,
    calls: RefCell<Vec<Call>>,
    /// Results for successive `run` calls; success when exhausted.
    runs: RefCell<Vec<RunOutput>>,
    /// Answer of `pending_journal_entries`.
    pending: Option<usize>,
}

impl FakeEnv {
    fn new(elevated: bool) -> FakeEnv {
        FakeEnv {
            elevated,
            protected: true,
            agent: Ok(PathBuf::from(EXE)),
            calls: RefCell::new(Vec::new()),
            runs: RefCell::new(Vec::new()),
            pending: Some(0),
        }
    }
    fn calls(&self) -> Vec<Call> {
        self.calls.borrow().clone()
    }
}

fn run_ok() -> RunOutput {
    RunOutput {
        code: Some(0),
        stdout: "SUCCESS: done.".to_string(),
        stderr: String::new(),
    }
}

fn run_fail(msg: &str) -> RunOutput {
    RunOutput {
        code: Some(1),
        stdout: String::new(),
        stderr: msg.to_string(),
    }
}

const FAKE_SCHTASKS: &str = r"C:\Windows\System32\schtasks.exe";
const FAKE_TEMP: &str = r"C:\Temp\p0und-task-1.xml";

impl InstallEnv for FakeEnv {
    fn agent_exe(&self) -> io::Result<PathBuf> {
        match &self.agent {
            Ok(p) => Ok(p.clone()),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        }
    }
    fn current_user(&self) -> io::Result<String> {
        Ok(USER.to_string())
    }
    fn is_elevated(&self) -> bool {
        self.elevated
    }
    fn is_admin_protected(&self, _path: &Path) -> bool {
        self.protected
    }
    fn pending_journal_entries(&self) -> Option<usize> {
        self.pending
    }
    fn schtasks_exe(&self) -> PathBuf {
        PathBuf::from(FAKE_SCHTASKS)
    }
    fn write_temp_file(&self, bytes: &[u8]) -> io::Result<PathBuf> {
        self.calls.borrow_mut().push(Call::Write(bytes.to_vec()));
        Ok(PathBuf::from(FAKE_TEMP))
    }
    fn remove_temp_file(&self, path: &Path) -> io::Result<()> {
        self.calls
            .borrow_mut()
            .push(Call::Remove(path.to_path_buf()));
        Ok(())
    }
    fn run(&self, program: &Path, args: &[String]) -> io::Result<RunOutput> {
        self.calls
            .borrow_mut()
            .push(Call::Run(program.to_path_buf(), args.to_vec()));
        let mut runs = self.runs.borrow_mut();
        Ok(if runs.is_empty() {
            run_ok()
        } else {
            runs.remove(0)
        })
    }
}

#[test]
fn install_dry_run_prints_the_plan_and_records_no_calls() {
    for elevated in [false, true] {
        let env = FakeEnv::new(elevated);
        let out = install(
            &TaskOpts {
                yes: false,
                allow_user_writable: false,
            },
            &env,
        )
        .unwrap();
        assert!(out.contains(&task_xml(Path::new(EXE), USER)), "{out}");
        assert!(out.contains(FAKE_SCHTASKS), "{out}");
        assert!(out.contains("/Create /TN p0und-agent /XML"), "{out}");
        assert!(out.contains("/F"), "{out}");
        assert!(out.contains(EXE), "{out}");
        assert!(out.contains(USER), "{out}");
        assert!(out.contains("--yes"), "{out}");
        assert!(
            out.contains("Re-run with --yes to register the task."),
            "{out}"
        );
        assert!(
            out.contains(if elevated {
                "elevated: yes"
            } else {
                "elevated: no"
            }),
            "{out}"
        );
        assert_eq!(env.calls(), vec![], "dry run must have no side effects");
    }
}

#[test]
fn install_yes_without_elevation_errors_and_records_nothing() {
    let env = FakeEnv::new(false);
    let e = install(
        &TaskOpts {
            yes: true,
            allow_user_writable: false,
        },
        &env,
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 1);
    assert!(
        e.to_string().contains(
            "Registering a highest-privilege task needs an elevated terminal (Run as administrator)."
        ),
        "{e}"
    );
    assert_eq!(env.calls(), vec![]);
}

#[test]
fn install_yes_with_elevation_writes_runs_and_removes() {
    let env = FakeEnv::new(true);
    let out = install(
        &TaskOpts {
            yes: true,
            allow_user_writable: false,
        },
        &env,
    )
    .unwrap();
    let want_bytes = utf16le_with_bom(&task_xml(Path::new(EXE), USER));
    assert_eq!(
        env.calls(),
        vec![
            Call::Write(want_bytes),
            Call::Run(
                PathBuf::from(FAKE_SCHTASKS),
                schtasks_create_args(Path::new(FAKE_TEMP))
            ),
            Call::Remove(PathBuf::from(FAKE_TEMP)),
        ]
    );
    assert!(out.contains(&schtasks_run_hint()), "{out}");
}

#[test]
fn install_failure_still_removes_the_temp_file() {
    let env = FakeEnv::new(true);
    env.runs
        .borrow_mut()
        .push(run_fail("ERROR: Access is denied."));
    let e = install(
        &TaskOpts {
            yes: true,
            allow_user_writable: false,
        },
        &env,
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 1);
    assert!(e.to_string().contains("Access is denied"), "{e}");
    assert_eq!(
        env.calls().last(),
        Some(&Call::Remove(PathBuf::from(FAKE_TEMP)))
    );
}

#[test]
fn install_with_missing_agent_fails_before_doing_anything() {
    let mut env = FakeEnv::new(true);
    env.agent = Err(io::Error::new(
        io::ErrorKind::NotFound,
        "p0und-agent.exe not found next to p0und.exe",
    ));
    for yes in [false, true] {
        let e = install(
            &TaskOpts {
                yes,
                allow_user_writable: false,
            },
            &env,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 1);
        assert!(e.to_string().contains("p0und-agent.exe"), "{e}");
    }
    assert_eq!(env.calls(), vec![]);
}

#[test]
fn uninstall_dry_run_records_no_calls() {
    let env = FakeEnv::new(true);
    let out = uninstall(
        &TaskOpts {
            yes: false,
            allow_user_writable: false,
        },
        &env,
    )
    .unwrap();
    assert!(out.contains(FAKE_SCHTASKS), "{out}");
    assert!(out.contains("/Delete /TN p0und-agent /F"), "{out}");
    assert!(
        out.contains("Re-run with --yes to remove the task."),
        "{out}"
    );
    assert_eq!(env.calls(), vec![]);
}

#[test]
fn uninstall_yes_without_elevation_errors_and_records_nothing() {
    let env = FakeEnv::new(false);
    let e = uninstall(
        &TaskOpts {
            yes: true,
            allow_user_writable: false,
        },
        &env,
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 1);
    assert!(e.to_string().contains("elevated terminal"), "{e}");
    assert_eq!(env.calls(), vec![]);
}

#[test]
fn uninstall_yes_runs_delete() {
    let env = FakeEnv::new(true);
    let out = uninstall(
        &TaskOpts {
            yes: true,
            allow_user_writable: false,
        },
        &env,
    )
    .unwrap();
    assert_eq!(
        env.calls(),
        vec![Call::Run(
            PathBuf::from(FAKE_SCHTASKS),
            schtasks_delete_args()
        )]
    );
    assert!(out.contains("removed"), "{out}");
}

#[test]
fn uninstall_of_a_missing_task_is_reported_not_an_error() {
    let env = FakeEnv::new(true);
    // Delete fails, and the follow-up query fails too: not registered.
    env.runs.borrow_mut().push(run_fail(
        "ERROR: The system cannot find the file specified.",
    ));
    env.runs.borrow_mut().push(run_fail(
        "ERROR: The system cannot find the file specified.",
    ));
    let out = uninstall(
        &TaskOpts {
            yes: true,
            allow_user_writable: false,
        },
        &env,
    )
    .unwrap();
    assert!(out.contains("not registered"), "{out}");
    assert_eq!(
        env.calls(),
        vec![
            Call::Run(PathBuf::from(FAKE_SCHTASKS), schtasks_delete_args()),
            Call::Run(PathBuf::from(FAKE_SCHTASKS), schtasks_query_args()),
        ]
    );
}

#[test]
fn uninstall_real_delete_failure_is_an_error() {
    let env = FakeEnv::new(true);
    // Delete fails but the task still exists (query succeeds).
    env.runs
        .borrow_mut()
        .push(run_fail("ERROR: Access is denied."));
    let e = uninstall(
        &TaskOpts {
            yes: true,
            allow_user_writable: false,
        },
        &env,
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 1);
    assert!(e.to_string().contains("Access is denied"), "{e}");
}

// ----------------------------------------------- revert / status flows

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "p0und-cli-it-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst),
            nanos
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn reg(name: &str) -> StateKey {
    StateKey::Registry {
        hive: Hive::Hkcu,
        path: "Software\\p0und-test".to_string(),
        name: name.to_string(),
    }
}

fn new_entry(tweak: &str, scope: Scope, key: &StateKey) -> NewEntry {
    NewEntry {
        tweak_id: tweak.to_string(),
        scope,
        key: key.try_to_text().unwrap(),
        original: Some("0".to_string()),
        applied: "1".to_string(),
    }
}

/// Journal in `dir` with one Session (fortnite) and one Standing entry.
fn populate(dir: &Path) {
    let mut j = Journal::open(dir).unwrap();
    j.record_intent(new_entry(
        "sess-tweak",
        Scope::Session {
            game: Game::Fortnite,
        },
        &reg("A"),
    ))
    .unwrap();
    j.record_intent(new_entry("stand-tweak", Scope::Standing, &reg("B")))
        .unwrap();
}

/// A `SystemState` the test can still inspect after handing it over.
#[derive(Clone)]
struct Shared(Rc<RefCell<FakeSystem>>);

impl SystemState for Shared {
    fn read(&self, k: &StateKey) -> Result<Option<String>, SysError> {
        self.0.borrow().read(k)
    }
    fn write(&mut self, k: &StateKey, v: &str) -> Result<(), SysError> {
        self.0.borrow_mut().write(k, v)
    }
    fn remove(&mut self, k: &StateKey) -> Result<(), SysError> {
        self.0.borrow_mut().remove(k)
    }
}

fn applied_system() -> Shared {
    Shared(Rc::new(RefCell::new(
        FakeSystem::new().with(reg("A"), "1").with(reg("B"), "1"),
    )))
}

#[test]
fn revert_all_direct_reverts_session_and_standing_entries() {
    let d = TempDir::new();
    populate(d.path());
    let sys = applied_system();
    let report = revert_all_direct(sys.clone(), d.path()).unwrap();
    assert_eq!(report.reverted, 2);
    assert!(report.failed.is_empty());
    assert_eq!(sys.0.borrow().get(&reg("A")).map(String::as_str), Some("0"));
    assert_eq!(sys.0.borrow().get(&reg("B")).map(String::as_str), Some("0"));
    // The journal records it: a second pass finds nothing.
    let again = revert_all_direct(sys.clone(), d.path()).unwrap();
    assert_eq!(again.reverted, 0);
    assert_eq!(Journal::open(d.path()).unwrap().pending().len(), 0);
}

#[test]
fn revert_all_direct_with_empty_journal_does_nothing() {
    let d = TempDir::new();
    let sys = applied_system();
    let report = revert_all_direct(sys.clone(), d.path()).unwrap();
    assert_eq!(report.reverted, 0);
    assert!(report.failed.is_empty());
    assert_eq!(sys.0.borrow().writes(), 0);
}

static PIPE_N: AtomicU32 = AtomicU32::new(0);

/// A private pipe name, so the real agent pipe is never involved.
fn test_pipe() -> String {
    format!(
        r"\\.\pipe\p0und-cli-test-{}-{}",
        std::process::id(),
        PIPE_N.fetch_add(1, Ordering::SeqCst)
    )
}

fn text(buf: Vec<u8>) -> String {
    String::from_utf8(buf).unwrap()
}

#[test]
fn status_without_agent_reads_the_journal_and_releases_the_guard() {
    let d = TempDir::new();
    populate(d.path());
    let pipe = test_pipe();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = status_command(&pipe, d.path(), &mut out, &mut err);
    let (out, err) = (text(out), text(err));
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("agent: not running"), "{out}");
    assert!(out.contains("pending journal entries: 2"), "{out}");
    assert!(out.contains("sess-tweak"), "{out}");
    assert!(out.contains("stand-tweak"), "{out}");
    // Guard released: the name can be bound again.
    drop(PipeServer::bind(&pipe).expect("guard was not released"));
}

/// Serve exactly one request on a freshly bound private pipe. The pipe is
/// bound before this returns, so a client cannot miss it.
fn fake_agent(pipe: &str, reply: Response) -> std::thread::JoinHandle<Request> {
    let mut server = PipeServer::bind(pipe).unwrap();
    std::thread::spawn(move || {
        let mut conn = server
            .accept_timeout(5000)
            .unwrap()
            .expect("no client connected");
        let line = conn
            .recv_line_timeout(5000)
            .unwrap()
            .expect("no request line");
        let req: Request = decode(&line).unwrap();
        conn.send_line(&encode(&reply)).unwrap();
        req
    })
}

#[test]
fn status_with_agent_uses_ipc() {
    let d = TempDir::new();
    let pipe = test_pipe();
    let h = fake_agent(
        &pipe,
        Response::Status(StatusInfo {
            agent_version: "9.9.9".to_string(),
            active_game: Some(Game::Fortnite),
            pending_entries: 5,
            ..Default::default()
        }),
    );
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = status_command(&pipe, d.path(), &mut out, &mut err);
    let (out, err) = (text(out), text(err));
    assert_eq!(code, 0, "{err}");
    assert_eq!(h.join().unwrap(), Request::Status);
    assert!(out.contains("version 9.9.9"), "{out}");
    assert!(out.contains("active game: fortnite"), "{out}");
    assert!(!out.contains("not running"), "{out}");
    // The journal was never opened while an agent runs.
    assert!(!d.path().join("journal.jsonl").exists());
}

#[test]
fn revert_all_without_agent_reverts_directly_while_holding_the_guard() {
    let d = TempDir::new();
    populate(d.path());
    let pipe = test_pipe();
    let sys = applied_system();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let pipe2 = pipe.clone();
    let sys2 = sys.clone();
    let code = revert_all_command(
        &pipe,
        d.path(),
        move || {
            // Called after the guard is taken: nobody else can own the pipe.
            let e = PipeServer::bind(&pipe2).err().expect("guard not held");
            assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
            sys2
        },
        &mut out,
        &mut err,
    );
    let (out, err) = (text(out), text(err));
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("reverted 2, failed 0"), "{out}");
    assert_eq!(sys.0.borrow().get(&reg("A")).map(String::as_str), Some("0"));
    drop(PipeServer::bind(&pipe).expect("guard was not released"));
}

#[test]
fn revert_all_direct_failure_exits_one_and_lists_failures() {
    let d = TempDir::new();
    populate(d.path());
    let pipe = test_pipe();
    let sys = applied_system();
    sys.0.borrow_mut().fail_next_write();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let sys2 = sys.clone();
    let code = revert_all_command(&pipe, d.path(), move || sys2, &mut out, &mut err);
    let out = text(out);
    assert_eq!(code, 1);
    assert!(out.contains("reverted 1, failed 1"), "{out}");
    assert!(out.contains("entry #"), "{out}");
}

#[test]
fn revert_all_with_agent_sends_revert_all() {
    let d = TempDir::new();
    let pipe = test_pipe();
    let h = fake_agent(&pipe, Response::Ok);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = revert_all_command(
        &pipe,
        d.path(),
        || -> FakeSystem { panic!("must not build a system when an agent runs") },
        &mut out,
        &mut err,
    );
    assert_eq!(code, 0, "{}", text(err));
    assert_eq!(h.join().unwrap(), Request::RevertAll);
    assert!(text(out).contains("reverted everything"));
    assert!(!d.path().join("journal.jsonl").exists());
}

#[test]
fn revert_all_with_agent_error_exits_one() {
    let d = TempDir::new();
    let pipe = test_pipe();
    let h = fake_agent(&pipe, Response::Error("2 entries failed".to_string()));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = revert_all_command(
        &pipe,
        d.path(),
        || -> FakeSystem { panic!("must not build a system when an agent runs") },
        &mut out,
        &mut err,
    );
    h.join().unwrap();
    assert_eq!(code, 1);
    let combined = format!("{}{}", text(out), text(err));
    assert!(combined.contains("2 entries failed"), "{combined}");
}

// ------------------------------------------- admin-protected path check

fn fake_env_vars(name: &str) -> Option<std::ffi::OsString> {
    match name {
        "ProgramFiles" => Some(r"C:\Program Files".into()),
        "ProgramFiles(x86)" => Some(r"C:\Program Files (x86)".into()),
        "SystemRoot" => Some(r"C:\Windows".into()),
        _ => None,
    }
}

fn protected(p: &str) -> bool {
    path_is_admin_protected_with(Path::new(p), &fake_env_vars)
}

#[test]
fn protected_paths_are_under_program_files_or_system_root() {
    assert!(protected(r"C:\Program Files\p0und\p0und-agent.exe"));
    assert!(protected(r"C:\Program Files (x86)\p0und\p0und-agent.exe"));
    assert!(protected(r"C:\Windows\System32\p0und-agent.exe"));
    // Case-insensitive, forward slashes, verbatim prefix, doubled separators.
    assert!(protected(r"c:\program files\P0UND\p0und-agent.exe"));
    assert!(protected("C:/Program Files/p0und/p0und-agent.exe"));
    assert!(protected(r"\\?\C:\Program Files\p0und\p0und-agent.exe"));
    assert!(protected(r"C:\Program Files\\p0und\p0und-agent.exe"));
}

#[test]
fn unprotected_paths_are_refused_by_the_heuristic() {
    assert!(!protected(
        r"C:\dev\p0und-tweaks\target\debug\p0und-agent.exe"
    ));
    assert!(!protected(r"C:\Users\testuser\p0und-agent.exe"));
    // Sibling folders that merely share a prefix are not under the root.
    assert!(!protected(r"C:\Program Files Evil\p0und-agent.exe"));
    assert!(!protected(r"C:\Program Files (x86)x\p0und-agent.exe"));
    assert!(!protected(r"C:\WindowsOld\p0und-agent.exe"));
    // The root itself and relative paths do not count.
    assert!(!protected(r"C:\Program Files"));
    assert!(!protected(r"Program Files\p0und\p0und-agent.exe"));
    // Other drives.
    assert!(!protected(r"D:\Program Files\p0und\p0und-agent.exe"));
    assert!(!protected(""));
}

#[test]
fn dot_dot_tricks_are_not_protected() {
    assert!(!protected(
        r"C:\Program Files\..\Users\testuser\p0und-agent.exe"
    ));
    assert!(!protected(
        r"C:\Users\testuser\..\..\Program Files\p0und-agent.exe"
    ));
    assert!(!protected(r"\\?\C:\Program Files\..\dev\p0und-agent.exe"));
}

#[test]
fn missing_env_variables_protect_nothing() {
    let none = |_: &str| None;
    assert!(!path_is_admin_protected_with(
        Path::new(r"C:\Program Files\p0und\p0und-agent.exe"),
        &none
    ));
    let empty = |_: &str| Some(std::ffi::OsString::new());
    assert!(!path_is_admin_protected_with(
        Path::new(r"C:\anything\p0und-agent.exe"),
        &empty
    ));
}

#[test]
fn nonexistent_path_is_not_protected_by_the_real_check() {
    // Canonicalisation fails for a path that does not exist: answer is "no".
    assert!(!path_is_admin_protected(Path::new(
        r"C:\Program Files\p0und-does-not-exist-12345\p0und-agent.exe"
    )));
}

// --------------------------------------- user-writable path acknowledgement

fn opts(yes: bool, allow: bool) -> TaskOpts {
    TaskOpts {
        yes,
        allow_user_writable: allow,
    }
}

const WARNING_MARK: &str = "WARNING";

#[test]
fn protected_path_with_yes_proceeds_without_a_warning() {
    let env = FakeEnv::new(true);
    let out = install(&opts(true, false), &env).unwrap();
    assert_eq!(env.calls().len(), 3);
    assert!(!out.contains(WARNING_MARK), "{out}");
}

#[test]
fn unprotected_path_with_yes_but_no_flag_refuses_and_records_nothing() {
    let mut env = FakeEnv::new(true);
    env.protected = false;
    let e = install(&opts(true, false), &env).unwrap_err();
    assert_eq!(e.exit_code(), 1);
    let msg = e.to_string();
    assert!(msg.contains(WARNING_MARK), "{msg}");
    assert!(msg.contains("--allow-user-writable-path"), "{msg}");
    assert!(msg.contains(r"C:\Program Files\p0und"), "{msg}");
    assert_eq!(env.calls(), vec![]);
}

#[test]
fn unprotected_path_with_yes_and_flag_proceeds_and_warns_once() {
    let mut env = FakeEnv::new(true);
    env.protected = false;
    let out = install(&opts(true, true), &env).unwrap();
    assert_eq!(env.calls().len(), 3);
    assert_eq!(out.matches(WARNING_MARK).count(), 1, "{out}");
    assert!(out.contains(&schtasks_run_hint()), "{out}");
}

#[test]
fn dry_run_warns_only_for_unprotected_paths_and_has_no_side_effects() {
    for allow in [false, true] {
        let env = FakeEnv::new(true);
        let out = install(&opts(false, allow), &env).unwrap();
        assert!(!out.contains(WARNING_MARK), "{out}");
        assert_eq!(env.calls(), vec![]);

        let mut env = FakeEnv::new(false);
        env.protected = false;
        let out = install(&opts(false, allow), &env).unwrap();
        assert!(out.contains(WARNING_MARK), "{out}");
        assert!(out.contains("every logon"), "{out}");
        assert!(out.contains("replace"), "{out}");
        assert!(out.contains(r"C:\Program Files\p0und"), "{out}");
        assert!(out.contains("--allow-user-writable-path"), "{out}");
        assert!(out.contains(&task_xml(Path::new(EXE), USER)), "{out}");
        assert_eq!(env.calls(), vec![]);
    }
}

#[test]
fn uninstall_ignores_the_path_check() {
    let mut env = FakeEnv::new(true);
    env.protected = false;
    let out = uninstall(&opts(true, false), &env).unwrap();
    assert!(!out.contains(WARNING_MARK), "{out}");
}

// ------------------------------------------------ real temp-file handling

#[test]
fn real_temp_file_is_held_against_writers_deleters_and_renamers() {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    const READ: u32 = 1;
    const WRITE: u32 = 2;
    const DELETE: u32 = 4;
    const SHARING_VIOLATION: i32 = 32;

    let env = p0und_cli::RealEnv::default();
    let bytes = utf16le_with_bom("<Task>hello</Task>");
    let path = env.write_temp_file(&bytes).unwrap();

    // Content is as written and the file lives in a fresh subdirectory.
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let dir = path.parent().unwrap().to_path_buf();
    assert!(dir.starts_with(std::env::temp_dir()));
    assert_ne!(dir, std::env::temp_dir());

    // Readers succeed, whatever sharing they ask for (schtasks must work).
    for share in [READ, READ | WRITE | DELETE] {
        OpenOptions::new()
            .read(true)
            .share_mode(share)
            .open(&path)
            .unwrap_or_else(|e| panic!("reader with share {share} failed: {e}"));
    }
    // Writers, deleters and renamers are locked out.
    let w = OpenOptions::new()
        .write(true)
        .share_mode(READ | WRITE | DELETE)
        .open(&path)
        .unwrap_err();
    assert_eq!(w.raw_os_error(), Some(SHARING_VIOLATION), "{w}");
    let d = std::fs::remove_file(&path).unwrap_err();
    assert_eq!(d.raw_os_error(), Some(SHARING_VIOLATION), "{d}");
    let r = std::fs::rename(&path, dir.join("renamed.xml")).unwrap_err();
    assert_eq!(r.raw_os_error(), Some(SHARING_VIOLATION), "{r}");

    // Releasing removes the file and its private directory.
    env.remove_temp_file(&path).unwrap();
    assert!(!path.exists());
    assert!(!dir.exists());
}

#[test]
fn real_temp_files_get_distinct_private_directories() {
    let a = p0und_cli::RealEnv::default();
    let b = p0und_cli::RealEnv::default();
    let pa = a.write_temp_file(b"a").unwrap();
    let pb = b.write_temp_file(b"b").unwrap();
    assert_ne!(pa.parent(), pb.parent());
    a.remove_temp_file(&pa).unwrap();
    b.remove_temp_file(&pb).unwrap();
}

#[test]
fn status_shows_the_idle_mode_and_warns_in_the_polling_fallback() {
    let etw = format_status(&StatusInfo {
        idle_mode: "etw".to_string(),
        ..Default::default()
    });
    assert!(etw.contains("idle mode: etw"), "{etw}");
    assert!(!etw.contains("exceed"), "{etw}");
    let polling = format_status(&StatusInfo {
        idle_mode: "polling".to_string(),
        idle_over_budget: true,
        active_tweaks: Vec::new(),
        ..Default::default()
    });
    assert!(
        polling.contains("polling fallback: idle CPU may exceed the budget"),
        "{polling}"
    );
    assert!(polling.contains("ETW starts"), "{polling}");
}

#[test]
fn uninstall_says_how_many_entries_are_pending_and_never_reverts() {
    for (pending, needle) in [
        (Some(3), "Pending journal entries: 3"),
        (Some(0), "Pending journal entries: 0"),
        (None, "Pending journal entries: unknown"),
    ] {
        for yes in [false, true] {
            let mut env = FakeEnv::new(true);
            env.pending = pending;
            let out = uninstall(
                &TaskOpts {
                    yes,
                    allow_user_writable: false,
                },
                &env,
            )
            .unwrap();
            assert!(out.contains(needle), "{out}");
            if pending != Some(0) {
                assert!(out.contains("p0und revert --all"), "{out}");
            }
            // Only the schtasks delete may run.
            for c in env.calls() {
                if let Call::Run(_, args) = c {
                    assert_eq!(args[0], "/Delete", "{args:?}");
                }
            }
        }
    }
}

#[test]
fn task_xml_has_a_normal_priority_and_strip_verbatim_gives_a_plain_path() {
    let xml = task_xml(Path::new(EXE), USER);
    assert!(xml.contains("<Priority>5</Priority>"), "{xml}");
    // Two backslashes spelled with a char code, so no escaping is needed.
    let bs = '\u{5c}';
    let verbatim = format!("{bs}{bs}?{bs}");
    assert_eq!(
        p0und_cli::task::strip_verbatim(Path::new(&format!(
            r"{verbatim}C:\Program Files\p0und\p0und-agent.exe"
        ))),
        PathBuf::from(r"C:\Program Files\p0und\p0und-agent.exe")
    );
    assert_eq!(
        p0und_cli::task::strip_verbatim(Path::new(&format!(r"{verbatim}UNC\srv\share\a.exe"))),
        PathBuf::from(format!(r"{bs}{bs}srv\share\a.exe"))
    );
    assert_eq!(
        p0und_cli::task::strip_verbatim(Path::new(r"C:\plain\a.exe")),
        PathBuf::from(r"C:\plain\a.exe")
    );
    // A real existing file: no verbatim prefix in the result.
    let me = std::env::current_exe().unwrap();
    assert!(!p0und_cli::task::canonical_exe(&me)
        .to_string_lossy()
        .starts_with(&verbatim));
}
