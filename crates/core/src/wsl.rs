//! WSL2 resource limits through `%USERPROFILE%\.wslconfig`.
//!
//! Pure helpers: they compute the new file text and describe the tweak. The
//! write itself goes through the engine's `IniKey` path (backup, journal). The
//! app NEVER runs `wsl --shutdown`; the user restarts WSL when it suits them
//! (Docker Desktop and other WSL2 workloads keep running until then).

use std::path::{Path, PathBuf};

use crate::ini::{ini_get, ini_set};
use crate::state::StateKey;
use crate::tweak::{Cadence, Evidence, Risk, TweakSpec};

const SECTION: &str = "wsl2";
const GIB: u64 = 1024 * 1024 * 1024;

/// Parse a WSL size value to bytes.
///
/// Spellings treated as equivalent for the purpose of "is this limit already
/// set": an unsigned integer with an optional unit `B`, `KB`, `MB`, `GB` or
/// `TB` (case-insensitive, the trailing `B` may be omitted as in `8G` or
/// `512M`, at most one space between number and unit). A bare integer is
/// bytes. `GB` etc. are binary (1024-based), so `8GB` is 8589934592. This is
/// this app's reading, not a statement of everything WSL accepts. Empty text,
/// signs, decimals, other units and overflow give `None`.
pub fn parse_wsl_size_bytes(v: &str) -> Option<u64> {
    let t = v.trim();
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let n: u64 = t[..digits].parse().ok()?;
    let rest = &t[digits..];
    let unit = rest.strip_prefix(' ').unwrap_or(rest).to_ascii_lowercase();
    let mult: u64 = match unit.as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1 << 10,
        "m" | "mb" => 1 << 20,
        "g" | "gb" => 1 << 30,
        "t" | "tb" => 1 << 40,
        _ => return None,
    };
    n.checked_mul(mult)
}

/// Result of [`wslconfig_plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslPlan {
    /// The full new file text. Byte-identical to the input when `changed` is
    /// false.
    pub text: String,
    pub changed: bool,
    /// Advisory lines for the UI.
    pub notes: Vec<String>,
}

/// Compute the new `.wslconfig` text with `[wsl2] memory=<N>GB` and
/// `processors=<N>`.
///
/// A key whose existing value already means the same thing (`8gb`, `8192MB`,
/// `8589934592`, `04`) is left exactly as written, so an already-correct file
/// is not touched. Everything else (other keys, comments, other sections, line
/// endings) is preserved by `ini_set`. `memory_gb` must be 1..=256 and
/// `processors` 1..=64.
pub fn wslconfig_plan(current: &str, memory_gb: u32, processors: u32) -> Result<WslPlan, String> {
    if !(1..=256).contains(&memory_gb) {
        return Err(format!("memory_gb must be 1 to 256, got {memory_gb}"));
    }
    if !(1..=64).contains(&processors) {
        return Err(format!("processors must be 1 to 64, got {processors}"));
    }
    let want_bytes = u64::from(memory_gb) * GIB;
    let mut text = current.to_string();
    let mut notes = Vec::new();

    let existing = ini_get(current, SECTION, "memory");
    let same = existing
        .as_deref()
        .and_then(parse_wsl_size_bytes)
        .is_some_and(|b| b == want_bytes);
    if !same {
        if let Some(old) = existing.filter(|o| parse_wsl_size_bytes(o).is_none()) {
            notes.push(format!(
                "existing memory value {old:?} could not be read as a plain size (inline comments are not supported); it was replaced"
            ));
        }
        text = ini_set(&text, SECTION, "memory", &format!("{memory_gb}GB"));
    }

    let existing = ini_get(current, SECTION, "processors");
    // Plain ASCII digits only: `u64::from_str` would also accept a leading `+`.
    let parsed = existing
        .as_deref()
        .filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|p| p.parse::<u64>().ok());
    if parsed != Some(u64::from(processors)) {
        if let (Some(old), None) = (existing, parsed) {
            notes.push(format!(
                "existing processors value {old:?} could not be read as a plain number (inline comments are not supported); it was replaced"
            ));
        }
        text = ini_set(&text, SECTION, "processors", &processors.to_string());
    }

    let changed = text != current;
    if changed {
        notes.push(
            "WSL must be restarted for changes to take effect: run `wsl --shutdown` yourself when no WSL work is running"
                .to_string(),
        );
    }
    notes.push("this app never runs wsl --shutdown".to_string());
    Ok(WslPlan {
        text,
        changed,
        notes,
    })
}

