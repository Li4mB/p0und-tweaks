//! Minimal, byte-preserving INI editor.
//!
//! Built for Unreal-style `GameUserSettings.ini` files: section names such as
//! `[/Script/FortniteGame.FortGameUserSettings]`, keys that may repeat, CRLF
//! line endings and an optional UTF-8 BOM. Every edit changes as little as
//! possible: other lines, comments, spacing and line endings stay untouched.
//!
//! Rules shared by all three functions:
//! - Section and key names match case-insensitively.
//! - Lines whose first non-blank character is `;` or `#` are comments and
//!   never match.
//! - Only the FIRST matching key is read, replaced or removed; later
//!   duplicates are left alone. If a section name occurs more than once, the
//!   first section that contains the key wins, and a new key is added to the
//!   first section with that name.
//! - A U+FEFF before the first section header is tolerated and kept.

/// One physical line: text without its terminator, and the terminator
/// (`"\r\n"`, `"\n"` or `""` for a final line with no newline).
type Line = (String, String);

fn split_lines(text: &str) -> Vec<Line> {
    text.split_inclusive('\n')
        .map(|l| {
            if let Some(c) = l.strip_suffix("\r\n") {
                (c.to_string(), "\r\n".to_string())
            } else if let Some(c) = l.strip_suffix('\n') {
                (c.to_string(), "\n".to_string())
            } else {
                (l.to_string(), String::new())
            }
        })
        .collect()
}

fn join_lines(lines: &[Line]) -> String {
    let mut out = String::new();
    for (content, term) in lines {
        out.push_str(content);
        out.push_str(term);
    }
    out
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Section name if `content` is a `[header]` line. `first` allows a BOM.
fn header_name(content: &str, first: bool) -> Option<&str> {
    let c = if first {
        content.strip_prefix('\u{feff}').unwrap_or(content)
    } else {
        content
    };
    let t = c.trim();
    if t.len() >= 2 && t.starts_with('[') && t.ends_with(']') {
        Some(t[1..t.len() - 1].trim())
    } else {
        None
    }
}

/// Byte offset of the `=` if `content` is a non-comment line for `key`.
fn key_eq_pos(content: &str, key: &str) -> Option<usize> {
    let t = content.trim_start();
    if t.starts_with(';') || t.starts_with('#') {
        return None;
    }
    let eq = content.find('=')?;
    same_name(&content[..eq], key).then_some(eq)
}

/// `(header_line, end_line_exclusive)` for every section called `section`.
fn section_ranges(lines: &[Line], section: &str) -> Vec<(usize, usize)> {
    let headers: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, (c, _))| header_name(c, i == 0).map(|n| (i, n)))
        .collect();
    headers
        .iter()
        .enumerate()
        .filter(|(_, (_, n))| same_name(n, section))
        .map(|(k, (i, _))| (*i, headers.get(k + 1).map_or(lines.len(), |h| h.0)))
        .collect()
}

/// `(line_index, eq_byte_pos)` of the first matching key.
fn find_key(lines: &[Line], ranges: &[(usize, usize)], key: &str) -> Option<(usize, usize)> {
    ranges
        .iter()
        .find_map(|&(h, e)| (h + 1..e).find_map(|i| key_eq_pos(&lines[i].0, key).map(|p| (i, p))))
}

