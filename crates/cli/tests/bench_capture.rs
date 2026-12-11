//! `p0und bench capture`: the whole flow against a fake `Capturer` that writes
//! a CSV, so no PresentMon and no game is involved.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use p0und_cli::{bench_capture, missing_presentmon_message, Capturer};
use p0und_core::game::Game;
use p0und_win::presentmon::PresentMonError;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "p0und-bench-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What the fake does when asked to capture.
enum Behaviour {
    /// Write this CSV text.
    Csv(String),
    Fail(fn() -> PresentMonError),
}

struct Fake {
    behaviour: Behaviour,
    calls: RefCell<Vec<(String, u32, PathBuf)>>,
}

impl Fake {
    fn new(behaviour: Behaviour) -> Fake {
        Fake {
            behaviour,
            calls: RefCell::new(Vec::new()),
        }
    }
}

impl Capturer for Fake {
    fn capture(
        &self,
        process_name: &str,
        seconds: u32,
        out_csv: &Path,
    ) -> Result<(), PresentMonError> {
        self.calls
            .borrow_mut()
            .push((process_name.to_string(), seconds, out_csv.to_path_buf()));
        match &self.behaviour {
            Behaviour::Csv(text) => {
                std::fs::write(out_csv, text).unwrap();
                Ok(())
            }
            Behaviour::Fail(make) => Err(make()),
        }
    }
}

/// `n` frames alternating 5 ms and 5.2 ms, with two latency columns and one
/// NA frame value.
fn csv(n: usize) -> String {
    let mut s =
        String::from("Application,MsBetweenPresents,MsClickToPhotonLatency,MsPCLatency\r\n");
    for i in 0..n {
        let ms = if i % 2 == 0 { "5.0" } else { "5.2" };
        s.push_str(&format!("a.exe,{ms},NA,12.5\r\n"));
    }
    s.push_str("a.exe,NA,NA,NA\r\n");
    s
}

struct Outcome {
    code: i32,
    out: String,
    err: String,
}