/// The standing tweak that writes the two limits into `file` (see
/// [`wslconfig_path`]) through the engine's `IniKey` path, which backs the
/// file up first. WSL keeps its old limits until the user restarts it.
///
/// The values written are the literal `<N>GB` and `<N>`. Applying the spec
/// through the engine therefore rewrites a semantically equal but differently
/// spelled value (`8192MB`, `8gb`), so callers should check
/// `wslconfig_plan(..).changed` first and skip the tweak when it is false.
pub fn wsl_limits_spec(file: PathBuf, memory_gb: u32, processors: u32) -> TweakSpec {
    let key = |name: &str| StateKey::IniKey {
        file: file.clone(),
        section: SECTION.into(),
        key: name.into(),
    };
    TweakSpec {
        id: "wsl_limits",
        title: "Cap WSL2 memory and CPUs (you restart WSL yourself; the app never does)",
        risk: Risk::Low,
        evidence: Evidence::Proven,
        cadence: Cadence::Standing,
        sets: vec![
            (key("memory"), format!("{memory_gb}GB")),
            (key("processors"), processors.to_string()),
        ],
        needs_reboot: false,
        source: "Microsoft Learn, \"Advanced settings configuration in WSL\": the .wslconfig [wsl2] memory and processors options limit the WSL 2 VM; changes apply after WSL is shut down and restarted.",
        default_enabled: false,
        requires: vec![],
    }
}

