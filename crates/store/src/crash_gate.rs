//! Unix process-crash test. Hooks exist only in the library test executable.
use super::*;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const ROOT: &str = "RULITE_TEST_CRASH_ROOT";
const STOP: &str = "RULITE_TEST_CRASH_STOP";

pub(super) fn checkpoint(dir: &Path, phase: &str) {
    if std::env::var_os(ROOT).as_deref() != Some(dir.as_os_str())
        || std::env::var(STOP).as_deref() != Ok(phase)
    {
        return;
    }
    std::fs::write(dir.join("paused"), phase).unwrap();
    // Bound the lifetime even when the parent is interrupted.
    std::thread::sleep(Duration::from_secs(30));
    panic!("expected SIGKILL at {phase}");
}

#[test]
fn writer() {
    let Some(dir) = std::env::var_os(ROOT) else {
        return;
    };
    let store = Store::open(Path::new(&dir)).unwrap();
    let first = store.reader().rows(1).unwrap();
    let ids: Vec<_> = (first..first + 50).map(|i| i as f64).collect();
    let twice = ids.iter().map(|v| v * 2.).collect();
    store
        .append(1, vec![ColumnBatch::F64(ids), ColumnBatch::F64(twice)])
        .unwrap();
    panic!("writer missed its checkpoint");
}

#[test]
fn publication_recovery() {
    let dir = std::env::temp_dir().join(format!(
        "rulite-publication-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let store = Store::open(&dir).unwrap();
    let defs = ["id", "twice"].map(|name| ColumnDef {
        name: name.into(),
        kind: ColKind::F64,
    });
    let mut epoch = store.create_table(1, "t", defs.to_vec(), vec![]).unwrap();
    drop(store);
    let mut rows = 0;
    for round in 0..20 {
        let phase = ["columns", "staged", "renamed", "synced"][round % 4];
        let marker = dir.join("paused");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash_gate::writer"])
            .env(ROOT, &dir)
            .env(STOP, phase)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !marker.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("round {round} writer exited early {status}");
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("round {round} writer did not reach {phase}");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(9));
        std::fs::remove_file(marker).unwrap();
        if matches!(phase, "renamed" | "synced") {
            rows += 50;
            epoch += 1;
        }
        let recovered = Store::open(&dir).unwrap();
        assert_eq!(recovered.epoch(), epoch);
        let t = recovered.reader().table(1).unwrap();
        assert_eq!(t.columns.len(), 2);
        assert_eq!(t.rows(), rows);
        for (i, col) in t.columns.iter().enumerate() {
            let expected: Vec<_> = (0..rows).map(|r| (r * (i + 1)) as f64).collect();
            assert_eq!(col.as_f64(), expected);
        }
        println!(
            "round={} phase={phase} signal=9 epoch={epoch} rows={rows} PASS",
            round + 1
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}
