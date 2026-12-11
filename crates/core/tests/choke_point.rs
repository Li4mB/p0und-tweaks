//! Single choke point for opening process handles.
//!
//! Only `crates/win/src/proc.rs` may mention the Win32 open-process call, and
//! every mention there must sit inside a function that takes an
//! `&AllowedTarget` (which only `p0und_core::guard::authorize` can produce),
//! or on a plain `use` import without `as`.
//!
//! Std only: a text scan, no parser. The scan fails closed: a mention that is
//! not positively shown to be inside a compliant function is a violation, so
//! a function the scanner cannot parse can never hide a call. Other files must
//! not even mention the call in comments (say "open-process").

use std::fs;
use std::path::{Path, PathBuf};

const NEEDLE: &str = "OpenProcess";
const ALLOWED_FILE: &str = "crates/win/src/proc.rs";
/// Fixtures in this file legitimately contain the needle.
const SELF_FILE: &str = "crates/core/tests/choke_point.rs";
const REQUIRED_PARAM: &str = "&AllowedTarget";

fn workspace_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is <root>/crates/core.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/core has a workspace root two levels up")
        .to_path_buf()
}

/// Directories the whole-tree walk never enters (build output and git data).
const SKIP_DIRS: &[&str] = &["target", ".git"];

fn collect_tree(dir: &Path, out: &mut Vec<PathBuf>, ext: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let skip = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| SKIP_DIRS.contains(&n));
            if !skip {
                collect_tree(&path, out, ext);
            }
        } else if path.extension().is_some_and(|e| e == ext) {
            out.push(path);
        }
    }
}