/// `home/.wslconfig`.
pub fn wslconfig_path(home: &Path) -> PathBuf {
    home.join(".wslconfig")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::StateKey;
    use crate::tweak::{Cadence, Evidence, Risk};

    const GIB: u64 = 1024 * 1024 * 1024;
    const USER_FILE: &str = "[wsl2]\nmemory=8GB\nswap=8GB\nprocessors=4\n";

    #[test]
    fn parse_size_accepted_forms() {
        let table: &[(&str, u64)] = &[
            ("8GB", 8 * GIB),
            ("8gb", 8 * GIB),
            ("8Gb", 8 * GIB),
            ("8G", 8 * GIB),
            ("8 GB", 8 * GIB),
            ("8 g", 8 * GIB),
            ("  8GB  ", 8 * GIB),
            ("8192MB", 8 * GIB),
            ("8192M", 8 * GIB),
            ("512M", 512 * 1024 * 1024),
            ("8388608KB", 8 * GIB),
            ("8388608k", 8 * GIB),
            ("1TB", 1024 * GIB),
            ("1t", 1024 * GIB),
            ("8589934592", 8 * GIB),
            ("8589934592B", 8 * GIB),
            ("8589934592 b", 8 * GIB),
            ("0", 0),
            ("0GB", 0),
            ("007MB", 7 * 1024 * 1024),
        ];
        for (text, want) in table {
            assert_eq!(parse_wsl_size_bytes(text), Some(*want), "{text:?}");
        }
    }

    #[test]
    fn parse_size_rejections() {
        for bad in [
            "",
            "   ",
            "GB",
            "-1",
            "-8GB",
            "+8GB",
            "1.5GB",
            "8.0GB",
            ".5G",
            "8  GB",
            "8 \tGB",
            "8XB",
            "8GBB",
            "8GiB",
            "eight",
            "0x10",
            "8GB x",
            "8,000",
            "99999999999999999999",
            "99999999999TB",
            "17179869184GB",
            "\u{661}GB",
            "8\nGB",
        ] {
            assert_eq!(parse_wsl_size_bytes(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn users_exact_file_is_unchanged_for_8_and_4() {
        let plan = wslconfig_plan(USER_FILE, 8, 4).unwrap();
        assert!(!plan.changed);
        assert_eq!(plan.text, USER_FILE);
    }

    #[test]
    fn semantically_equal_values_leave_file_byte_identical() {
        for mem in [
            "8GB",
            "8gb",
            "8G",
            "8 GB",
            "8192MB",
            "8388608KB",
            "8589934592",
            "  8GB  ",
        ] {
            for procs in ["4", "04", "  4 "] {
                let cur = format!(
                    "; my file\r\n[WSL2]\r\nMemory = {mem}\r\nswap=8GB\r\nProcessors={procs}\r\n"
                );
                let plan = wslconfig_plan(&cur, 8, 4).unwrap();
                assert!(!plan.changed, "{mem:?} {procs:?}");
                assert_eq!(plan.text, cur, "{mem:?} {procs:?}");
            }
        }
    }

    #[test]
    fn change_keeps_swap_comment_and_crlf() {
        let cur = "# gaming box\r\n[wsl2]\r\nmemory=8GB\r\n; keep swap\r\nswap=8GB\r\nprocessors=4\r\nkernelCommandLine = quiet\r\n\r\n[experimental]\r\nautoMemoryReclaim=gradual\r\n";
        let plan = wslconfig_plan(cur, 4, 2).unwrap();
        assert!(plan.changed);
        assert_eq!(
            plan.text,
            "# gaming box\r\n[wsl2]\r\nmemory=4GB\r\n; keep swap\r\nswap=8GB\r\nprocessors=2\r\nkernelCommandLine = quiet\r\n\r\n[experimental]\r\nautoMemoryReclaim=gradual\r\n"
        );
        assert!(plan.notes.iter().any(|n| n.contains("wsl --shutdown")));
        assert!(plan.notes.iter().any(|n| n.contains("never runs")));
    }

    #[test]
    fn only_the_differing_key_is_rewritten() {
        let plan = wslconfig_plan(USER_FILE, 12, 4).unwrap();
        assert!(plan.changed);
        assert_eq!(plan.text, "[wsl2]\nmemory=12GB\nswap=8GB\nprocessors=4\n");
        let plan = wslconfig_plan(USER_FILE, 8, 6).unwrap();
        assert_eq!(plan.text, "[wsl2]\nmemory=8GB\nswap=8GB\nprocessors=6\n");
    }

    #[test]
    fn missing_section_is_created() {
        let cur = "[boot]\nsystemd=true\n";
        let plan = wslconfig_plan(cur, 6, 3).unwrap();
        assert!(plan.changed);
        assert_eq!(
            plan.text,
            "[boot]\nsystemd=true\n\n[wsl2]\nmemory=6GB\nprocessors=3\n"
        );
        let plan = wslconfig_plan("", 6, 3).unwrap();
        assert_eq!(plan.text, "[wsl2]\nmemory=6GB\nprocessors=3\n");
    }

    #[test]
    fn missing_keys_in_existing_section_are_added() {
        let plan = wslconfig_plan("[wsl2]\nswap=8GB\n", 8, 4).unwrap();
        assert_eq!(plan.text, "[wsl2]\nswap=8GB\nmemory=8GB\nprocessors=4\n");
    }

    #[test]
    fn out_of_range_inputs_are_rejected_naming_the_field() {
        for bad in [0u32, 257, u32::MAX] {
            let e = wslconfig_plan(USER_FILE, bad, 4).unwrap_err();
            assert!(e.contains("memory_gb"), "{e}");
        }
        for bad in [0u32, 65, u32::MAX] {
            let e = wslconfig_plan(USER_FILE, 8, bad).unwrap_err();
            assert!(e.contains("processors"), "{e}");
        }
        assert!(wslconfig_plan(USER_FILE, 1, 1).is_ok());
        assert!(wslconfig_plan(USER_FILE, 256, 64).is_ok());
    }

    #[test]
    fn unparsable_existing_value_is_replaced_and_noted() {
        let plan = wslconfig_plan("[wsl2]\nmemory=lots\nprocessors=many\n", 8, 4).unwrap();
        assert!(plan.changed);
        assert_eq!(plan.text, "[wsl2]\nmemory=8GB\nprocessors=4\n");
        assert!(plan
            .notes
            .iter()
            .any(|n| n.contains("memory") && n.contains("lots")));
        assert!(plan
            .notes
            .iter()
            .any(|n| n.contains("processors") && n.contains("many")));
        // A parsable value gets no such warning.
        let ok = wslconfig_plan("[wsl2]\nmemory=4GB\nprocessors=2\n", 8, 4).unwrap();
        assert!(!ok.notes.iter().any(|n| n.contains("could not be read")));
    }

    #[test]
    fn odd_input_has_exact_results() {
        let table: &[(&str, bool, &str)] = &[
            // BOM + matching values: untouched byte for byte.
            (
                "\u{feff}[wsl2]\nmemory=8GB\nprocessors=4\n",
                false,
                "\u{feff}[wsl2]\nmemory=8GB\nprocessors=4\n",
            ),
            // BOM + different values: only those lines change, BOM stays.
            (
                "\u{feff}[wsl2]\nmemory=4GB\nswap=8GB\nprocessors=2\n",
                true,
                "\u{feff}[wsl2]\nmemory=8GB\nswap=8GB\nprocessors=4\n",
            ),
            // No section at all: [wsl2] is appended.
            (
                "memory=8GB\n",
                true,
                "memory=8GB\n\n[wsl2]\nmemory=8GB\nprocessors=4\n",
            ),
            // A memory key under another section is not [wsl2]'s.
            (
                "[experimental]\nmemory=8GB\n",
                true,
                "[experimental]\nmemory=8GB\n\n[wsl2]\nmemory=8GB\nprocessors=4\n",
            ),
            ("[wsl2]", true, "[wsl2]\nmemory=8GB\nprocessors=4"),
            (
                "[wsl2]\nmemory\nprocessors\n",
                true,
                "[wsl2]\nmemory\nprocessors\nmemory=8GB\nprocessors=4\n",
            ),
            (
                "[wsl2]\nmemory=\n",
                true,
                "[wsl2]\nmemory=8GB\nprocessors=4\n",
            ),
            (
                "\r\n\r\n",
                true,
                "\r\n\r\n[wsl2]\r\nmemory=8GB\r\nprocessors=4\r\n",
            ),
            (
                "[[wsl2]]\n",
                true,
                "[[wsl2]]\n\n[wsl2]\nmemory=8GB\nprocessors=4\n",
            ),
        ];
        for (cur, changed, want) in table {
            let plan = wslconfig_plan(cur, 8, 4).unwrap();
            assert_eq!(plan.changed, *changed, "{cur:?}");
            assert_eq!(plan.text, *want, "{cur:?}");
        }
    }

    #[test]
    fn duplicate_keys_use_first_match() {
        // ini_get / ini_set only read and replace the FIRST `memory` in
        // [wsl2]; later duplicates are left alone. (Which one WSL itself
        // honours is not verified here.)
        let plan = wslconfig_plan("[wsl2]\nmemory=4GB\nmemory=8GB\nprocessors=4\n", 8, 4).unwrap();
        assert!(plan.changed);
        assert_eq!(plan.text, "[wsl2]\nmemory=8GB\nmemory=8GB\nprocessors=4\n");
        let same = "[wsl2]\nmemory=8GB\nmemory=4GB\nprocessors=4\n";
        let plan = wslconfig_plan(same, 8, 4).unwrap();
        assert!(!plan.changed);
        assert_eq!(plan.text, same);
    }

    #[test]
    fn inline_comment_value_is_unreadable_and_replaced_with_exact_note() {
        let plan = wslconfig_plan("[wsl2]\nmemory=8GB # cap\nprocessors=4\n", 8, 4).unwrap();
        assert!(plan.changed);
        assert_eq!(plan.text, "[wsl2]\nmemory=8GB\nprocessors=4\n");
        assert!(plan.notes.contains(
            &"existing memory value \"8GB # cap\" could not be read as a plain size (inline comments are not supported); it was replaced".to_string()
        ), "{:?}", plan.notes);
        let plan = wslconfig_plan("[wsl2]\nmemory=8GB\nprocessors=4 ; x\n", 8, 4).unwrap();
        assert_eq!(plan.text, "[wsl2]\nmemory=8GB\nprocessors=4\n");
        assert!(plan.notes.contains(
            &"existing processors value \"4 ; x\" could not be read as a plain number (inline comments are not supported); it was replaced".to_string()
        ), "{:?}", plan.notes);
    }

    #[test]
    fn processors_must_be_plain_digits() {
        let plan = wslconfig_plan("[wsl2]\nmemory=8GB\nprocessors=+4\n", 8, 4).unwrap();
        assert!(plan.changed);
        assert_eq!(plan.text, "[wsl2]\nmemory=8GB\nprocessors=4\n");
        assert!(plan.notes.iter().any(|n| n.contains("\"+4\"")));
        // Numerically equal spellings are left alone.
        let same = "[wsl2]\nmemory=8GB\nprocessors=04\n";
        let plan = wslconfig_plan(same, 8, 4).unwrap();
        assert!(!plan.changed);
        assert_eq!(plan.text, same);
    }

    #[test]
    fn spec_values_are_literal_so_callers_check_plan_first() {
        // The spec always writes "8GB"/"4"; a file with `8192MB` is
        // semantically equal, but applying the spec would still rewrite it.
        let s = wsl_limits_spec(PathBuf::from("x"), 8, 4);
        assert_eq!(s.sets[0].1, "8GB");
        assert!(
            !wslconfig_plan("[wsl2]\nmemory=8192MB\nprocessors=4\n", 8, 4)
                .unwrap()
                .changed
        );
    }

    #[test]
    fn spec_fields() {
        let file = PathBuf::from(r"C:\Users\x\.wslconfig");
        let s = wsl_limits_spec(file.clone(), 8, 4);
        assert_eq!(s.id, "wsl_limits");
        assert!(s.title.contains("restart"));
        assert_eq!(s.cadence, Cadence::Standing);
        assert_eq!(s.risk, Risk::Low);
        assert_eq!(s.evidence, Evidence::Proven);
        assert!(!s.needs_reboot);
        assert!(!s.default_enabled);
        assert!(s.requires.is_empty());
        assert!(s.source.contains(".wslconfig"));
        assert!(s.source.contains("Microsoft"));
        assert_eq!(s.sets.len(), 2);
        let want = |key: &str, val: &str| {
            (
                StateKey::IniKey {
                    file: file.clone(),
                    section: "wsl2".into(),
                    key: key.into(),
                },
                val.to_string(),
            )
        };
        assert_eq!(s.sets[0], want("memory", "8GB"));
        assert_eq!(s.sets[1], want("processors", "4"));
        for (_, v) in &s.sets {
            assert!(!v.contains(['\n', '\r']));
        }
    }

    #[test]
    fn wslconfig_path_is_under_home() {
        assert_eq!(
            wslconfig_path(Path::new(r"C:\Users\x")),
            Path::new(r"C:\Users\x").join(".wslconfig")
        );
    }
}
