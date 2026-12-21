//! Issue #174: Compare `IncrementalBm25::freeze_snapshot` against a full
//! `Bm25Index::freeze` rebuild at 1%, 5%, and 20% churn (both equal-length
//! edits keeping `(N, avgdl)` constant and length-changing mixed churn).

use rulite_codegraph::bm25::{Bm25Index, IncrementalBm25};
use std::time::Instant;

fn make_doc(id: usize, seed: u64, len: usize) -> (String, String) {
    let mut state = seed ^ (id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut next = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let mut src = String::with_capacity(len * 8);
    for _ in 0..len {
        let tok = (next() % 180) as usize;
        src.push_str(&format!("t{tok:03} "));
    }
    (format!("src/f{id:04}.rs"), src)
}

fn main() {
    let n = 1000usize;
    let base_len = 24usize;
    let query = "t001 t007 t015 t042";

    println!(
        "Corpus: N={n} docs, base_len={base_len} tokens, vocab=180 (exact f64 bit-parity verified)"
    );
    for pct in [1usize, 5, 20] {
        let k_churn = n * pct / 100;

        // Mode A: equal-length edits (N and total_len unchanged -> dirty-term reuse).
        let mut inc_eq = IncrementalBm25::new().unwrap();
        let mut docs_eq: Vec<(String, String)> = (0..n).map(|i| make_doc(i, 1, base_len)).collect();
        for (p, s) in &docs_eq {
            inc_eq.push(p, s).unwrap();
        }
        let (snap_old, _) = inc_eq.freeze_snapshot().unwrap();
        let old_hits = snap_old.search(query, 10).unwrap();

        for (i, slot) in docs_eq.iter_mut().enumerate().take(k_churn) {
            let doc = make_doc(i, 200 + pct as u64, base_len);
            inc_eq.replace(i as u32, &doc.0, &doc.1).unwrap();
            *slot = doc;
        }
        let t_inc = Instant::now();
        let (snap_eq, st_eq) = inc_eq.freeze_snapshot().unwrap();
        let inc_ms = t_inc.elapsed().as_secs_f64() * 1000.0;

        let t_full = Instant::now();
        let mut full = Bm25Index::new().unwrap();
        for (p, s) in &docs_eq {
            full.push(p, s).unwrap();
        }
        let frozen = full.freeze().unwrap();
        let full_ms = t_full.elapsed().as_secs_f64() * 1000.0;

        let got_eq: Vec<_> = snap_eq
            .search(query, 10)
            .unwrap()
            .into_iter()
            .map(|(id, sc)| (id, sc.to_bits()))
            .collect();
        let exp_eq: Vec<_> = frozen
            .search(query, 10)
            .unwrap()
            .into_iter()
            .map(|(id, sc)| (id, sc.to_bits()))
            .collect();
        assert_eq!(got_eq, exp_eq, "equal-length parity mismatch at {pct}%");
        // Verify stale reader unchanged.
        assert_eq!(snap_old.search(query, 10).unwrap(), old_hits);

        println!(
            "equal-len churn {pct:2}%: inc={inc_ms:6.3} ms vs full={full_ms:6.3} ms ({:5.2}x) | stats_shifted={} refreshed_terms={} reused_terms={} refreshed_postings={} posting_bytes={}",
            full_ms / inc_ms.max(1e-6),
            st_eq.stats_shifted,
            st_eq.refreshed_terms,
            st_eq.reused_terms,
            st_eq.refreshed_postings,
            snap_eq.posting_bytes(),
        );

        // Mode B: length-changing edits (avgdl shifts -> all live terms re-scored from retained postings).
        let mut inc_sh = IncrementalBm25::new().unwrap();
        let mut docs_sh: Vec<(String, String)> = (0..n).map(|i| make_doc(i, 1, base_len)).collect();
        for (p, s) in &docs_sh {
            inc_sh.push(p, s).unwrap();
        }
        let _ = inc_sh.freeze_snapshot().unwrap();
        for (i, slot) in docs_sh.iter_mut().enumerate().take(k_churn) {
            let doc = make_doc(i, 300 + pct as u64, base_len + 1 + (i % 7));
            inc_sh.replace(i as u32, &doc.0, &doc.1).unwrap();
            *slot = doc;
        }
        let t_inc2 = Instant::now();
        let (snap_sh, st_sh) = inc_sh.freeze_snapshot().unwrap();
        let inc2_ms = t_inc2.elapsed().as_secs_f64() * 1000.0;

        let t_full2 = Instant::now();
        let mut full2 = Bm25Index::new().unwrap();
        for (p, s) in &docs_sh {
            full2.push(p, s).unwrap();
        }
        let frozen2 = full2.freeze().unwrap();
        let full2_ms = t_full2.elapsed().as_secs_f64() * 1000.0;

        let got_sh: Vec<_> = snap_sh
            .search(query, 10)
            .unwrap()
            .into_iter()
            .map(|(id, sc)| (id, sc.to_bits()))
            .collect();
        let exp_sh: Vec<_> = frozen2
            .search(query, 10)
            .unwrap()
            .into_iter()
            .map(|(id, sc)| (id, sc.to_bits()))
            .collect();
        assert_eq!(got_sh, exp_sh, "shifted parity mismatch at {pct}%");

        println!(
            "avgdl-chg churn {pct:2}%: inc={inc2_ms:6.3} ms vs full={full2_ms:6.3} ms ({:5.2}x) | stats_shifted={} refreshed_terms={} reused_terms={} refreshed_postings={} posting_bytes={}",
            full2_ms / inc2_ms.max(1e-6),
            st_sh.stats_shifted,
            st_sh.refreshed_terms,
            st_sh.reused_terms,
            st_sh.refreshed_postings,
            snap_sh.posting_bytes(),
        );
    }
}
