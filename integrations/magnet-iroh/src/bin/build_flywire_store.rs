//! build-flywire-store — materialise the FlyWire FAFB v783 (Codex
//! snapshot 783) connectome as a real `rulite-store` directory, from the
//! fly-brain line's column binaries (themselves produced by
//! `nebula-wasm/flybrain/prep.py` from the public Codex flat files).
//!
//! Inputs (column-major binaries: u64 LE row count, then one contiguous
//! f64 LE block per column):
//!   neurons_cols.bin — 7 cols [idx, x_nm, y_nm, z_nm, super_class_id,
//!                      group_id, nt_id], 139,255 rows (every neuron with
//!                      both a classification and coordinates).
//!   edges_cols.bin   — 3 cols [pre_idx, post_idx, synapses], aggregated
//!                      (pre, post) pairs with >= 5 total synapses,
//!                      sorted (pre asc, synapses desc).
//!
//! The published connections table keeps pairs with >= --min-synapses
//! total synapses (default 25): the full aggregated table is ~65 MB of
//! f64 columns, too heavy for a web snapshot; the >= 25 backbone is
//! ~5.9 MB. The threshold is a property of this snapshot, printed in the
//! output and recorded in the magnet manifest docs — never silent.
//!
//! Data licence: FlyWire Codex snapshot-783 derived data is CC BY-NC 4.0
//! (see nebula-wasm/flybrain/adr/DATA_LICENCE.md). This code is MIT.

use std::path::PathBuf;

use anyhow::{Context, Result};
use rulite_store::{ColKind, ColumnBatch, ColumnDef, Store};

fn get<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].as_str())
}
fn get_req<'a>(args: &'a [String], name: &str) -> Result<&'a str> {
    get(args, name).ok_or_else(|| anyhow::anyhow!("missing arg {name}"))
}

/// Read a column-major binary: u64 LE row count, then `ncols` contiguous
/// f64 LE columns of that length.
fn read_cols(path: &std::path::Path, ncols: usize) -> Result<(u64, Vec<Vec<f64>>)> {
    let raw = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    anyhow::ensure!(raw.len() >= 8, "{} too small", path.display());
    let n = u64::from_le_bytes(raw[0..8].try_into().unwrap());
    let expect = 8 + (n as usize) * ncols * 8;
    anyhow::ensure!(
        raw.len() == expect,
        "{} size {} != expected {} (n={} ncols={})",
        path.display(),
        raw.len(),
        expect,
        n,
        ncols
    );
    let mut cols = Vec::with_capacity(ncols);
    for c in 0..ncols {
        let base = 8 + c * (n as usize) * 8;
        let mut col = Vec::with_capacity(n as usize);
        for i in 0..n as usize {
            let off = base + i * 8;
            col.push(f64::from_le_bytes(raw[off..off + 8].try_into().unwrap()));
        }
        cols.push(col);
    }
    Ok((n, cols))
}

fn defs(names: &[&str]) -> Vec<ColumnDef> {
    names
        .iter()
        .map(|n| ColumnDef { name: n.to_string(), kind: ColKind::F64 })
        .collect()
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let neurons_bin = PathBuf::from(get_req(&args, "--neurons-bin")?);
    let edges_bin = PathBuf::from(get_req(&args, "--edges-bin")?);
    let out = PathBuf::from(get_req(&args, "--out")?);
    let min_syn: f64 = get(&args, "--min-synapses").unwrap_or("25").parse()?;

    let (n_neurons, neu) = read_cols(&neurons_bin, 7)?;
    let (n_pairs_all, edg) = read_cols(&edges_bin, 3)?;
    println!(
        "SOURCE neurons={} pairs_ge5={}",
        n_neurons, n_pairs_all
    );

    // Filter connections to >= min_syn total synapses, preserving the
    // source order (pre asc, synapses desc).
    let (pre, post, w) = (&edg[0], &edg[1], &edg[2]);
    let mut f_pre = Vec::new();
    let mut f_post = Vec::new();
    let mut f_w = Vec::new();
    let mut syn_sum: f64 = 0.0;
    for i in 0..pre.len() {
        if w[i] >= min_syn {
            f_pre.push(pre[i]);
            f_post.push(post[i]);
            f_w.push(w[i]);
            syn_sum += w[i];
        }
    }
    println!(
        "FILTER min_synapses={} pairs_kept={} synapses_kept={}",
        min_syn,
        f_pre.len(),
        syn_sum as i64
    );

    let store = Store::open(&out)?;
    store.create_table(
        1,
        "neurons",
        defs(&["idx", "x_nm", "y_nm", "z_nm", "super_class_id", "group_id", "nt_id"]),
        vec![],
    )?;
    store.create_table(2, "connections", defs(&["pre_idx", "post_idx", "synapses"]), vec![])?;
    let epoch = store.append_multi(vec![
        (1, neu.into_iter().map(ColumnBatch::F64).collect()),
        (
            2,
            vec![
                ColumnBatch::F64(f_pre),
                ColumnBatch::F64(f_post),
                ColumnBatch::F64(f_w),
            ],
        ),
    ])?;
    println!("STORE epoch={}", epoch);

    // Reopen (Store::open verifies the store's own checksums) and report.
    let store = Store::open(&out)?;
    let reader = store.reader();
    for id in store.table_ids() {
        let t = reader.table(id).expect("table just written");
        println!(
            "TABLE id={} name={} rows={} checksum={}",
            t.id,
            t.name,
            t.rows(),
            t.checksum()
        );
    }
    Ok(())
}
