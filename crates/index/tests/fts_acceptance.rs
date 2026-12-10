//! F9 acceptance tests (issue #12):
//!  (a) on a 1M-doc synthetic corpus, term lookup returns EXACTLY the
//!      reference posting set (rare / common / absent terms);
//!  (b) phrase mode == brute-force scan on a 10k-doc sample;
//!  (c) ANY / ALL modes == reference sets on the same sample.
//!
//! The reference implementation below is INDEPENDENT of
//! `rulite_index::fts::tokenize`: it lowercases the whole string up
//! front and splits with `str::split` on a predicate, a different
//! code path implementing the same documented rules (Unicode
//! lowercase; tokens = maximal `char::is_alphanumeric` runs).

use std::collections::HashMap;

use rulite_columns::SplitMix64;
use rulite_index::{FtsIndex, MatchMode, TextMatch};

// ---- independent reference -------------------------------------------

fn ref_tokenize(text: &str) -> Vec<String> {
    let lowered: String = text.chars().flat_map(char::to_lowercase).collect();
    lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn ref_postings(docs: &[String]) -> HashMap<String, Vec<u32>> {
    let mut map: HashMap<String, Vec<u32>> = HashMap::new();
    for (row, doc) in docs.iter().enumerate() {
        let mut toks = ref_tokenize(doc);
        toks.sort();
        toks.dedup();
        for t in toks {
            map.entry(t).or_default().push(row as u32);
        }
    }
    map
}

fn ref_search(docs: &[String], query: &str, mode: MatchMode) -> Vec<u32> {
    let qtoks = ref_tokenize(query);
    if qtoks.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (row, doc) in docs.iter().enumerate() {
        let toks = ref_tokenize(doc);
        let hit = match mode {
            MatchMode::Any => qtoks.iter().any(|t| toks.contains(t)),
            MatchMode::All => qtoks.iter().all(|t| toks.contains(t)),
            MatchMode::Phrase => {
                qtoks.len() <= toks.len()
                    && toks.windows(qtoks.len()).any(|w| w == qtoks.as_slice())
            }
        };
        if hit {
            out.push(row as u32);
        }
    }
    out
}

// ---- deterministic synthetic corpus -----------------------------------

const SPECIALS: [&str; 5] = ["são", "zürich", "café", "東京", "naïve"];

fn gen_corpus(n: usize, seed: u64) -> Vec<String> {
    let vocab: Vec<String> = (0..512).map(|i| format!("w{i:03}")).collect();
    let mut rng = SplitMix64(seed);
    let mut docs = Vec::with_capacity(n);
    for i in 0..n {
        if i < SPECIALS.len() {
            // guarantee the unicode specials occur (in known docs)
            docs.push(format!(
                "{} w000 {}",
                SPECIALS[i],
                SPECIALS[(i + 1) % SPECIALS.len()]
            ));
            continue;
        }
        let len = (rng.next_u64() % 41) as usize; // 0..=40 tokens, some empty docs
        let mut parts: Vec<&str> = Vec::with_capacity(len);
        for _ in 0..len {
            // skewed draw: average of two uniforms → head tokens common, tail rare
            let a = rng.next_u64() % 512;
            let b = rng.next_u64() % 512;
            parts.push(&vocab[((a + b) / 2) as usize]);
        }
        docs.push(parts.join(" "));
    }
    docs
}

fn q(terms: &str, mode: MatchMode) -> TextMatch {
    TextMatch {
        text_col: 3,
        terms: terms.to_string(),
        mode,
    }
}

// ---- acceptance (a): 1M docs, exact posting sets ----------------------

#[test]
fn acceptance_1m_term_postings_exact() {
    let docs = gen_corpus(1_000_000, 0xF95_0000_0000_0001);
    let refs: Vec<&str> = docs.iter().map(String::as_str).collect();
    let ix = FtsIndex::build_from_strs(&refs);
    let reference = ref_postings(&docs);

    // vocabulary sanity: every reference token is indexed and vice versa
    assert_eq!(
        ix.vocab_len(),
        reference.len(),
        "vocab size must match the reference exactly"
    );

    // sample: the most common token, a mid token, tail/rare tokens,
    // the unicode specials, and absent terms.
    let mut by_df: Vec<(&String, &Vec<u32>)> = reference.iter().collect();
    by_df.sort_by_key(|(_, v)| v.len());
    let rare = by_df[0].0.clone();
    let mid = by_df[by_df.len() / 2].0.clone();
    let common = by_df[by_df.len() - 1].0.clone();
    for term in [
        rare.as_str(),
        mid.as_str(),
        common.as_str(),
        "w000",
        "w511",
        "são",
        "zürich",
        "東京",
    ] {
        let want = reference.get(term).cloned().unwrap_or_default();
        assert_eq!(
            ix.postings_for(term),
            want,
            "posting set mismatch for term {term:?}"
        );
        assert_eq!(
            ix.doc_freq(term),
            want.len(),
            "doc freq mismatch for {term:?}"
        );
    }
    for absent in ["nonexistenttoken", "w9999", "notinvocab"] {
        assert_eq!(
            ix.postings_for(absent),
            Vec::<u32>::new(),
            "absent term {absent:?} must be empty"
        );
        assert_eq!(ix.doc_freq(absent), 0);
    }
    println!(
        "1M corpus: vocab={} build={:?} index_bytes={} raw_text_bytes={}",
        ix.vocab_len(),
        ix.build_time,
        ix.index_bytes(),
        ix.raw_text_bytes()
    );
}

// ---- acceptance (b)+(c): 10k sample, all modes vs brute force ---------

#[test]
fn acceptance_10k_all_modes_match_brute_force() {
    let docs = gen_corpus(10_000, 0xF95_0000_0000_0002);
    let refs: Vec<&str> = docs.iter().map(String::as_str).collect();
    let ix = FtsIndex::build_from_strs(&refs);

    let queries = [
        "w000",                   // single term
        "w000 w001",              // pair, any/all/phrase
        "w010 w200 w400",         // triple
        "são zürich",             // unicode phrase (planted in doc 0)
        "zürich café",            // unicode, not a planted phrase
        "W000, W001!",            // case + punctuation normalisation
        "absentterm w000",        // one absent term
        "absentterm otherabsent", // all absent
    ];
    for query in queries {
        for mode in [MatchMode::Any, MatchMode::All, MatchMode::Phrase] {
            let got = ix.search(&q(query, mode));
            let want = ref_search(&docs, query, mode);
            assert_eq!(got, want, "mode {mode:?} query {query:?}");
        }
    }
}
