//! Pair the pre-#49 implementation with current raw column IO. Round zero warms up.
//! Output columns: round, implementation (0 legacy, 1 current), write us, read us.
use rulite_columns::{read_col, write_col};
use std::{path::Path, time::Instant};
use zerocopy::IntoBytes;
fn old_write_col(path: &Path, col: &[f64]) {
    let mut buf = Vec::with_capacity(8 + col.len() * 8);
    buf.extend_from_slice(&(col.len() as u64).to_le_bytes());
    for v in col {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, buf).expect("write column file");
}

fn old_read_col(path: &Path) -> Vec<f64> {
    let buf = std::fs::read(path).expect("read column file");
    let n = u64::from_le_bytes(buf[0..8].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(f64::from_le_bytes(
            buf[8 + i * 8..16 + i * 8].try_into().unwrap(),
        ));
    }
    out
}

fn main() {
    let dir = std::env::temp_dir().join(format!("col-pairs-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let file = dir.join("probe.col");
    let path = file.as_path();
    let data: Vec<_> = (0u64..16_000_000)
        .map(|i| f64::from_bits(i.wrapping_mul(0x9e3779b97f4a7c15)))
        .collect();
    for round in 0..10 {
        for j in [round % 2, 1 - round % 2] {
            let t = Instant::now();
            if j == 0 {
                old_write_col(path, &data)
            } else {
                write_col(path, &data)
            }
            let w = t.elapsed().as_micros();
            let t = Instant::now();
            let out = if j == 0 {
                old_read_col(path)
            } else {
                read_col(path)
            };
            let r = t.elapsed().as_micros();
            assert!(data.as_bytes() == out.as_bytes());
            drop(out);
            let other = if j != 0 {
                old_read_col(path)
            } else {
                read_col(path)
            };
            assert!(data.as_bytes() == other.as_bytes());
            println!("{round} {j} {w} {r}");
        }
    }
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}
