//! Aggressive differential oracle tests for lazy/partial FTS posting decode
//! and tile-skipping intersection (#52).

use std::collections::{BTreeSet, HashMap};

use rulite_columns::SplitMix64;
use rulite_index::{tokenize, FtsIndex, MatchMode, TextMatch};

struct NaiveFts {
    postings: HashMap<String, Vec<u32>>,
    tokens_by_doc: Vec<Vec<String>>,
}

impl NaiveFts {
    fn build(docs: &[&str]) -> Self {
        let mut postings: HashMap<String, Vec<u32>> = HashMap::new();
        let mut tokens_by_doc = Vec::with_capacity(docs.len());
        for (row, &doc) in docs.iter().enumerate() {
            let toks = tokenize(doc);
            let mut seen = BTreeSet::new();
            for t in &toks {
                if seen.insert(t.clone()) {
                    postings.entry(t.clone()).or_default().push(row as u32);
                }
            }
            tokens_by_doc.push(toks);
        }
        Self {
            postings,
            tokens_by_doc,
        }
    }

    fn postings_for(&self, term: &str) -> Vec<u32> {
        let toks = tokenize(term);
        if toks.len() != 1 {
            return vec![];
        }
        self.postings.get(&toks[0]).cloned().unwrap_or_default()
    }

    fn search(&self, terms: &str, mode: MatchMode) -> Vec<u32> {
        let toks = tokenize(terms);
        if toks.is_empty() {
            return vec![];
        }
        match mode {
            MatchMode::Any => {
                let mut set = BTreeSet::new();
                for t in &toks {
                    if let Some(p) = self.postings.get(t) {
                        set.extend(p.iter().copied());
                    }
                }
                set.into_iter().collect()
            }
            MatchMode::All => {
                let mut out: Option<BTreeSet<u32>> = None;
                for t in &toks {
                    let cur: BTreeSet<u32> = self
                        .postings
                        .get(t)
                        .into_iter()
                        .flatten()
                        .copied()
                        .collect();
                    out = Some(match out {
                        None => cur,
                        Some(prev) => prev.intersection(&cur).copied().collect(),
                    });
                }
                out.unwrap_or_default().into_iter().collect()
            }
            MatchMode::Phrase => {
                let mut out = Vec::new();
                for (row, doc) in self.tokens_by_doc.iter().enumerate() {
                    if doc.len() >= toks.len() && doc.windows(toks.len()).any(|w| w == toks) {
                        out.push(row as u32);
                    }
                }
                out
            }
        }
    }
}

fn q(terms: &str, mode: MatchMode) -> TextMatch {
    TextMatch {
        text_col: 0,
        terms: terms.to_string(),
        mode,
    }
}

#[test]
fn fts_tile_boundary_and_skewed_skip_exact_vs_oracle() {
    // Construct a corpus with dense common terms spanning many 1024-doc tiles,
    // sparse terms landing right before/at/after tile boundaries (1023, 1024, 1025, 2047, 2048),
    // and gap-heavy postings that trigger DoubleDelta/Gorilla/Lz4/Raw diversity.
    let n = 8_500usize;
    let mut docs = Vec::with_capacity(n);
    for r in 0..n {
        let mut parts = vec!["common"];
        if r % 2 == 0 {
            parts.push("even");
        }
        if r % 3 == 0 {
            parts.push("third");
        }
        if r == 0 || r == 1023 || r == 1024 || r == 1025 || r == 2047 || r == 2048 || r == 8499 {
            parts.push("edge");
        }
        if r == 1 || r == 4096 || r == 8498 {
            parts.push("ultra");
        }
        if r % 197 == 5 {
            parts.push("jump");
        }
        if r % 500 == 0 {
            parts.push("rare");
            parts.push("phrase");
        }
        if r == 5000 || r == 5001 {
            parts.push("unicode");
            parts.push("Café");
            parts.push("Đà");
            parts.push("Nẵng");
        }
        if r % 11 == 0 && (1000..1050).contains(&r) {
            parts.push("cluster");
        }
        docs.push(parts.join(" "));
    }
    let refs: Vec<&str> = docs.iter().map(String::as_str).collect();
    let ix = FtsIndex::build_from_strs(&refs);
    let oracle = NaiveFts::build(&refs);

    for term in [
        "common",
        "even",
        "third",
        "edge",
        "ultra",
        "jump",
        "rare",
        "phrase",
        "café",
        "đà",
        "nẵng",
        "cluster",
        "missing",
        "",
        "two words",
    ] {
        assert_eq!(
            ix.postings_for(term),
            oracle.postings_for(term),
            "term={term:?}"
        );
        assert_eq!(
            ix.doc_freq(term),
            oracle.postings_for(term).len(),
            "df={term:?}"
        );
    }

    for terms in [
        "common ultra",
        "ultra common",
        "common edge",
        "even third edge",
        "common jump rare",
        "common missing",
        "rare phrase",
        "phrase rare",
        "café đà nẵng",
        "unicode café đà",
        "cluster common",
        "common even third jump",
        "common common ultra", // duplicate query terms
        "nonexistent",
        "  ---  ",
    ] {
        for mode in [MatchMode::Any, MatchMode::All, MatchMode::Phrase] {
            assert_eq!(
                ix.search(&q(terms, mode)),
                oracle.search(terms, mode),
                "terms={terms:?} mode={mode:?}"
            );
        }
    }
}

