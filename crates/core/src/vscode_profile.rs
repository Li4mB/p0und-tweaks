//! A lean VS Code settings profile for gaming sessions, plus Defender
//! exclusion advice text.
//!
//! The profile is written to a file the user imports by hand; this app never
//! edits VS Code's own files. Defender advice is text only; nothing runs.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

const PROFILE_FILE: &str = "p0und-gaming.code-profile";
const PROFILE_NAME: &str = "p0und gaming";
const MAX_ADVICE_PATHS: usize = 20;

/// VS Code settings that cut background work while a game is running: fewer
/// file watchers on heavy build directories, no git auto-fetch, no extension
/// update checks, no telemetry or experiments, no minimap, a capped
/// TypeScript server.
pub fn gaming_settings() -> Value {
    let watcher: Map<String, Value> = [
        "**/node_modules/**",
        "**/target/**",
        "**/.git/objects/**",
        "**/.git/subtree-cache/**",
        "**/dist/**",
        "**/.next/**",
    ]
    .into_iter()
    .map(|g| (g.to_string(), Value::Bool(true)))
    .collect();
    json!({
        "files.watcherExclude": watcher,
        "search.exclude": {
            "**/node_modules": true,
            "**/target": true,
        },
        "git.autofetch": false,
        "git.autoRepositoryDetection": "openEditors",
        "extensions.autoUpdate": false,
        "extensions.autoCheckUpdates": false,
        "telemetry.telemetryLevel": "off",
        "update.mode": "manual",
        "typescript.tsserver.maxTsServerMemory": 2048,
        "editor.minimap.enabled": false,
        "workbench.enableExperiments": false,
    })
}

/// The `.code-profile` document for [`gaming_settings`].
///
/// This follows VS Code's profile export format, which nests JSON inside
/// strings: `{"name": ..., "settings": "<JSON string>", "extensions": "[]"}`
/// where the `settings` string is itself JSON of the form
/// `{"settings": "<settings.json text as a string>"}`. It is built with
/// serde_json so every level is escaped correctly.
///
/// Not every setting takes effect inside a profile: `update.mode`,
/// `extensions.autoUpdate`, `extensions.autoCheckUpdates`,
/// `telemetry.telemetryLevel` and `workbench.enableExperiments` are
/// application-scoped in VS Code and may be ignored in a non-default profile.
/// The watcher, search, git, minimap and tsserver settings are the load-bearing
/// ones; the rest are best-effort.
///
/// The profile contains NO extensions (`"[]"`): the user keeps extensions off
/// or adds only essentials. The user imports the file manually with
/// "Profiles: Import Profile..." in VS Code; this app never edits VS Code's
/// own files.
///
/// A serialization failure is returned, never replaced by an empty settings
/// text.
pub fn gaming_profile_json() -> Result<String, serde_json::Error> {
    let settings_text = serde_json::to_string_pretty(&gaming_settings())?;
    let settings_field = json!({ "settings": settings_text }).to_string();
    Ok(json!({
        "name": PROFILE_NAME,
        "settings": settings_field,
        "extensions": "[]",
    })
    .to_string())
}

/// Write [`gaming_profile_json`] to `<dir>/p0und-gaming.code-profile`
/// (creating `dir`) via a temp file in the same directory and a rename, so a
/// reader never sees a half-written file. Returns the path.
pub fn write_gaming_profile(dir: &Path) -> io::Result<PathBuf> {
    let json = gaming_profile_json().map_err(io::Error::other)?;
    std::fs::create_dir_all(dir)?;
    let target = dir.join(PROFILE_FILE);
    crate::safefile::write_atomic(&target, json.as_bytes())?;
    Ok(target)
}

/// Characters that never belong in an advice path: control characters,
/// PowerShell metacharacters and wildcards, typographic quotes (PowerShell
/// reads them as quote marks) and invisible or bidirectional-control
/// characters that can disguise what a path says.
fn is_unsafe_path_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '`' | '$'
                | '*'
                | '?'
                | '\u{2018}'..='\u{201b}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        )
}

