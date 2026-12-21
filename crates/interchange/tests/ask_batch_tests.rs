//! Issue #315 acceptance tests for the `ask_parquet` / `ask_arrow`
//! example binaries.
//!
//! Fixtures are generated in-test from the shipped CSV fixture
//! (`tests/fixtures/sample_events.csv`) via the crate's own exporters,
//! so the expected values are the same HAND-COMPUTED constants as the
//! `ask_csv` tests (issue #90), not either binary's output copied back:
//!
//!   id,city,amount — 8 rows
//!   count = 8 · sum(amount) = 100+200+300+50+150+250+75+125 = 1250
//!   min(amount) = 50 · max(amount) = 300 · avg = 1250/8 = 156.25
//!   GROUP BY city (BINARY order):
//!     Danang count=2 sum=125 · Hanoi count=3 sum=475 · Hue count=3 sum=650

use std::path::PathBuf;
use std::process::Command;

use rulite_interchange::{export_arrow_ipc, export_parquet, ingest_csv_file};
use rulite_store::Store;

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rulite-ask-batch-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Build the Parquet and Arrow IPC fixtures from the CSV fixture and
/// return (parquet_path, arrow_path, keepalive_dir).
fn fixtures(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = tmpdir(tag);
    let store_dir = dir.join("src-store");
    let store = Store::open(&store_dir).unwrap();
    let csv = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample_events.csv");
    ingest_csv_file(&store, 1, "events", &csv).unwrap();
    let reader = store.reader();
    let t = reader.table(1).unwrap();
    let parquet = dir.join("sample_events.parquet");
    export_parquet(&t, std::fs::File::create(&parquet).unwrap()).unwrap();
    let arrow = dir.join("sample_events.arrow");
    export_arrow_ipc(&t, std::fs::File::create(&arrow).unwrap()).unwrap();
    (parquet, arrow, dir)
}

fn run(bin: &str, args: &[&str]) -> (bool, String, String) {
    let exe = match bin {
        "ask_parquet" => env!("CARGO_BIN_EXE_ask_parquet"),
        "ask_arrow" => env!("CARGO_BIN_EXE_ask_arrow"),
        _ => unreachable!(),
    };
    let out = Command::new(exe).args(args).output().unwrap();
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

const EXPECTED_AGG: &str =
    "count=8\nsum(amount)=1250\nmin(amount)=50\nmax(amount)=300\navg(amount)=156.25\n";
const EXPECTED_GROUP: &str = "group city=\"Danang\" count=2 sum(amount)=125\ngroup city=\"Hanoi\" count=3 sum(amount)=475\ngroup city=\"Hue\" count=3 sum(amount)=650\n";

#[test]
fn parquet_aggregates_exact_vs_hand_computed_reference() {
    let (parquet, _arrow, _dir) = fixtures("fx-parquet");
    let f = parquet.to_str().unwrap().to_string();
    let (ok, stdout, stderr) = run(
        "ask_parquet",
        &[
            &f, "--count", "--sum", "amount", "--min", "amount", "--max", "amount", "--avg",
            "amount",
        ],
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, EXPECTED_AGG);
    let (ok, stdout, stderr) = run(
        "ask_parquet",
        &[&f, "--group-by", "city", "--sum", "amount"],
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, EXPECTED_GROUP);
}

#[test]
fn arrow_aggregates_exact_vs_hand_computed_reference() {
    let (_parquet, arrow, _dir) = fixtures("fx-arrow");
    let f = arrow.to_str().unwrap().to_string();
    let (ok, stdout, stderr) = run(
        "ask_arrow",
        &[
            &f, "--count", "--sum", "amount", "--min", "amount", "--max", "amount", "--avg",
            "amount",
        ],
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, EXPECTED_AGG);
    let (ok, stdout, stderr) = run("ask_arrow", &[&f, "--group-by", "city", "--sum", "amount"]);
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, EXPECTED_GROUP);
}

#[test]
fn text_sum_is_unsupported_and_unknown_column_errors_for_both() {
    let (parquet, arrow, _dir) = fixtures("fx-both");
    for (bin, path) in [
        ("ask_parquet", parquet.to_str().unwrap()),
        ("ask_arrow", arrow.to_str().unwrap()),
    ] {
        let (ok, stdout, stderr) = run(bin, &[path, "--sum", "city"]);
        assert!(!ok, "{bin} must fail on TEXT sum");
        assert!(stdout.is_empty());
        assert!(stderr.contains("UNSUPPORTED"), "{bin} got: {stderr}");
        let (ok, _, stderr) = run(bin, &[path, "--sum", "nope"]);
        assert!(!ok);
        assert!(stderr.contains("no such column"), "{bin} got: {stderr}");
        let (ok, _, stderr) = run(bin, &[path, "--median", "amount"]);
        assert!(!ok);
        assert!(stderr.contains("UNSUPPORTED"), "{bin} got: {stderr}");
    }
}

#[test]
fn corrupt_file_fails_with_no_partial_output() {
    let dir = tmpdir("corrupt");
    let bad = dir.join("bad.parquet");
    std::fs::write(&bad, b"not a parquet file").unwrap();
    let (ok, stdout, _stderr) = run("ask_parquet", &[bad.to_str().unwrap(), "--count"]);
    assert!(!ok);
    assert!(stdout.is_empty(), "no partial results, got: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}
