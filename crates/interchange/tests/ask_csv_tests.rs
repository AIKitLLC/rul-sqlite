//! Issue #90 acceptance tests for the `ask_csv` example binary.
//!
//! The reference values below are HAND-COMPUTED constants for the
//! shipped fixture (`tests/fixtures/sample_events.csv`), not the
//! binary's own output copied back:
//!
//!   id,city,amount — 8 rows
//!   count = 8 · sum(amount) = 100+200+300+50+150+250+75+125 = 1250
//!   min(amount) = 50 · max(amount) = 300 · avg = 1250/8 = 156.25
//!   GROUP BY city (BINARY order):
//!     Danang count=2 sum=125 · Hanoi count=3 sum=475 · Hue count=3 sum=650

use std::path::PathBuf;
use std::process::Command;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample_events.csv")
}

fn run(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ask_csv"))
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn tmp_csv(tag: &str, text: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "rulite-ask-csv-test-{tag}-{}.csv",
        std::process::id()
    ));
    std::fs::write(&p, text).unwrap();
    p
}

#[test]
fn aggregates_exact_vs_hand_computed_reference() {
    let f = fixture();
    let (ok, stdout, stderr) = run(&[
        f.to_str().unwrap(),
        "--count",
        "--sum",
        "amount",
        "--min",
        "amount",
        "--max",
        "amount",
        "--avg",
        "amount",
    ]);
    assert!(ok, "stderr: {stderr}");
    assert_eq!(
        stdout,
        "count=8\nsum(amount)=1250\nmin(amount)=50\nmax(amount)=300\navg(amount)=156.25\n"
    );
}

#[test]
fn group_by_text_exact_via_dictionary_path() {
    let f = fixture();
    let (ok, stdout, stderr) = run(&[f.to_str().unwrap(), "--group-by", "city", "--sum", "amount"]);
    assert!(ok, "stderr: {stderr}");
    assert_eq!(
        stdout,
        "group city=\"Danang\" count=2 sum(amount)=125\ngroup city=\"Hanoi\" count=3 sum(amount)=475\ngroup city=\"Hue\" count=3 sum(amount)=650\n"
    );
}

#[test]
fn ragged_csv_fails_with_row_number_and_no_partial_output() {
    let p = tmp_csv("ragged", "id,city,amount\n1,Hue,100\n2,Hanoi\n");
    let (ok, stdout, stderr) = run(&[p.to_str().unwrap(), "--count"]);
    assert!(!ok, "must exit non-zero");
    assert!(
        stdout.is_empty(),
        "no partial results may be printed, got: {stdout}"
    );
    assert!(
        stderr.contains("row 3"),
        "error must name the file row, got: {stderr}"
    );
    let _ = std::fs::remove_file(p);
}

#[test]
fn non_numeric_summed_column_is_unsupported_not_silent() {
    // Whole-column inference makes `amount` TEXT here (one value does
    // not parse as f64) — --sum must then fail as UNSUPPORTED rather
    // than compute anything off the frame path.
    let p = tmp_csv("textsum", "id,amount\n1,100\n2,abc\n");
    let (ok, stdout, stderr) = run(&[p.to_str().unwrap(), "--sum", "amount"]);
    assert!(!ok);
    assert!(stdout.is_empty());
    assert!(stderr.contains("UNSUPPORTED"), "got: {stderr}");
    let _ = std::fs::remove_file(p);
}

#[test]
fn unsupported_flag_and_unknown_column_error_clearly() {
    let f = fixture();
    let (ok, _, stderr) = run(&[f.to_str().unwrap(), "--median", "amount"]);
    assert!(!ok);
    assert!(stderr.contains("UNSUPPORTED"), "got: {stderr}");
    let (ok, _, stderr) = run(&[f.to_str().unwrap(), "--sum", "nope"]);
    assert!(!ok);
    assert!(stderr.contains("no such column"), "got: {stderr}");
}