/// Validate `p` and return its normalised form: `/` read as `\`, repeated
/// separators collapsed, trailing separators dropped. Rejects anything that
/// could exclude far more than one project folder.
fn normalise_advice_path(p: &str) -> Result<String, String> {
    if p.trim().is_empty() {
        return Err("path is empty".to_string());
    }
    if p != p.trim() {
        return Err(format!("path {p:?} has leading or trailing spaces"));
    }
    if let Some(c) = p.chars().find(|&c| is_unsafe_path_char(c)) {
        return Err(format!(
            "path {p:?} contains the unsupported character {c:?}"
        ));
    }
    let s = p.replace('/', "\\");
    let b = s.as_bytes();
    let (prefix, rest, min_components) =
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            (s[..2].to_string(), &s[3..], 1)
        } else if s.starts_with("\\\\") && b.len() > 2 && !matches!(b[2], b'?' | b'.' | b'\\') {
            // server, share and at least one folder.
            ("\\".to_string(), &s[2..], 3)
        } else {
            return Err(format!("path {p:?} is not an absolute Windows path"));
        };
    let parts: Vec<&str> = rest.split('\\').filter(|c| !c.is_empty()).collect();
    for c in &parts {
        // Windows drops trailing dots and spaces, so `..`, `...` and `a ` all
        // mean something other than what they look like. `:` would select a
        // stream or a second drive.
        if c.ends_with(['.', ' ']) || c.contains(':') {
            return Err(format!("path {p:?} has the unsupported component {c:?}"));
        }
    }
    if parts.len() < min_components {
        return Err(format!(
            "path {p:?} is a whole drive or share; exclude a folder"
        ));
    }
    if prefix.len() == 2 {
        // Drive path: system roots are rejected themselves, and everything
        // under \Windows too. Folders strictly below the others are fine.
        let first = parts[0].to_lowercase();
        let depth = parts.len();
        let too_broad = match first.as_str() {
            "windows" => true,
            "users" => depth <= 2,
            "program files" | "program files (x86)" | "programdata" => depth == 1,
            _ => false,
        };
        if too_broad {
            return Err(format!(
                "path {p:?} is a system folder or profile root; exclude a project folder below it"
            ));
        }
    }
    Ok(format!("{prefix}\\{}", parts.join("\\")))
}

