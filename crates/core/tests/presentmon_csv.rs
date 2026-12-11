//! PresentMon CSV parsing: the fixture, header matching, and the row-level
//! edge cases (NA values, short rows, quoting, BOM, CRLF).

use p0und_core::bench::{
    latency_columns, parse_frames, parse_frames_detailed, parse_frames_with, BenchError,
};

const SAMPLE: &str = include_str!("fixtures/pm_sample.csv");

#[test]
fn fixture_parses_to_the_expected_frame_count() {
    let frames = parse_frames(SAMPLE).unwrap();
    // 12 data rows: one NA frame value and one short row are skipped.
    assert_eq!(frames.len(), 10);
    assert_eq!(frames[0], 5.012);
    assert_eq!(*frames.last().unwrap(), 5.010);
    assert!(frames.iter().all(|f| f.is_finite() && *f > 0.0));
}

#[test]
fn fixture_detailed_counts_skipped_rows() {
    let p = parse_frames_detailed(SAMPLE, None).unwrap();
    assert_eq!(p.frames_ms.len(), 10);
    assert_eq!(p.skipped, 2);
}

#[test]
fn missing_frame_column_is_an_error_naming_the_candidates() {
    let csv = "Application,ProcessID,Other\nx.exe,1,2.0\n";
    let e = parse_frames(csv).unwrap_err();
    let BenchError::MissingColumn(msg) = &e else {
        panic!("expected MissingColumn, got {e:?}");
    };
    assert!(msg.contains("MsBetweenPresents"), "{msg}");
    assert!(msg.contains("FrameTime"), "{msg}");
}

#[test]
fn latency_columns_reports_click_to_photon() {
    let cols = latency_columns(SAMPLE.lines().next().unwrap());
    assert!(
        cols.contains(&"MsClickToPhotonLatency".to_string()),
        "{cols:?}"
    );
    assert!(cols.contains(&"MsPCLatency".to_string()), "{cols:?}");
    assert!(
        cols.contains(&"MsRenderPresentLatency".to_string()),
        "{cols:?}"
    );
    assert!(!cols.iter().any(|c| c == "MsBetweenPresents"));
}

#[test]
fn latency_columns_keep_header_order_and_ignore_case_bom_and_spaces() {
    let header = "\u{feff}Application, zzLATENCYfirst ,MsBetweenPresents,\"Mid,Latency\",latency2";
    assert_eq!(
        latency_columns(header),
        vec!["zzLATENCYfirst", "Mid,Latency", "latency2"]
    );
    assert!(latency_columns("").is_empty());
}

#[test]
fn header_matching_is_case_insensitive_and_trims() {
    let csv = "Application, MSBETWEENPRESENTS ,x\na.exe,16.5,1\nb.exe,17.5,2\n";
    assert_eq!(parse_frames(csv).unwrap(), vec![16.5, 17.5]);
}

#[test]
fn utf8_bom_before_the_first_header_is_ignored() {
    let csv = "\u{feff}MsBetweenPresents,Application\n16.0,a.exe\n";
    assert_eq!(parse_frames(csv).unwrap(), vec![16.0]);
}

#[test]
fn crlf_and_lf_both_work() {
    let lf = "Application,MsBetweenPresents\na.exe,1.5\nb.exe,2.5\n";
    let crlf = lf.replace('\n', "\r\n");
    assert_eq!(parse_frames(lf).unwrap(), vec![1.5, 2.5]);
    assert_eq!(parse_frames(&crlf).unwrap(), vec![1.5, 2.5]);
    // No trailing newline, and blank lines between rows.
    assert_eq!(
        parse_frames("Application,MsBetweenPresents\r\na.exe,1.5\r\n\r\nb.exe,2.5").unwrap(),
        vec![1.5, 2.5]
    );
}

#[test]
fn quoted_fields_with_commas_and_doubled_quotes() {
    let csv = "Application,ProcessID,MsBetweenPresents\n\
               \"a,b.exe\",1,10.5\n\
               \"say \"\"hi\"\", ok.exe\",2,11.5\n\
               \"unterminated,3,12.5\n";
    let p = parse_frames_detailed(csv, None).unwrap();
    // The first two rows align on the right column. The third has an
    // unterminated quote that swallows the rest of its line, leaving a short
    // row, which is skipped.
    assert_eq!(p.frames_ms, vec![10.5, 11.5]);
    assert_eq!(p.skipped, 1);
}

#[test]
fn bad_values_are_skipped_and_counted() {
    let csv = "MsBetweenPresents,Application\n\
               16.0,a\n\
               ,b\n\
               NA,c\n\
               na,c\n\
               abc,d\n\
               0,e\n\
               -3.0,f\n\
               inf,g\n\
               NaN,h\n\
               17.0,i\n\
               18.0\n";
    let p = parse_frames_detailed(csv, None).unwrap();
    // Short last row ("18.0" has one field, header has two) is skipped too.
    assert_eq!(p.frames_ms, vec![16.0, 17.0]);
    assert_eq!(p.skipped, 9);
}

#[test]
fn no_valid_rows_is_empty_for_parse_frames_but_counted_in_detail() {
    let csv = "MsBetweenPresents\nNA\n\n0\n";
    assert_eq!(parse_frames(csv), Err(BenchError::Empty));
    let p = parse_frames_detailed(csv, None).unwrap();
    assert!(p.frames_ms.is_empty());
    assert_eq!(p.skipped, 2);
    // Header only, and nothing at all.
    assert_eq!(parse_frames("MsBetweenPresents\n"), Err(BenchError::Empty));
    assert_eq!(parse_frames(""), Err(BenchError::Empty));
}

#[test]
fn explicit_column_overrides_the_candidates() {
    let csv = "MsBetweenPresents,MsBetweenDisplayChange\n5.0,6.0\n7.0,8.0\n";
    assert_eq!(
        parse_frames_with(csv, Some("MsBetweenDisplayChange")).unwrap(),
        vec![6.0, 8.0]
    );
    assert_eq!(
        parse_frames_with(csv, Some("msbetweendisplaychange")).unwrap(),
        vec![6.0, 8.0]
    );
    let e = parse_frames_with(csv, Some("Nope")).unwrap_err();
    assert!(
        matches!(&e, BenchError::MissingColumn(m) if m.contains("Nope")),
        "{e:?}"
    );
}

#[test]
fn frame_time_is_the_fallback_name() {
    let csv = "Application,FrameTime\na.exe,6.25\n";
    assert_eq!(parse_frames(csv).unwrap(), vec![6.25]);
    // When both exist, MsBetweenPresents wins.
    let both = "FrameTime,MsBetweenPresents\n1.0,2.0\n";
    assert_eq!(parse_frames(both).unwrap(), vec![2.0]);
}
