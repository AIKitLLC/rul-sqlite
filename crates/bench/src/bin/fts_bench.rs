//! F9 acceptance measurements (issue #12), informational timings:
//! on a deterministic 1M-doc synthetic corpus — index build time,
//! term-lookup latency (median of 101), phrase-lookup latency on a
//! 10k sample, and index size vs raw text size. Correctness is NOT
//! asserted here (the acceptance tests in rulite-index do that);
//! this binary only measures.

use std::time::Instant;

use rulite_columns::SplitMix64;
use rulite_engine::{FtsIndex, MatchMode, TextMatch};

fn gen_corpus(n: usize, seed: u64) -> Vec<String> {
    let vocab: Vec<String> = (0..512).map(|i| format!("w{i:03}")).collect();
    let mut rng = SplitMix64(seed);
    let mut docs = Vec::with_capacity(n);
    for _ in 0..n {
        let len = (rng.next_u64() % 41) as usize;
        let mut parts: Vec<&str> = Vec::with_capacity(len);
        for _ in 0..len {
            let a = rng.next_u64() % 512;
            let b = rng.next_u64() % 512;
            parts.push(&vocab[((a + b) / 2) as usize]);
        }
        docs.push(parts.join(" "));
    }
    docs
}

fn median_us(mut f: impl FnMut() -> usize, iters: usize) -> (f64, usize) {
    let mut times = Vec::new();
    let mut last = 0;
    for _ in 0..iters {
        let t = Instant::now();
        last = f();
        times.push(t.elapsed().as_secs_f64() * 1e6);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (times[times.len() / 2], last)
}

fn main() {
    let docs = gen_corpus(1_000_000, 0xF95_0000_0000_0001);
    let refs: Vec<&str> = docs.iter().map(String::as_str).collect();
    let ix = FtsIndex::build_from_strs(&refs);

    let (common_us, common_n) = median_us(|| ix.postings_for("w000").len(), 101);
    let (mid_us, mid_n) = median_us(|| ix.postings_for("w256").len(), 101);
    let m = |terms: &str, mode: MatchMode| TextMatch {
        text_col: 3,
        terms: terms.to_string(),
        mode,
    };
    let (any_us, any_n) = median_us(|| ix.search(&m("w000 w256", MatchMode::Any)).len(), 101);
    let (all_us, all_n) = median_us(|| ix.search(&m("w000 w256", MatchMode::All)).len(), 101);

    let docs10k = gen_corpus(10_000, 0xF95_0000_0000_0002);
    let refs10k: Vec<&str> = docs10k.iter().map(String::as_str).collect();
    let ix10k = FtsIndex::build_from_strs(&refs10k);
    // a phrase that actually occurs: the first two tokens of the
    // first 10k-corpus doc with at least two tokens
    let phrase_src = docs10k
        .iter()
        .find(|d| d.split(' ').count() >= 2)
        .expect("a doc with >= 2 tokens");
    let phrase_q: String = phrase_src.split(' ').take(2).collect::<Vec<_>>().join(" ");
    let (phrase_us, phrase_n) =
        median_us(|| ix10k.search(&m(&phrase_q, MatchMode::Phrase)).len(), 101);

    println!("| metric | value |");
    println!("|---|---|");
    println!("| docs | {} |", ix.n_docs);
    println!("| vocab (distinct tokens) | {} |", ix.vocab_len());
    println!("| total token occurrences | {} |", ix.total_tokens());
    println!(
        "| index build time (1M docs) | {:.1} ms |",
        ix.build_time.as_secs_f64() * 1e3
    );
    println!("| raw text size | {} bytes |", ix.raw_text_bytes());
    println!(
        "| index size (total) | {} bytes ({:.1}% of raw) |",
        ix.index_bytes(),
        ix.index_bytes() as f64 / ix.raw_text_bytes() as f64 * 100.0
    );
    println!(
        "| posting payload (F1-compressed) | {} bytes |",
        ix.posting_bytes()
    );
    println!("| term lookup 'w000' (df={common_n}) median | {common_us:.1} µs |");
    println!("| term lookup 'w256' (df={mid_n}) median | {mid_us:.1} µs |");
    println!(
        "| ANY 'w000 w256' ({} rows) median | {any_us:.1} µs |",
        any_n
    );
    println!(
        "| ALL 'w000 w256' ({} rows) median | {all_us:.1} µs |",
        all_n
    );
    println!(
        "| PHRASE '{phrase_q}' on 10k docs ({} rows) median | {phrase_us:.1} µs |",
        phrase_n
    );
    println!(
        "| phrase index build (10k docs) | {:.1} ms |",
        ix10k.build_time.as_secs_f64() * 1e3
    );
}
