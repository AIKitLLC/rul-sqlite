//! F9 composition test (issue #12): search-then-aggregate.
//!
//! TextMatch row ids feed `agg_over_indices` over amount via
//! `TextEngine::text_match_agg`; the result must equal a brute-force
//! reference computed over the RAW TEXT (decoded values), tokenised
//! by an independent test-side tokeniser — never by the index.

use rulite_engine::{gen_text_dataset, MatchMode, TextEngine, TextMatch, COL_CITY, COL_STATUS};

fn ref_tokenize(text: &str) -> Vec<String> {
    let lowered: String = text.chars().flat_map(char::to_lowercase).collect();
    lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn ref_match(raw: &[String], query: &str, mode: MatchMode) -> Vec<u32> {
    let qtoks = ref_tokenize(query);
    if qtoks.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (row, doc) in raw.iter().enumerate() {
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

#[test]
fn search_then_sum_matches_brute_force_over_raw_text() {
    let tds = gen_text_dataset(20_000);
    let amounts = tds.base.amount.clone();
    let engine = TextEngine::new(tds);

    for (col, raw) in [
        (COL_CITY, engine.text_dataset().city.decode_all()),
        (COL_STATUS, engine.text_dataset().status.decode_all()),
    ] {
        let ix = engine.build_fts(col);
        let queries = [
            ("york", MatchMode::Any),        // token inside "New York"
            ("new york", MatchMode::Phrase), // phrase over a multi-word value
            ("york new", MatchMode::Phrase), // wrong order → no phrase hits
            ("san francisco", MatchMode::All),
            ("completed", MatchMode::Any), // status value (single token)
            ("on hold", MatchMode::Phrase), // status "on_hold" tokenises to [on, hold]
            ("zürich", MatchMode::Any),    // unicode value
            ("absenttoken", MatchMode::Any), // absent
        ];
        for (terms, mode) in queries {
            let m = TextMatch {
                text_col: col,
                terms: terms.to_string(),
                mode,
            };
            let rows = engine.text_match(&ix, &m);
            let want_rows = ref_match(&raw, terms, mode);
            assert_eq!(
                rows, want_rows,
                "rows mismatch col {col} query {terms:?} mode {mode:?}"
            );

            let agg = engine.text_match_agg(&ix, &m);
            let want_count = want_rows.len() as i64;
            let want_sum: f64 = want_rows.iter().map(|&r| amounts[r as usize]).sum();
            assert_eq!(agg.count, want_count, "count mismatch query {terms:?}");
            if want_count == 0 {
                assert_eq!(agg.sum, 0.0);
                assert_eq!(agg.min, None);
            } else {
                assert_eq!(
                    agg.sum, want_sum,
                    "search-then-sum mismatch query {terms:?}"
                );
            }
        }
    }
}