fn run(fake: &Fake, results: &Path, label: &str) -> Outcome {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = bench_capture(
        fake,
        results,
        Game::Fortnite,
        90,
        label,
        "20260101-120000",
        &mut out,
        &mut err,
    );
    Outcome {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

#[test]
fn full_flow_writes_csv_json_and_prints_the_summary() {
    let d = TempDir::new();
    let results = d.0.join("nested").join("results");
    let fake = Fake::new(Behaviour::Csv(csv(200)));
    let r = run(&fake, &results, "pm-check");
    assert_eq!(r.code, 0, "{}", r.err);

    // The fake was asked for the game's image, the length and the CSV path.
    let calls = fake.calls.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "FortniteClient-Win64-Shipping.exe");
    assert_eq!(calls[0].1, 90);
    let csv_path = results.join("pm-check-20260101-120000.csv");
    assert_eq!(calls[0].2, csv_path);
    assert!(csv_path.is_file());

    // Summary.
    for want in [
        "frames: 200",
        "skipped rows: 1",
        "avg FPS: 196.1",
        "1% low FPS:",
        "0.1% low FPS:",
        "p99 frame time: 5.20 ms",
        "latency columns: MsClickToPhotonLatency, MsPCLatency",
        "pm-check-20260101-120000.csv",
        "pm-check-20260101-120000.json",
    ] {
        assert!(r.out.contains(want), "missing {want:?} in:\n{}", r.out);
    }

    // The block is exactly these lines, unindented (a continuation slip in
    // the format string would indent them).
    let lines: Vec<&str> = r.out.lines().collect();
    assert_eq!(
        lines,
        [
            "bench capture: fortnite \"pm-check\", 90 s".to_string(),
            "frames: 200".to_string(),
            "skipped rows: 1".to_string(),
            lines[3].to_string(),
            lines[4].to_string(),
            lines[5].to_string(),
            "p99 frame time: 5.20 ms".to_string(),
            "latency columns: MsClickToPhotonLatency, MsPCLatency".to_string(),
            format!("csv: {}", csv_path.display()),
            format!(
                "json: {}",
                results.join("pm-check-20260101-120000.json").display()
            ),
        ]
    );
    assert!(lines[3].starts_with("avg FPS: "), "{}", lines[3]);
    assert!(lines[4].starts_with("1% low FPS: "), "{}", lines[4]);
    assert!(lines[5].starts_with("0.1% low FPS: "), "{}", lines[5]);

    // JSON next to the CSV.
    let json_text = std::fs::read_to_string(results.join("pm-check-20260101-120000.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(v["label"], "pm-check");
    assert_eq!(v["game"], "fortnite");
    assert_eq!(v["seconds"], 90);
    assert_eq!(v["csv"], "pm-check-20260101-120000.csv");
    assert_eq!(v["stats"]["frames"], 200);
    assert!(v["stats"]["avg_fps"].as_f64().unwrap() > 190.0);
    assert!(v["stats"]["p99_ms"].is_number());
    assert_eq!(
        v["latency_columns"],
        serde_json::json!(["MsClickToPhotonLatency", "MsPCLatency"])
    );
}

#[test]
fn no_latency_columns_prints_none() {
    let d = TempDir::new();
    let mut text = String::from("Application,MsBetweenPresents\n");
    for _ in 0..150 {
        text.push_str("a.exe,6.0\n");
    }
    let fake = Fake::new(Behaviour::Csv(text));
    let r = run(&fake, &d.0, "plain");
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("latency columns: none"), "{}", r.out);
}

#[test]
fn needs_elevation_exits_one_with_the_clear_message() {
    let d = TempDir::new();
    let fake = Fake::new(Behaviour::Fail(|| PresentMonError::NeedsElevation));
    let r = run(&fake, &d.0, "x");
    assert_eq!(r.code, 1);
    assert!(r.out.is_empty(), "{}", r.out);
    assert!(
        r.err.contains("elevated terminal") && r.err.contains("Performance Log Users"),
        "{}",
        r.err
    );
}

#[test]
fn no_data_and_other_failures_exit_one() {
    let d = TempDir::new();
    let r = run(
        &Fake::new(Behaviour::Fail(|| PresentMonError::NoData)),
        &d.0,
        "x",
    );
    assert_eq!(r.code, 1);
    assert!(r.err.contains("no frames captured"), "{}", r.err);

    let fake = Fake::new(Behaviour::Fail(|| PresentMonError::Failed {
        code: Some(7),
        stderr: "bad option".into(),
    }));
    let r = run(&fake, &d.0, "x");
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("code 7") && r.err.contains("bad option"),
        "{}",
        r.err
    );
}

#[test]
fn too_few_frames_exits_one_but_keeps_the_csv() {
    let d = TempDir::new();
    let fake = Fake::new(Behaviour::Csv(csv(40)));
    let r = run(&fake, &d.0, "short");
    assert_eq!(r.code, 1);
    assert!(r.err.contains("40") && r.err.contains("100"), "{}", r.err);
    assert!(r.err.contains("short-20260101-120000.csv"), "{}", r.err);
    // Exact text: one space between sentences, the CSV path on its own line.
    let csv_path = d.0.join("short-20260101-120000.csv");
    assert_eq!(
        r.err,
        format!(
            "p0und: only 40 valid frames were captured (at least 100 are needed). \
             Is the game running and presenting, and is --seconds long enough?\n\
             The CSV was kept: {}\n",
            csv_path.display()
        )
    );
    assert!(d.0.join("short-20260101-120000.csv").is_file());
    assert!(!d.0.join("short-20260101-120000.json").exists());
}

#[test]
fn csv_without_a_frame_column_exits_one_but_keeps_the_csv() {
    let d = TempDir::new();
    let fake = Fake::new(Behaviour::Csv("Application,Other\na.exe,1\n".into()));
    let r = run(&fake, &d.0, "bad");
    assert_eq!(r.code, 1);
    assert!(r.err.contains("MsBetweenPresents"), "{}", r.err);
    assert!(
        r.err
            .contains("\nIts header may use a column name this version of p0und does not know.\n")
            && r.err.contains("\nThe CSV was kept for inspection: "),
        "{}",
        r.err
    );
    assert!(d.0.join("bad-20260101-120000.csv").is_file());
}

#[test]
fn unusable_label_is_refused_before_capturing() {
    let d = TempDir::new();
    let fake = Fake::new(Behaviour::Csv(csv(200)));
    let r = run(&fake, &d.0, "../evil");
    assert_eq!(r.code, 1);
    assert!(fake.calls.borrow().is_empty());
}

#[test]
fn results_dir_that_cannot_be_created_exits_one() {
    let d = TempDir::new();
    let blocker = d.0.join("file");
    std::fs::write(&blocker, "x").unwrap();
    let fake = Fake::new(Behaviour::Csv(csv(200)));
    let r = run(&fake, &blocker.join("results"), "x");
    assert_eq!(r.code, 1);
    assert!(fake.calls.borrow().is_empty());
}

#[test]
fn missing_presentmon_message_names_the_folder() {
    let tools = Path::new(r"C:\Users\me\AppData\Local\p0und\tools");
    let m = missing_presentmon_message(tools);
    assert!(m.contains(r"C:\Users\me\AppData\Local\p0und\tools"), "{m}");
    assert!(m.contains(r"%LOCALAPPDATA%\p0und\tools"), "{m}");
    assert!(m.contains("never downloads"), "{m}");
}