fn detect_eol(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// Check that `section`, `key` and `value` can be written as one INI line
/// each without changing the file's structure. Call this before `ini_set` /
/// `ini_remove` with any text that did not come from the program itself.
///
/// Rejected: `\r`, `\n` or NUL anywhere (would inject lines or sections), an
/// empty (or blank) section or key, `=` in the key (it could never be found
/// again) and `]` in the section (it would end the header early). A key that
/// starts with `;` or `#` is rejected too, because it would read as a comment.
pub fn validate_ini_parts(section: &str, key: &str, value: &str) -> Result<(), String> {
    for (what, text) in [("section", section), ("key", key), ("value", value)] {
        if text.contains(['\r', '\n', '\0']) {
            return Err(format!("{what} contains a line break or NUL"));
        }
    }
    if section.trim().is_empty() {
        return Err("section is empty".to_string());
    }
    if section.contains(']') {
        return Err("section contains ']'".to_string());
    }
    if key.trim().is_empty() {
        return Err("key is empty".to_string());
    }
    if key.contains('=') {
        return Err("key contains '='".to_string());
    }
    if key.trim_start().starts_with([';', '#']) {
        return Err("key starts with a comment character".to_string());
    }
    Ok(())
}

/// Trimmed value of the first `key` in `section`, if present.
pub fn ini_get(text: &str, section: &str, key: &str) -> Option<String> {
    let lines = split_lines(text);
    let ranges = section_ranges(&lines, section);
    let (i, eq) = find_key(&lines, &ranges, key)?;
    Some(lines[i].0[eq + 1..].trim().to_string())
}

/// Set `key` to `value` in `section`.
///
/// An existing key keeps its spelling and the spacing around `=`; only the
/// value changes. A missing key is added after the last non-blank line of its
/// section. A missing section is appended at the end of the file (after a
/// blank line if the file is not empty). New lines use the file's line ending
/// (`\r\n` if the text contains one, else `\n`). Whether the file ends with a
/// newline is preserved; an empty input gains one.
pub fn ini_set(text: &str, section: &str, key: &str, value: &str) -> String {
    let mut lines = split_lines(text);
    let eol = detect_eol(text);
    let ranges = section_ranges(&lines, section);

    if let Some((i, eq)) = find_key(&lines, &ranges, key) {
        let content = &lines[i].0;
        let after = &content[eq + 1..];
        let keep = eq + 1 + (after.len() - after.trim_start().len());
        lines[i].0 = format!("{}{}", &content[..keep], value);
    } else if let Some(&(h, e)) = ranges.first() {
        let last = (h..e)
            .rev()
            .find(|&i| !lines[i].0.trim().is_empty())
            .unwrap_or(h);
        let new_term = if lines[last].1.is_empty() {
            // The section's last line is the file's last line and has no
            // newline: give it one and leave the new final line without.
            lines[last].1 = eol.to_string();
            String::new()
        } else {
            eol.to_string()
        };
        lines.insert(last + 1, (format!("{key}={value}"), new_term));
    } else {
        let ends_nl = text.is_empty() || text.ends_with('\n');
        if let Some(last) = lines.last_mut() {
            if last.1.is_empty() {
                last.1 = eol.to_string();
            }
            if !last.0.trim().is_empty() {
                lines.push((String::new(), eol.to_string()));
            }
        }
        lines.push((format!("[{section}]"), eol.to_string()));
        let term = if ends_nl { eol } else { "" };
        lines.push((format!("{key}={value}"), term.to_string()));
    }
    join_lines(&lines)
}

/// Remove the first `key` line from `section`. Everything else is untouched;
/// if the file did not end with a newline, it still does not afterwards.
/// Returns the text unchanged if the key is absent.
pub fn ini_remove(text: &str, section: &str, key: &str) -> String {
    let mut lines = split_lines(text);
    let ranges = section_ranges(&lines, section);
    let Some((i, _)) = find_key(&lines, &ranges, key) else {
        return text.to_string();
    };
    let removed = lines.remove(i);
    if removed.1.is_empty() && i > 0 {
        lines[i - 1].1.clear();
    }
    join_lines(&lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: &str = "/Script/FortniteGame.FortGameUserSettings";

    #[test]
    fn validate_accepts_normal_parts() {
        assert_eq!(
            validate_ini_parts(SEC, "FrameRateLimit", "144.000000"),
            Ok(())
        );
        assert_eq!(validate_ini_parts("a", "k", ""), Ok(()));
        assert_eq!(validate_ini_parts("a b", "k k", "x = y; z [w]"), Ok(()));
        assert_eq!(validate_ini_parts("[a", "+Key", "v"), Ok(()));
    }

    #[test]
    fn validate_rejects_line_breaks_and_nul_in_any_part() {
        for bad in [
            "a\nb",
            "a\rb",
            "a\r\nb",
            "a\0b",
            "\n",
            "1\r\n[Other]\r\nx=y",
        ] {
            assert!(
                validate_ini_parts(bad, "k", "v").is_err(),
                "section {bad:?}"
            );
            assert!(validate_ini_parts("s", bad, "v").is_err(), "key {bad:?}");
            assert!(validate_ini_parts("s", "k", bad).is_err(), "value {bad:?}");
        }
    }

    #[test]
    fn validate_rejects_bad_section_and_key_shapes() {
        assert!(validate_ini_parts("", "k", "v").is_err());
        assert!(validate_ini_parts("   ", "k", "v").is_err());
        assert!(validate_ini_parts("s", "", "v").is_err());
        assert!(validate_ini_parts("s", "  ", "v").is_err());
        assert!(validate_ini_parts("s", "a=b", "v").is_err());
        assert!(validate_ini_parts("a]b", "k", "v").is_err());
        assert!(validate_ini_parts("s", ";k", "v").is_err());
        assert!(validate_ini_parts("s", " #k", "v").is_err());
    }

    #[test]
    fn get_finds_value_trimmed() {
        let t = "[a]\nk = v w  \n";
        assert_eq!(ini_get(t, "a", "k"), Some("v w".to_string()));
    }

    #[test]
    fn get_is_case_insensitive_for_section_and_key() {
        let t = format!("[{SEC}]\nFrameRateLimit=144.000000\n");
        assert_eq!(
            ini_get(&t, &SEC.to_lowercase(), "framerateLIMIT"),
            Some("144.000000".to_string())
        );
    }

    #[test]
    fn get_missing_returns_none() {
        let t = "[a]\nk=1\n[b]\nj=2\n";
        assert_eq!(ini_get(t, "a", "j"), None);
        assert_eq!(ini_get(t, "c", "k"), None);
        assert_eq!(ini_get("", "a", "k"), None);
    }

    #[test]
    fn get_key_present_only_in_a_different_section() {
        let t = "[a]\nk=1\n[b]\nj=2\n";
        assert_eq!(ini_get(t, "b", "k"), None);
        assert_eq!(ini_get(t, "b", "j"), Some("2".to_string()));
    }

    #[test]
    fn get_returns_first_duplicate() {
        let t = "[a]\nk=1\nk=2\n";
        assert_eq!(ini_get(t, "a", "k"), Some("1".to_string()));
    }

    #[test]
    fn get_ignores_comment_lines() {
        let t = "[a]\n; k=nope\n# k=nope\n  ;k=nope\nk=yes\n";
        assert_eq!(ini_get(t, "a", "k"), Some("yes".to_string()));
        assert_eq!(ini_get("[a]\n;k=1\n", "a", "k"), None);
    }

    #[test]
    fn get_empty_value() {
        assert_eq!(ini_get("[a]\nk=\n", "a", "k"), Some(String::new()));
    }

    #[test]
    fn get_works_with_bom_before_first_header() {
        let t = "\u{feff}[a]\nk=1\n";
        assert_eq!(ini_get(t, "a", "k"), Some("1".to_string()));
    }

    #[test]
    fn set_replaces_existing_key_in_place() {
        let t = "[a]\nx=1\nk=old\ny=2\n";
        assert_eq!(ini_set(t, "a", "k", "new"), "[a]\nx=1\nk=new\ny=2\n");
    }

    #[test]
    fn set_replace_keeps_key_spelling_and_spacing_around_equals() {
        let t = "[a]\nFrameRateLimit = 60.0\n";
        assert_eq!(
            ini_set(t, "a", "frameratelimit", "144.0"),
            "[a]\nFrameRateLimit = 144.0\n"
        );
        let t2 = "[a]\n  k=   old  \n";
        assert_eq!(ini_set(t2, "a", "k", "n"), "[a]\n  k=   n\n");
    }

    #[test]
    fn set_replaces_only_first_duplicate() {
        let t = "[a]\nk=1\nk=2\nk=3\n";
        assert_eq!(ini_set(t, "a", "k", "9"), "[a]\nk=9\nk=2\nk=3\n");
    }

    #[test]
    fn set_replaces_empty_value() {
        assert_eq!(ini_set("[a]\nk=\n", "a", "k", "v"), "[a]\nk=v\n");
        assert_eq!(ini_set("[a]\nk = \n", "a", "k", "v"), "[a]\nk = v\n");
    }

    #[test]
    fn set_is_case_insensitive_for_section_and_key() {
        let t = format!("[{SEC}]\nResolutionSizeX=1920\n");
        let out = ini_set(&t, &SEC.to_uppercase(), "RESOLUTIONSIZEX", "1280");
        assert_eq!(out, format!("[{SEC}]\nResolutionSizeX=1280\n"));
    }

    #[test]
    fn set_ignores_commented_key_and_adds_real_one() {
        let t = "[a]\n;k=1\nx=2\n";
        assert_eq!(ini_set(t, "a", "k", "5"), "[a]\n;k=1\nx=2\nk=5\n");
    }

    #[test]
    fn set_appends_missing_key_to_existing_section() {
        let t = "[a]\nx=1\n[b]\ny=2\n";
        assert_eq!(ini_set(t, "a", "k", "v"), "[a]\nx=1\nk=v\n[b]\ny=2\n");
    }

    #[test]
    fn set_appends_after_last_non_blank_line_of_section() {
        let t = "[a]\nx=1\n\n; trailing note\n\n[b]\ny=2\n";
        assert_eq!(
            ini_set(t, "a", "k", "v"),
            "[a]\nx=1\n\n; trailing note\nk=v\n\n[b]\ny=2\n"
        );
    }

    #[test]
    fn set_appends_to_empty_section() {
        let t = "[a]\n[b]\ny=2\n";
        assert_eq!(ini_set(t, "a", "k", "v"), "[a]\nk=v\n[b]\ny=2\n");
    }

    #[test]
    fn set_appends_to_last_section_without_trailing_newline() {
        let t = "[a]\nx=1";
        assert_eq!(ini_set(t, "a", "k", "v"), "[a]\nx=1\nk=v");
    }

    #[test]
    fn set_creates_missing_section_with_blank_line() {
        let t = "[a]\nx=1\n";
        assert_eq!(ini_set(t, "b", "k", "v"), "[a]\nx=1\n\n[b]\nk=v\n");
    }

    #[test]
    fn set_creates_missing_section_without_trailing_newline() {
        let t = "[a]\nx=1";
        assert_eq!(ini_set(t, "b", "k", "v"), "[a]\nx=1\n\n[b]\nk=v");
    }

    #[test]
    fn set_creates_section_without_extra_blank_if_file_ends_blank() {
        let t = "[a]\nx=1\n\n";
        assert_eq!(ini_set(t, "b", "k", "v"), "[a]\nx=1\n\n[b]\nk=v\n");
    }

    #[test]
    fn set_on_empty_input_creates_section_without_leading_blank() {
        assert_eq!(ini_set("", "a", "k", "v"), "[a]\nk=v\n");
        let sec = ini_set("", SEC, "k", "v");
        assert_eq!(sec, format!("[{SEC}]\nk=v\n"));
    }

    #[test]
    fn set_preserves_crlf_everywhere() {
        let t = "[a]\r\nx=1\r\n[b]\r\ny=2\r\n";
        assert_eq!(
            ini_set(t, "a", "k", "v"),
            "[a]\r\nx=1\r\nk=v\r\n[b]\r\ny=2\r\n"
        );
        assert_eq!(
            ini_set(t, "c", "k", "v"),
            "[a]\r\nx=1\r\n[b]\r\ny=2\r\n\r\n[c]\r\nk=v\r\n"
        );
        assert_eq!(ini_set(t, "a", "x", "9"), "[a]\r\nx=9\r\n[b]\r\ny=2\r\n");
    }

    #[test]
    fn set_crlf_without_trailing_newline() {
        let t = "[a]\r\nx=1";
        assert_eq!(ini_set(t, "a", "k", "v"), "[a]\r\nx=1\r\nk=v");
    }

    #[test]
    fn set_leaves_comments_and_unrelated_sections_byte_identical() {
        let t = "; top comment\r\n# another\r\n[a]\r\n  odd = spacing\r\nk=1\r\n\r\n[b]\r\n;c=1\r\nz = 3 \r\n";
        let out = ini_set(t, "a", "k", "2");
        assert_eq!(
            out,
            "; top comment\r\n# another\r\n[a]\r\n  odd = spacing\r\nk=2\r\n\r\n[b]\r\n;c=1\r\nz = 3 \r\n"
        );
    }

    #[test]
    fn set_keeps_bom_in_place() {
        let t = "\u{feff}[a]\nx=1\n";
        assert_eq!(ini_set(t, "a", "k", "v"), "\u{feff}[a]\nx=1\nk=v\n");
        assert_eq!(ini_set(t, "a", "x", "2"), "\u{feff}[a]\nx=2\n");
        assert_eq!(ini_set(t, "b", "k", "v"), "\u{feff}[a]\nx=1\n\n[b]\nk=v\n");
    }

    #[test]
    fn set_does_not_touch_same_key_in_other_section() {
        let t = "[a]\nk=1\n[b]\nk=2\n";
        assert_eq!(ini_set(t, "b", "k", "9"), "[a]\nk=1\n[b]\nk=9\n");
    }

    #[test]
    fn set_unreal_style_section_with_slashes_and_dots() {
        let t = format!("[{SEC}]\nbUseVSync=True\n");
        let out = ini_set(&t, SEC, "FullscreenMode", "0");
        assert_eq!(out, format!("[{SEC}]\nbUseVSync=True\nFullscreenMode=0\n"));
    }

    #[test]
    fn remove_deletes_first_match_only() {
        let t = "[a]\nx=1\nk=1\nk=2\n";
        assert_eq!(ini_remove(t, "a", "k"), "[a]\nx=1\nk=2\n");
    }

    #[test]
    fn remove_missing_key_or_section_is_noop() {
        let t = "[a]\nx=1\n";
        assert_eq!(ini_remove(t, "a", "k"), t);
        assert_eq!(ini_remove(t, "b", "x"), t);
        assert_eq!(ini_remove("", "a", "k"), "");
    }

    #[test]
    fn remove_is_case_insensitive_and_preserves_crlf_and_bom() {
        let t = "\u{feff}[A]\r\nKey=1\r\nother=2\r\n";
        assert_eq!(ini_remove(t, "a", "KEY"), "\u{feff}[A]\r\nother=2\r\n");
    }

    #[test]
    fn remove_does_not_match_comment_or_other_section() {
        let t = "[a]\n;k=1\n[b]\nk=2\n";
        assert_eq!(ini_remove(t, "a", "k"), t);
    }

    #[test]
    fn remove_last_line_without_trailing_newline_keeps_no_newline() {
        assert_eq!(ini_remove("[a]\nx=1\nk=2", "a", "k"), "[a]\nx=1");
    }

    #[test]
    fn set_then_remove_round_trips() {
        for t in [
            "[a]\nx=1\n",
            "[a]\nx=1",
            "[a]\r\nx=1\r\n\r\n[b]\r\ny=2\r\n",
            "\u{feff}[a]\nx=1\n[b]\ny=2",
            "",
        ] {
            let with = ini_set(t, "a", "k", "v");
            let back = ini_remove(&with, "a", "k");
            // Removing a key we added leaves the original, except that an
            // added section remains (only the key line is removed).
            let expected = if t.is_empty() { "[a]\n" } else { t };
            assert_eq!(back, expected, "input {t:?}");
        }
    }
}
