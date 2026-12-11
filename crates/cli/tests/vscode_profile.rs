//! `p0und vscode-profile`: parsing and the command over a temporary folder.

use std::path::{Path, PathBuf};

use p0und_cli::vscode::vscode_profile_command;
use p0und_cli::{parse_args, usage, CliError, Command};

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn tmp(tag: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let p = std::env::temp_dir().join(format!(
        "p0und-vsc-test-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&p);
    p
}

#[test]
fn parses() {
    assert_eq!(
        parse_args(&args(&["vscode-profile"])).unwrap(),
        Command::VscodeProfile { out: None }
    );
    assert_eq!(
        parse_args(&args(&["vscode-profile", "--out", "d"])).unwrap(),
        Command::VscodeProfile {
            out: Some(PathBuf::from("d"))
        }
    );
    for bad in [
        &["vscode-profile", "--out"][..],
        &["vscode-profile", "x"],
        &["vscode-profile", "--out", "a", "--out", "b"],
    ] {
        let e = parse_args(&args(bad)).unwrap_err();
        assert!(matches!(e, CliError::Usage(_)), "{bad:?}");
    }
    assert!(usage().contains("p0und vscode-profile"));
}

#[test]
fn writes_the_file_prints_the_path_and_the_import_steps() {
    let default = tmp("default");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = vscode_profile_command(&default.join("vscode"), None, &mut out, &mut err);
    let text = String::from_utf8(out).unwrap();
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    let file = default.join("vscode").join("p0und-gaming.code-profile");
    assert!(file.exists());
    assert!(text.contains(&file.display().to_string()), "{text}");
    assert!(text.contains("Profiles: Import Profile"), "{text}");
    assert!(text.contains("does not change VS Code"), "{text}");

    // --out overrides the default folder.
    let other = tmp("other");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = vscode_profile_command(&default, Some(&other), &mut out, &mut err);
    assert_eq!(code, 0);
    assert!(other.join("p0und-gaming.code-profile").exists());
    let _ = std::fs::remove_dir_all(&default);
    let _ = std::fs::remove_dir_all(&other);
}

#[test]
fn failure_is_reported_clearly() {
    let base = tmp("fail");
    std::fs::create_dir_all(&base).unwrap();
    let blocker = base.join("file");
    std::fs::write(&blocker, "x").unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = vscode_profile_command(Path::new(&blocker.join("sub")), None, &mut out, &mut err);
    assert_eq!(code, 1);
    assert!(out.is_empty());
    let e = String::from_utf8(err).unwrap();
    assert!(e.contains("cannot write the profile"), "{e}");
    let _ = std::fs::remove_dir_all(&base);
}
