//! Check F1 on several distributions. Keep negative timing results.
use rulite_columns::{
    codec::{filter_count_sum, CompressedColumn},
    gen_dataset, SplitMix64,
};
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};
use std::{hint::black_box, time::Instant};

fn main() {
    let root =
        std::path::PathBuf::from(std::env::args_os().nth(1).expect("fresh output directory"));
    std::fs::create_dir(&root).unwrap();
    let n = 1_000_000;
    for shape in ["events", "clustered", "random"] {
        let mut d = gen_dataset(n);
        if shape == "clustered" {
            let clustered = d.clustered();
            d.id = clustered.id;
            d.amount = clustered.amount;
            d.category = clustered.category;
        } else if shape == "random" {
            let mut rng = SplitMix64(0xC0DE_0067);
            for i in (1..n).rev() {
                d.id.swap(i, (rng.next_u64() % (i + 1) as u64) as usize);
            }
            for x in &mut d.amount {
                *x = f64::from(rng.next_u64() as u32);
            }
        }
        let cols = [&d.id, &d.category, &d.amount];
        let [ids, cats, amount] = cols.map(|c| CompressedColumn::compress(c));
        let bytes = [&ids, &cats, &amount].map(|c| c.framed_bytes());
        let dir = root.join(shape);
        {
            let db = Store::open_compressed(&dir).unwrap();
            let defs = ["id", "category", "amount"]
                .map(|s| ColumnDef {
                    name: s.into(),
                    kind: ColKind::F64,
                })
                .to_vec();
            db.create_table(1, "events", defs, vec![]).unwrap();
            db.append(1, cols.map(|c| ColumnBatch::F64(c.clone())).into())
                .unwrap();
        }
        let db = Store::open(&dir).unwrap();
        let r = db.reader();
        let t = r.table_ref(1).unwrap();
        assert_eq!(t.columns.len(), 3);
        for (c, expected) in t.columns.iter().zip(cols) {
            let v = c.as_f64();
            assert_eq!(v.len(), n);
            assert!(v
                .iter()
                .zip(expected)
                .all(|(x, y)| x.to_bits() == y.to_bits()));
        }
        for filtered in [false, true] {
            let mut want = (0i64, 0u64);
            for (&cat, &a) in d.category.iter().zip(&d.amount) {
                if !filtered || cat == 3.0 {
                    want.0 += 1;
                    want.1 += a as u64;
                }
            }
            assert!(want.1 < 1 << 53);
            let mut times = [vec![], vec![]];
            for round in 0..24 {
                for offset in 0..2 {
                    let slot = (round + offset) % 2;
                    let start = Instant::now();
                    let got = black_box(match (slot, filtered) {
                        (0, false) => (n as i64, black_box(&d.amount).iter().sum()),
                        (0, true) => black_box(&d.category)
                            .iter()
                            .zip(&d.amount)
                            .filter(|(&c, _)| c == 3.0)
                            .fold((0i64, 0.0), |(k, s), (_, &x)| (k + 1, s + x)),
                        (_, false) => black_box(&amount).count_sum(),
                        (_, true) => filter_count_sum(black_box(&cats), &amount, 3.0),
                    });
                    let ns = start.elapsed().as_nanos();
                    assert_eq!(got, (want.0, want.1 as f64));
                    if round >= 3 {
                        times[slot].push(ns);
                    }
                }
            }
            println!(
                r#"{{"shape":"{shape}","filtered":{filtered},"bytes":{bytes:?},"count":{},"sum":{},"raw_ns":{:?},"codec_ns":{:?}}}"#,
                want.0, want.1, times[0], times[1]
            );
        }
    }
}