#[test]
fn fts_randomized_differential_fuzz_across_modes() {
    let mut rng = SplitMix64(0x0005_2F75_0001);
    let vocab = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "rare1", "rare2", "rare3",
        "são", "paulo", "zürich", "東京", "alpha",
    ];
    let n = 12_000usize;
    let mut docs = Vec::with_capacity(n);
    for _ in 0..n {
        let len = (rng.next_u64() % 9) as usize;
        let mut parts = Vec::with_capacity(len);
        for _ in 0..len {
            let r = rng.next_u64() % 100;
            let tok = if r < 35 {
                vocab[(rng.next_u64() % 2) as usize] // very high df
            } else if r < 70 {
                vocab[2 + (rng.next_u64() % 6) as usize] // mid df
            } else if r < 95 {
                vocab[8 + (rng.next_u64() % 4) as usize] // low-mid df
            } else {
                vocab[12 + (rng.next_u64() % 8) as usize] // rare + unicode
            };
            parts.push(tok);
        }
        docs.push(parts.join(" "));
    }
    let refs: Vec<&str> = docs.iter().map(String::as_str).collect();
    let ix = FtsIndex::build_from_strs(&refs);
    let oracle = NaiveFts::build(&refs);

    for _ in 0..200 {
        let qlen = 1 + (rng.next_u64() % 4) as usize;
        let terms: Vec<&str> = (0..qlen)
            .map(|_| vocab[(rng.next_u64() as usize) % vocab.len()])
            .collect();
        let query = terms.join(" ");
        for mode in [MatchMode::Any, MatchMode::All, MatchMode::Phrase] {
            assert_eq!(
                ix.search(&q(&query, mode)),
                oracle.search(&query, mode),
                "query={query:?} mode={mode:?}"
            );
        }
    }
}

#[test]
fn fts_non_delta_tile_codec_compatibility() {
    // Huge uneven jumps between doc ids that force Gorilla/Raw/DoubleDelta on
    // delta series still decode and intersect cleanly across tile boundaries.
    let n = 4_000usize;
    let mut docs: Vec<String> = vec!["bg".into(); n];
    // Quadratic spacing: 0, 1, 3, 6, 10, ...
    let mut pos = 0usize;
    let mut step = 1usize;
    let mut quad_hits = Vec::new();
    while pos < n {
        docs[pos].push_str(" quad");
        quad_hits.push(pos as u32);
        pos += step;
        step += 1;
    }
    // Every 2nd doc inside [0, 3000) to force multiple tiles on "bg" & "even".
    for (i, d) in docs.iter_mut().enumerate() {
        if i % 2 == 0 {
            d.push_str(" even");
        }
    }
    let refs: Vec<&str> = docs.iter().map(String::as_str).collect();
    let ix = FtsIndex::build_from_strs(&refs);
    let oracle = NaiveFts::build(&refs);

    assert_eq!(ix.postings_for("quad"), quad_hits);
    assert_eq!(
        ix.search(&q("bg quad", MatchMode::All)),
        oracle.search("bg quad", MatchMode::All)
    );
    assert_eq!(
        ix.search(&q("even quad", MatchMode::All)),
        oracle.search("even quad", MatchMode::All)
    );
    assert_eq!(
        ix.search(&q("quad even", MatchMode::Phrase)),
        oracle.search("quad even", MatchMode::Phrase)
    );
    assert_eq!(
        ix.search(&q("bg even quad", MatchMode::Any)),
        oracle.search("bg even quad", MatchMode::Any)
    );
}