/// Copy-paste PowerShell lines that add Defender path exclusions, preceded by
/// a security trade-off note. Returns text only; nothing is executed and the
/// app never changes Defender. Paths are single-quoted with embedded single
/// quotes doubled. Each path is normalised first (`/` becomes `\`, repeated
/// and trailing separators dropped) and the normalised form is what appears
/// in the output. Rejected: no paths, more than 20, and any path that is
/// empty, relative, has a `.`/`..` or trailing-dot component, names a whole
/// drive or UNC share, is a system root (`\Windows` and anything under it,
/// `\Users` and its per-user folders, `\Program Files`, `\Program Files
/// (x86)`, `\ProgramData`, on any drive), or has control characters, line
/// breaks, invisible or bidi characters, a backtick, `$`, wildcards or
/// typographic quotes (PowerShell reads those as quote marks).
pub fn defender_exclusion_advice(paths: &[&str]) -> Result<String, String> {
    if paths.is_empty() {
        return Err("no paths given".to_string());
    }
    if paths.len() > MAX_ADVICE_PATHS {
        return Err(format!(
            "too many paths: {} (at most {MAX_ADVICE_PATHS})",
            paths.len()
        ));
    }
    let normalised = paths
        .iter()
        .map(|p| normalise_advice_path(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = String::from(
        "SECURITY TRADE-OFF: a Microsoft Defender exclusion stops Defender scanning that folder, \
so malware placed there is not caught. Prefer a Dev Drive with Defender performance mode, \
which keeps protection on. This app never changes Defender; if you accept the trade-off, \
run these lines yourself in an elevated PowerShell:\n",
    );
    for p in &normalised {
        out.push_str(&format!(
            "Add-MpPreference -ExclusionPath '{}'\n",
            p.replace('\'', "''")
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn inner_settings() -> Value {
        let outer: Value = serde_json::from_str(&gaming_profile_json().unwrap()).unwrap();
        let mid: Value = serde_json::from_str(outer["settings"].as_str().unwrap()).unwrap();
        serde_json::from_str(mid["settings"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn settings_contain_the_required_keys() {
        let s = gaming_settings();
        let w = &s["files.watcherExclude"];
        for g in [
            "**/node_modules/**",
            "**/target/**",
            "**/.git/objects/**",
            "**/.git/subtree-cache/**",
            "**/dist/**",
            "**/.next/**",
        ] {
            assert_eq!(w[g], Value::Bool(true), "{g}");
        }
        assert_eq!(s["search.exclude"]["**/node_modules"], Value::Bool(true));
        assert_eq!(s["search.exclude"]["**/target"], Value::Bool(true));
        assert_eq!(s["git.autofetch"], Value::Bool(false));
        assert_eq!(s["git.autoRepositoryDetection"], "openEditors");
        assert_eq!(s["extensions.autoUpdate"], Value::Bool(false));
        assert_eq!(s["extensions.autoCheckUpdates"], Value::Bool(false));
        assert_eq!(s["telemetry.telemetryLevel"], "off");
        assert_eq!(s["update.mode"], "manual");
        assert_eq!(s["typescript.tsserver.maxTsServerMemory"], 2048);
        assert_eq!(s["editor.minimap.enabled"], Value::Bool(false));
        assert_eq!(s["workbench.enableExperiments"], Value::Bool(false));
        assert!(s.get("files.watcherInclude").is_none());
    }

    #[test]
    fn profile_json_has_the_nested_string_shape() {
        let outer: Value = serde_json::from_str(&gaming_profile_json().unwrap()).unwrap();
        assert_eq!(outer["name"], "p0und gaming");
        assert_eq!(outer["extensions"], "[]");
        let settings = outer["settings"].as_str().expect("settings is a string");
        let mid: Value = serde_json::from_str(settings).unwrap();
        let inner = mid["settings"]
            .as_str()
            .expect("inner settings is a string");
        let parsed: Value = serde_json::from_str(inner).unwrap();
        assert_eq!(parsed, gaming_settings());
        for g in ["**/node_modules/**", "**/target/**", "**/.git/objects/**"] {
            assert_eq!(parsed["files.watcherExclude"][g], Value::Bool(true), "{g}");
        }
        assert_eq!(inner_settings(), gaming_settings());
    }

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Dir {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "p0und-vscode-ut-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            Dir(p)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn write_creates_dir_writes_parseable_file_and_leaves_no_temp() {
        let d = Dir::new();
        let target = d.0.join("nested").join("vscode");
        let path = write_gaming_profile(&target).unwrap();
        assert_eq!(path, target.join("p0und-gaming.code-profile"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, gaming_profile_json().unwrap());
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["name"], "p0und gaming");
        let names: Vec<String> = std::fs::read_dir(&target)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["p0und-gaming.code-profile".to_string()]);
        // Overwrites an existing file.
        std::fs::write(&path, "stale").unwrap();
        write_gaming_profile(&target).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            gaming_profile_json().unwrap()
        );
    }

    #[test]
    fn advice_quotes_paths_and_states_the_tradeoff() {
        let a = defender_exclusion_advice(&[r"C:\dev\repo", r"D:\it's here\target"]).unwrap();
        assert!(a.contains("SECURITY TRADE-OFF"));
        assert!(a.contains("Dev Drive"));
        assert!(a.contains("never changes Defender"));
        assert!(a.contains(r"Add-MpPreference -ExclusionPath 'C:\dev\repo'"));
        assert!(a.contains(r"Add-MpPreference -ExclusionPath 'D:\it''s here\target'"));
        assert_eq!(a.matches("Add-MpPreference").count(), 2);
    }

    #[test]
    fn advice_accepts_unc_and_twenty_paths() {
        assert!(defender_exclusion_advice(&[r"\\server\share\x"]).is_ok());
        let many: Vec<String> = (0..20).map(|i| format!(r"C:\p{i}")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(defender_exclusion_advice(&refs).is_ok());
    }

    #[test]
    fn advice_normalises_and_allows_folders_below_system_roots() {
        for (input, want) in [
            (r"C:\Users\me\src\proj", r"C:\Users\me\src\proj"),
            (r"D:\dev", r"D:\dev"),
            (r"C:\Program Files\MyTool", r"C:\Program Files\MyTool"),
            (r"C:\ProgramData\x", r"C:\ProgramData\x"),
            (r"C:\Windowsish\x", r"C:\Windowsish\x"),
            (r"C:\Users2", r"C:\Users2"),
            (r"C:\dev\repo\\", r"C:\dev\repo"),
            ("c:/dev//repo/", r"c:\dev\repo"),
            (r"C:\\dev", r"C:\dev"),
            (r"\\server\share\folder", r"\\server\share\folder"),
            (r"\\server\share\a\\b\", r"\\server\share\a\b"),
        ] {
            let a = defender_exclusion_advice(&[input]).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert!(
                a.contains(&format!("Add-MpPreference -ExclusionPath '{want}'\n")),
                "{input}: {a}"
            );
        }
    }

    #[test]
    fn advice_rejects_whole_drive_traversal_and_system_roots() {
        for bad in [
            r"C:\\",
            r"C:\\\",
            r"C:\.",
            r"C:\..",
            r"C:/.",
            r"C:/..",
            r"C:\foo\..\..",
            r"C:\foo\.\bar",
            r"C:\foo\...",
            r"C:\foo \bar",
            r"C:\a:b",
            r"C:\a\D:\b",
            r"\\server",
            r"\\server\share",
            r"\\server\share\",
            r"\\server\share\..\x",
            r"C:\Windows",
            r"c:\windows\",
            r"C:\Windows\System32",
            r"C:\Windows\Temp",
            r"D:\WINDOWS\x\y",
            r"C:\Users",
            r"c:/users/",
            r"C:\Users\\",
            r"C:\Users\me",
            r"C:\Program Files",
            r"D:\program files",
            r"C:\Program Files (x86)",
            r"C:\ProgramData",
            r"E:\PROGRAMDATA\",
        ] {
            assert!(defender_exclusion_advice(&[bad]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn advice_rejects_invisible_and_bidi_characters() {
        let bad_chars: Vec<char> = ('\u{200b}'..='\u{200f}')
            .chain('\u{202a}'..='\u{202e}')
            .chain('\u{2060}'..='\u{2064}')
            .chain('\u{2066}'..='\u{2069}')
            .chain(['\u{feff}'])
            .collect();
        for c in bad_chars {
            let p = format!("C:\\dev\\a{c}b");
            assert!(defender_exclusion_advice(&[&p]).is_err(), "{c:?}");
        }
    }

    #[test]
    fn advice_rejects_unsafe_input() {
        let many: Vec<String> = (0..21).map(|i| format!(r"C:\p{i}")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(defender_exclusion_advice(&refs).is_err());
        assert!(defender_exclusion_advice(&[]).is_err());
        for bad in [
            "",
            "   ",
            r"relative\path",
            "repo",
            "./repo",
            "C:",
            r"C:\a`b",
            r"C:\",
            r"C:/",
            r"C:\*",
            r"C:\a?b",
            r"C:\a ",
            r"\\?\C:\x",
            r"\\.\pipe\x",
            "C:\\it\u{2019}s",
            r"C:\a$b",
            r"C:\a$(calc)",
            "C:\\a\nb",
            "C:\\a\rb",
            "C:\\a\tb",
            "C:\\a\0b",
            "C:\\a\u{7f}b",
            "C:\\a\u{85}b",
            "C:\\a\u{2028}b",
        ] {
            assert!(
                defender_exclusion_advice(&[r"C:\ok", bad]).is_err(),
                "{bad:?}"
            );
        }
    }
}