/// Workspace-relative path with `/` separators.
fn relative(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .expect("under root")
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Every `.rs` file anywhere under the repository root (not only `crates/`),
/// skipping `target/` and `.git/`: sources, tests, examples, benches,
/// `build.rs`, and any stray file. Returned as (relative path, path).
fn source_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();
    collect_tree(root, &mut files, "rs");
    let mut named: Vec<(String, PathBuf)> =
        files.into_iter().map(|p| (relative(root, &p), p)).collect();
    named.sort();
    named
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Copy of `src` with comments, string literals (plain, byte and raw) and
/// char literals blanked to spaces (newlines kept, length unchanged), so
/// braces and keywords inside them cannot confuse the structure scan.
fn mask(src: &str) -> Vec<u8> {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for byte in &mut out[from..to] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    };
    let mut i = 0;
    while i < b.len() {
        let next = b.get(i + 1).copied();
        match b[i] {
            b'/' if next == Some(b'/') => {
                let end = b[i..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .map_or(b.len(), |p| i + p);
                blank(&mut out, i, end);
                i = end;
            }
            b'/' if next == Some(b'*') => {
                let (mut j, mut depth) = (i + 2, 1);
                while j < b.len() && depth > 0 {
                    if b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
                        depth += 1;
                        j += 2;
                    } else if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
                        depth -= 1;
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                blank(&mut out, i, j.min(b.len()));
                i = j;
            }
            b'"' => {
                let mut j = i + 1;
                while j < b.len() && b[j] != b'"' {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                let end = (j + 1).min(b.len());
                blank(&mut out, i, end);
                i = end;
            }
            b'r' if i == 0
                || !is_ident(b[i - 1])
                || (b[i - 1] == b'b' && (i < 2 || !is_ident(b[i - 2]))) =>
            {
                // Possibly a raw string: r"..", r#".."#, br"..".
                let mut j = i + 1;
                while b.get(j) == Some(&b'#') {
                    j += 1;
                }
                if b.get(j) != Some(&b'"') {
                    i += 1;
                    continue;
                }
                let hashes = j - i - 1;
                j += 1;
                let end = loop {
                    if j >= b.len() {
                        break b.len();
                    }
                    if b[j] == b'"'
                        && b[j + 1..]
                            .iter()
                            .take(hashes)
                            .filter(|&&c| c == b'#')
                            .count()
                            == hashes
                    {
                        break j + 1 + hashes;
                    }
                    j += 1;
                };
                blank(&mut out, i, end);
                i = end;
            }
            b'\'' => {
                // Char literal or lifetime.
                if next == Some(b'\\') {
                    let mut j = i + 3;
                    while j < b.len() && b[j] != b'\'' {
                        j += 1;
                    }
                    let end = (j + 1).min(b.len());
                    blank(&mut out, i, end);
                    i = end;
                } else if let Some(ch) = src[i + 1..].chars().next() {
                    let close = i + 1 + ch.len_utf8();
                    if b.get(close) == Some(&b'\'') {
                        blank(&mut out, i, close + 1);
                        i = close + 1;
                    } else {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    out
}

/// Index just past the delimiter matching the opener at `open`, or None.
/// For `<`, the `>` of `->` is not a closer.
fn matching(bytes: &[u8], open: usize, o: u8, c: u8) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        let b = bytes[i];
        if o == b'<' && b == b'-' && bytes.get(i + 1) == Some(&b'>') {
            i += 2;
            continue;
        }
        if b == o {
            depth += 1;
        } else if b == c {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

struct FnBody {
    name: String,
    start: usize,
    end: usize,
    compliant: bool,
}

/// Every `fn` in the masked source whose signature and body can be parsed.
fn parse_fns(m: &[u8]) -> Vec<FnBody> {
    let mut fns = Vec::new();
    let mut from = 0;
    while let Some(rel) = m[from..].windows(3).position(|w| w == b"fn ") {
        let at = from + rel;
        from = at + 3;
        if at > 0 && is_ident(m[at - 1]) {
            continue;
        }
        let mut i = from;
        while i < m.len() && is_ident(m[i]) {
            i += 1;
        }
        if i == from {
            continue;
        }
        let name = String::from_utf8_lossy(&m[from..i]).into_owned();
        if m.get(i) == Some(&b'<') {
            match matching(m, i, b'<', b'>') {
                Some(end) => i = end,
                None => continue,
            }
        }
        while m.get(i).is_some_and(|c| c.is_ascii_whitespace()) {
            i += 1;
        }
        if m.get(i) != Some(&b'(') {
            continue;
        }
        let Some(params_end) = matching(m, i, b'(', b')') else {
            continue;
        };
        let params: String = String::from_utf8_lossy(&m[i..params_end])
            .split_whitespace()
            .collect();
        // Body opener: first `{` outside parentheses/brackets; a `;` there
        // means a declaration without a body.
        let (mut j, mut depth) = (params_end, 0usize);
        let body_start = loop {
            match m.get(j) {
                None => break None,
                Some(b'(' | b'[') => depth += 1,
                Some(b')' | b']') => depth = depth.saturating_sub(1),
                Some(b'{') if depth == 0 => break Some(j),
                Some(b';') if depth == 0 => break None,
                _ => {}
            }
            j += 1;
        };
        let Some(body_start) = body_start else {
            continue;
        };
        let Some(body_end) = matching(m, body_start, b'{', b'}') else {
            continue;
        };
        fns.push(FnBody {
            name,
            start: body_start,
            end: body_end,
            compliant: params.contains(REQUIRED_PARAM),
        });
    }
    fns
}

/// Byte ranges of `use ... ;` statements that do not rename with `as`.
fn plain_use_spans(m: &[u8]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut from = 0;
    while let Some(rel) = m[from..].windows(4).position(|w| w == b"use ") {
        let at = from + rel;
        from = at + 4;
        if at > 0 && is_ident(m[at - 1]) {
            continue;
        }
        let Some(len) = m[at..].iter().position(|&c| c == b';') else {
            continue;
        };
        let end = at + len;
        let text = String::from_utf8_lossy(&m[at..end]);
        if !text.split_whitespace().any(|w| w == "as") {
            spans.push((at, end));
        }
    }
    spans
}

/// The only first arguments allowed in an open-process call: the named
/// rights constants of `proc.rs`.
const ALLOWED_RIGHTS: &[&str] = &["IDENTITY_RIGHTS", "DEV_RIGHTS", "JOB_RIGHTS"];

/// `rest` is the text right after the needle. True only for
/// `(` ws* CONST ws* `,` with CONST one of [`ALLOWED_RIGHTS`] exactly.
fn call_uses_named_rights(rest: &str) -> bool {
    let Some(args) = rest.strip_prefix('(') else {
        return false;
    };
    let args = args.trim_start();
    ALLOWED_RIGHTS.iter().any(|c| {
        args.strip_prefix(c)
            .is_some_and(|after| after.trim_start().starts_with(','))
    })
}

/// A mention of the needle that is not inside a compliant function.
#[derive(Debug, PartialEq, Eq)]
struct Violation {
    line: usize,
    /// Innermost parsed function containing the mention, if any.
    in_fn: Option<String>,
}

/// Fails closed: every occurrence of the needle in `src` must be inside a
/// parsed function that takes `&AllowedTarget` (judged by the innermost
/// enclosing function), or, when inside no parsed function, within a plain
/// `use` statement without `as`. Anything
/// else, including a mention in a function that could not be parsed, is a
/// violation. Nested functions are judged on their own parameters.
///
/// Inside a compliant function the mention must also be a call whose
/// argument list begins with exactly one of [`ALLOWED_RIGHTS`] followed by a
/// comma, so a widened inline access mask is caught.
fn violations(src: &str) -> Vec<Violation> {
    let m = mask(src);
    let fns = parse_fns(&m);
    let uses = plain_use_spans(&m);
    let mut out = Vec::new();
    for (at, _) in src.match_indices(NEEDLE) {
        let innermost = fns
            .iter()
            .filter(|f| f.start <= at && at < f.end)
            .min_by_key(|f| f.end - f.start);
        let ok = match innermost {
            Some(f) => f.compliant && call_uses_named_rights(&src[at + NEEDLE.len()..]),
            None => uses.iter().any(|&(s, e)| s <= at && at < e),
        };
        if !ok {
            out.push(Violation {
                line: src[..at].matches('\n').count() + 1,
                in_fn: innermost.map(|f| f.name.clone()),
            });
        }
    }
    out
}

#[test]
fn only_proc_rs_opens_processes() {
    let root = workspace_root();
    let files = source_files(&root);
    assert!(
        files.iter().any(|(rel, _)| rel == "crates/core/src/lib.rs"),
        "source walk found nothing, the check would pass vacuously: {files:?}"
    );

    let mut problems = Vec::new();
    for (rel, path) in &files {
        if rel == SELF_FILE {
            continue;
        }
        let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        if rel == ALLOWED_FILE {
            for v in violations(&text) {
                problems.push(format!(
                    "{rel}:{}: {NEEDLE} mention not inside a function taking {REQUIRED_PARAM} (in fn {:?})",
                    v.line, v.in_fn
                ));
            }
        } else if text.contains(NEEDLE) {
            problems.push(format!("{rel}: mentions {NEEDLE}; only {ALLOWED_FILE} may"));
        }
    }
    assert!(
        problems.is_empty(),
        "choke point violated:\n{}",
        problems.join("\n")
    );
}

// ---- second check: identifiers that must never appear ----

/// Identifiers (substrings) that may appear in no compiled source file, not
/// even in comments or `#[cfg(test)]` modules: ending processes or jobs,
/// kill-on-close, and process rights beyond what dev mode needs. Docs write
/// "terminate-process", "kill-on-close" and so on instead. Fail closed: a
/// plain substring scan, comments and strings included.
const FORBIDDEN_IDENTS: &[&str] = &[
    "TerminateProcess",
    "TerminateJobObject",
    "JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE",
    "PROCESS_ALL_ACCESS",
    "PROCESS_VM_",
    "PROCESS_DUP_HANDLE",
    // Other ways to reach into another process or thread.
    "OpenThread",
    "NtOpenThread",
    "CreateRemoteThread",
    "VirtualAllocEx",
    "ReadProcessMemory",
    "WriteProcessMemory",
    "SetWindowsHookEx",
    "GetProcessHandleFromHwnd",
];

/// Identifiers that load code or resolve addresses at run time. Only these
/// files may name them (`proc.rs` resolves ntdll functions by name; `nvapi.rs`
/// loads the NVIDIA driver library from System32). Nothing else loads or
/// resolves anything dynamically.
const DYNAMIC_LOAD_IDENTS: &[&str] = &["GetProcAddress", "LoadLibrary"];
const DYNAMIC_LOAD_ALLOWED_FILES: &[&str] = &["crates/win/src/proc.rs", "crates/win/src/nvapi.rs"];

/// The only file allowed to name them: a test that asserts the dev process
/// rights contain none of them.
const FORBIDDEN_IDENTS_ALLOWED_FILES: &[&str] = &["crates/win/tests/rights_audit.rs"];

/// (line, identifier) for every forbidden identifier in `src`.
fn forbidden_mentions(src: &str) -> Vec<(usize, &'static str)> {
    let mut out = Vec::new();
    for ident in FORBIDDEN_IDENTS {
        for (at, _) in src.match_indices(ident) {
            out.push((src[..at].matches('\n').count() + 1, *ident));
        }
    }
    out.sort();
    out
}

#[test]
fn no_source_names_terminate_kill_on_close_or_broad_rights() {
    let root = workspace_root();
    let files = source_files(&root);
    assert!(
        files.iter().any(|(rel, _)| rel == "crates/win/src/proc.rs"),
        "source walk found nothing, the check would pass vacuously: {files:?}"
    );
    for allowed in FORBIDDEN_IDENTS_ALLOWED_FILES {
        assert!(
            files.iter().any(|(rel, _)| rel == allowed),
            "allowlisted file {allowed} does not exist; remove it from the list"
        );
    }
    let mut problems = Vec::new();
    for (rel, path) in &files {
        if rel == SELF_FILE || FORBIDDEN_IDENTS_ALLOWED_FILES.contains(&rel.as_str()) {
            continue;
        }
        let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        for (line, ident) in forbidden_mentions(&text) {
            problems.push(format!("{rel}:{line}: forbidden identifier {ident}"));
        }
    }
    assert!(
        problems.is_empty(),
        "forbidden identifiers found:\n{}",
        problems.join("\n")
    );
}

/// (line, identifier) for every dynamic-loading identifier in `src`.
fn dynamic_load_mentions(src: &str) -> Vec<(usize, &'static str)> {
    let mut out = Vec::new();
    for ident in DYNAMIC_LOAD_IDENTS {
        for (at, _) in src.match_indices(ident) {
            out.push((src[..at].matches('\n').count() + 1, *ident));
        }
    }
    out.sort();
    out
}

#[test]
fn only_proc_rs_and_nvapi_rs_load_or_resolve_code_at_run_time() {
    let root = workspace_root();
    let files = source_files(&root);
    for allowed in DYNAMIC_LOAD_ALLOWED_FILES {
        assert!(
            files.iter().any(|(rel, _)| rel == allowed),
            "allowlisted file {allowed} does not exist; remove it from the list"
        );
    }
    let mut problems = Vec::new();
    for (rel, path) in &files {
        if rel == SELF_FILE || DYNAMIC_LOAD_ALLOWED_FILES.contains(&rel.as_str()) {
            continue;
        }
        let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        for (line, ident) in dynamic_load_mentions(&text) {
            problems.push(format!("{rel}:{line}: {ident}"));
        }
    }
    assert!(
        problems.is_empty(),
        "dynamic loading outside proc.rs and nvapi.rs:\n{}",
        problems.join("\n")
    );
}

#[test]
fn dynamic_load_scanner_flags_both_identifiers() {
    let bad = "let f = GetProcAddress(m, n);\nlet l = LoadLibraryExW(a, b, c);\n";
    assert_eq!(
        dynamic_load_mentions(bad),
        vec![(1, "GetProcAddress"), (2, "LoadLibrary")]
    );
    assert!(dynamic_load_mentions("// no dynamic loading here\n").is_empty());
}

// ---- third check: PowerShell scripts must not open other processes ----

/// Cmdlets and APIs in `scripts/*.ps1` that open handles to, end, or inspect
/// arbitrary processes. `Get-Process` is the one exception, see
/// [`ps_violations`].
const PS_FORBIDDEN: &[&str] = &[
    "stop-process",
    "debug-process",
    "wait-process",
    "enter-pshostprocess",
    "win32_process",
    "getprocessbyid",
    "getprocessesbyname",
    "getprocesses",
    "openprocess",
    "get-ciminstance",
    "get-wmiobject",
    "invoke-wmimethod",
    "taskkill",
    "tasklist",
    "procdump",
];

/// The comma-separated names right after `-Name` (`'a', "b",c`), quotes and
/// the leading `@(` stripped, up to the first whitespace outside the list.
fn names_after_name_flag(rest: &str) -> Vec<String> {
    let rest = rest.trim_start_matches("@(");
    let mut names = Vec::new();
    let mut cur = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ',' => {
                names.push(std::mem::take(&mut cur));
                while chars.peek().is_some_and(|c| c.is_whitespace()) {
                    chars.next();
                }
            }
            '\'' | '"' => {}
            c if c.is_whitespace() || c == ')' || c == ';' || c == '|' => break,
            c => cur.push(c),
        }
    }
    names.push(cur);
    names
}

/// Problems in one PowerShell script: any [`PS_FORBIDDEN`] word (comments and
/// strings included, fail closed), and any `Get-Process` that is not
/// `Get-Process -Name p0und...` (only our own processes).
fn ps_violations(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (i, line) in src.lines().enumerate() {
        let l = line.to_lowercase();
        for w in PS_FORBIDDEN {
            if l.contains(w) {
                out.push(format!("line {}: {w}", i + 1));
            }
        }
        let mut rest = l.as_str();
        while let Some(at) = rest.find("get-process") {
            let after = rest[at + "get-process".len()..].trim_start();
            let ok = after
                .strip_prefix("-name")
                .map(|r| names_after_name_flag(r.trim_start()))
                .is_some_and(|names| {
                    !names.is_empty() && names.iter().all(|n| n.starts_with("p0und"))
                });
            if !ok {
                out.push(format!("line {}: Get-Process without -Name p0und*", i + 1));
            }
            rest = &rest[at + "get-process".len()..];
        }
    }
    out
}

#[test]
fn scripts_only_look_at_p0und_processes() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_tree(&root.join("scripts"), &mut files, "ps1");
    assert!(
        !files.is_empty(),
        "no scripts found, the check would pass vacuously"
    );
    let mut problems = Vec::new();
    for path in files {
        let rel = relative(&root, &path);
        let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        for v in ps_violations(&text) {
            problems.push(format!("{rel}: {v}"));
        }
    }
    assert!(
        problems.is_empty(),
        "script check failed:\n{}",
        problems.join("\n")
    );
}

#[test]
fn ps_scanner_accepts_own_processes_and_flags_the_rest() {
    assert!(
        ps_violations("$p = @(Get-Process -Name 'p0und-agent' -EA SilentlyContinue)").is_empty()
    );
    assert!(ps_violations("Get-Process -Name p0und-ui").is_empty());
    assert!(ps_violations("Get-Process -Name p0und-agent, 'p0und-ui' | Out-Null").is_empty());
    for bad in [
        "Get-Process",
        "Get-Process -Name 'FortniteClient'",
        "Get-Process -Name p0und-agent,FortniteClient",
        "Get-Process -Name 'p0und-agent', 'RiotClientServices'",
        "Get-Process -Id 4",
        "Stop-Process -Id 4",
        "Get-CimInstance Win32_Process",
        "[Diagnostics.Process]::GetProcessById(4)",
        "taskkill /im x.exe",
    ] {
        assert!(!ps_violations(bad).is_empty(), "{bad}");
    }
}

#[test]
fn forbidden_scanner_flags_code_comments_strings_and_tests() {
    let bad = "fn f(h: HANDLE) {\n    unsafe { TerminateProcess(h, 1) };\n}\n\
               // set JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE later\n\
               const R: u32 = PROCESS_VM_READ.0 | PROCESS_DUP_HANDLE.0;\n\
               #[cfg(test)] mod t { const A: u32 = PROCESS_ALL_ACCESS.0; fn g() { let s = \"TerminateJobObject\"; } }\n";
    assert_eq!(
        forbidden_mentions(bad),
        vec![
            (2, "TerminateProcess"),
            (4, "JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE"),
            (5, "PROCESS_DUP_HANDLE"),
            (5, "PROCESS_VM_"),
            (6, "PROCESS_ALL_ACCESS"),
            (6, "TerminateJobObject"),
        ]
    );
    // Aliasing through `use ... as` still names it.
    assert_eq!(
        forbidden_mentions("use windows::Threading::TerminateProcess as end;").len(),
        1
    );
}

#[test]
fn forbidden_scanner_flags_the_cross_process_and_hook_apis() {
    for ident in [
        "OpenThread",
        "NtOpenThread",
        "CreateRemoteThread",
        "VirtualAllocEx",
        "ReadProcessMemory",
        "WriteProcessMemory",
        "SetWindowsHookEx",
        "GetProcessHandleFromHwnd",
    ] {
        assert!(
            !forbidden_mentions(&format!("call({ident}(x));")).is_empty(),
            "{ident}"
        );
    }
}

#[test]
fn forbidden_scanner_accepts_compliant_source() {
    let good = "// never ends a process; no kill-on-close; terminate-process is not used\n\
                fn f(c: &mut std::process::Child) { let _ = c.kill(); }\n\
                const R: u32 = PROCESS_QUERY_LIMITED_INFORMATION.0 | PROCESS_TERMINATE.0;\n";
    assert!(forbidden_mentions(good).is_empty());
}

#[test]
fn walk_covers_src_tests_and_this_file() {
    let files = source_files(&workspace_root());
    let rels: Vec<&str> = files.iter().map(|(r, _)| r.as_str()).collect();
    assert!(rels.contains(&"crates/core/src/lib.rs"));
    assert!(rels.contains(&"crates/core/tests/smoke.rs"));
    assert!(rels.contains(&SELF_FILE));
}

// ---- scanner tests: synthetic sources, violations must be detected ----

fn flagged_fns(src: &str) -> Vec<Option<String>> {
    violations(src).into_iter().map(|v| v.in_fn).collect()
}

#[test]
fn scanner_flags_unguarded_function_and_accepts_guarded_one() {
    let src = r#"
        use windows::Win32::System::Threading::OpenProcess;
        use windows::Win32::{
            Foundation::HANDLE,
            System::Threading::OpenProcess as Alias,
        };

        pub fn bad_open(pid: u32) -> Handle {
            unsafe { OpenProcess(ACCESS, false, pid) }
        }

        pub fn good_open(target: &AllowedTarget) -> Handle {
            unsafe { if true { OpenProcess(DEV_RIGHTS, false, target.pid()) } else { todo!() } }
        }

        pub fn spaced<T: Into<u32>>(
            t: & AllowedTarget,
            extra: T,
        ) -> Handle {
            OpenProcess( JOB_RIGHTS , false, t.pid())
        }

        fn unrelated(pid: u32) -> u32 { pid }

        trait Declared { fn declared(pid: u32); }
    "#;
    let found = violations(src);
    let names: Vec<_> = found.iter().map(|v| v.in_fn.clone()).collect();
    // The `as` alias import (outside any fn) and bad_open; nothing else.
    assert_eq!(names, vec![None, Some("bad_open".to_string())], "{found:?}");
}

#[test]
fn scanner_flags_a_function_that_takes_something_else() {
    let src = "fn sneaky(pid: u32, t: AllowedTarget) { OpenProcess(pid); }";
    assert_eq!(flagged_fns(src), vec![Some("sneaky".to_string())]);
}

#[test]
fn scanner_flags_nested_unguarded_fn_inside_guarded_one() {
    let src = "fn outer(t: &AllowedTarget) { fn inner(pid: u32) { OpenProcess(pid); } }";
    assert_eq!(flagged_fns(src), vec![Some("inner".to_string())]);
}

#[test]
fn scanner_accepts_source_with_no_mention() {
    assert!(violations("fn a() {} fn b(x: u32) { x + 1; }").is_empty());
}

#[test]
fn scanner_flags_closure_generic_with_arrow() {
    let bad = "fn with_handle<F: FnOnce(HANDLE) -> R, R>(pid: u32, f: F) -> R { unsafe { OpenProcess(A, false, pid) } }";
    assert_eq!(flagged_fns(bad), vec![Some("with_handle".to_string())]);
    let good = "fn with_handle<F: FnOnce(HANDLE) -> R, R>(t: &AllowedTarget, f: F) -> R { unsafe { OpenProcess(IDENTITY_RIGHTS, false, t.pid()) } }";
    assert!(violations(good).is_empty());
}

#[test]
fn scanner_flags_semicolon_in_return_type() {
    let bad = "fn f(pid: u32) -> [u8; 4] { OpenProcess(A, false, pid) }";
    assert_eq!(flagged_fns(bad), vec![Some("f".to_string())]);
    let good = "fn f(t: &AllowedTarget) -> [u8; 4] { OpenProcess(DEV_RIGHTS, false, t.pid()) }";
    assert!(violations(good).is_empty());
}

#[test]
fn scanner_flags_as_alias_import_and_use_through_it() {
    let src = "use windows::OpenProcess as open_raw;\nfn x(pid: u32) { open_raw(pid) }";
    assert_eq!(
        violations(src),
        vec![Violation {
            line: 1,
            in_fn: None
        }]
    );
}

#[test]
fn scanner_flags_mentions_outside_any_function() {
    assert_eq!(
        violations("static F: usize = OpenProcess as usize;").len(),
        1
    );
    assert_eq!(
        violations("macro_rules! m { ($p:expr) => { OpenProcess($p) }; }").len(),
        1
    );
}

#[test]
fn scanner_flags_call_after_closing_brace_in_string_or_char() {
    let bad = r##"fn f(pid: u32) { let s = "}"; let c = '}'; let r = r#"}"#; unsafe { OpenProcess(A, false, pid) } }"##;
    assert_eq!(flagged_fns(bad), vec![Some("f".to_string())]);
    let good = r##"fn f(t: &AllowedTarget) { let s = "}"; let c = '}'; let r = r#"}"#; /* } */ unsafe { OpenProcess(DEV_RIGHTS, false, t.pid()) } } // }"##;
    assert!(violations(good).is_empty());
}

#[test]
fn scanner_is_not_fooled_by_unterminated_string_hiding_a_body() {
    // The brace in the string must not make the body unparseable and thereby skipped.
    let bad = "fn f(pid: u32) { let s = \"{\"; OpenProcess(A, false, pid) }";
    assert_eq!(flagged_fns(bad), vec![Some("f".to_string())]);
}

#[test]
fn scanner_flags_mentions_in_comments_outside_functions() {
    assert_eq!(violations("// calls OpenProcess later\nfn a() {}").len(), 1);
}

#[test]
fn scanner_requires_a_named_rights_constant_as_first_argument() {
    for bad in [
        "fn f(t: &AllowedTarget) { OpenProcess(ACCESS, false, t.pid()) }",
        "fn f(t: &AllowedTarget) { OpenProcess(DEV_RIGHTS | PROCESS_X, false, t.pid()) }",
        "fn f(t: &AllowedTarget) { OpenProcess(PROCESS_ACCESS_RIGHTS(0x1fffff), false, t.pid()) }",
        "fn f(t: &AllowedTarget) { OpenProcess(DEV_RIGHTS_WIDE, false, t.pid()) }",
        "fn f(t: &AllowedTarget) { OpenProcess(rights, false, t.pid()) }",
        "fn f(t: &AllowedTarget) { let g = OpenProcess; g(DEV_RIGHTS, false, t.pid()) }",
        "fn f(t: &AllowedTarget) { OpenProcess(JOB_RIGHTS) }",
    ] {
        assert_eq!(flagged_fns(bad), vec![Some("f".to_string())], "{bad}");
    }
    for good in [
        "fn f(t: &AllowedTarget) { OpenProcess(IDENTITY_RIGHTS, false, t.pid()) }",
        "fn f(t: &AllowedTarget) { OpenProcess(DEV_RIGHTS, false, t.pid()) }",
        "fn f(t: &AllowedTarget) { OpenProcess(\n    JOB_RIGHTS,\n    false,\n    t.pid(),\n) }",
    ] {
        assert!(violations(good).is_empty(), "{good}");
    }
}

#[test]
fn scanner_handles_lifetimes_and_non_ascii() {
    let good =
        "fn f<'a>(t: &AllowedTarget, x: &'a str) { let c = 'é'; let s = \"ü}\"; OpenProcess(DEV_RIGHTS, c); }";
    assert!(violations(good).is_empty());
}
