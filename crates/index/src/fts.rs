//! F9 — full-text search over dictionary text (roadmap F9, issue #12).
//!
//! L1 stores text as dictionary + codes. FTS adds an inverted index
//! over TOKENS of the decoded text:
//!
//!   token → posting list of row ids (sorted ascending, each row once
//!   per token no matter how often the token occurs in that row's
//!   value).
//!
//! ## Tokenisation rules (normative — the reference implementations
//! in the tests follow exactly these rules, written independently)
//!
//! 1. The input string is lowercased with full Unicode case folding
//!    per character (`char::to_lowercase`, which may expand one char
//!    to several, e.g. 'İ').
//! 2. A token is a maximal run of characters for which
//!    `char::is_alphanumeric` is true (Unicode-aware: letters and
//!    numbers of any script; underscores, punctuation, whitespace and
//!    symbols are separators).
//! 3. Tokens are kept in document order; duplicates are kept in the
//!    per-document token sequence (phrase mode needs them) but a row
//!    appears only once in a token's posting list.
//! 4. An empty or separator-only string yields zero tokens.
//!
//! Query strings are tokenised with the same function, so case and
//! punctuation in a query never need to match the stored text.
//!
//! ## Storage form
//!
//! Posting lists are stored COMPRESSED with the F1 codec stack
//! (`rulite_columns::codec::CompressedColumn`): each posting list is
//! turned into its delta series (first row id, then successive
//! differences — all small non-negative integers, exactly the shape
//! the F1 Delta codec was built for) and compressed; the codec picks
//! the smallest per-tile encoding and `Raw` is always a candidate, so
//! a list never grows beyond raw size plus a small header. Lookup
//! decodes the delta series and prefix-sums it back to row ids
//! (integer-valued f64, exact below 2^53 — the project premise).
//!
//! Phrase mode additionally needs token positions. v1 keeps the
//! per-document token-id sequences (u32 into the FTS token
//! dictionary) in one flat `Vec<u32>` plus a u32 offsets array —
//! this is the one part not
//! F1-compressed: positions are only consulted for the candidate rows
//! that already passed the ALL intersection, the sequences are short
//! (one entry per token occurrence), and delta-compressing thousands
//! of tiny per-doc runs through a per-tile codec would pay a header
//! per document for near-zero gain. Stated honestly; revisiting it is
//! a follow-up if phrase workloads grow.
//!
//! ## Lifecycle / staleness invariant
//!
//! The index is built in RAM at build time over an immutable
//! snapshot (a [`TextColumn`] as decoded at build time) — the same
//! lifecycle as the F5 pruning metadata. It is NOT persisted in store
//! snapshots in v1 (documented follow-up). Because the source column
//! is immutable and the index holds no reference back to mutable
//! state, an index can never return stale results *for the dataset
//! it was built from*: build a new index for a new snapshot.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rulite_columns::codec::{decode_delta_prefix_u32_scratch, CompressedColumn, TILE};
use rulite_columns::TextColumn;

/// Tokenise `text` per the rules in this module's docs.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in text.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Match mode for a [`TextMatch`] query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchMode {
    /// OR: rows containing at least one query term.
    Any,
    /// AND: rows containing every query term (anywhere in the value).
    All,
    /// Rows whose value contains the query terms as adjacent tokens
    /// in order (a phrase). A single-term phrase degenerates to a
    /// plain term lookup.
    Phrase,
}

/// The F9 frame shape: `TextMatch { text_col, terms, mode }`.
///
/// `terms` is the raw query string; it is tokenised with
/// [`tokenize`] at search time, so `"São Paulo"` in Phrase mode is
/// the two-token phrase [são, paulo]. `text_col` names the column
/// the index was built over (carried for frame-shape fidelity; the
/// index itself is per-column, so the engine checks it matches).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextMatch {
    pub text_col: usize,
    pub terms: String,
    pub mode: MatchMode,
}

struct Posting {
    /// F1-compressed delta series of the sorted posting list.
    deltas: CompressedColumn,
    /// Last row id stored in each tile (`tile_ends.len() == deltas.tiles.len()`).
    /// Enables O(log tiles) skipping and independent per-tile decoding because
    /// tile `t`'s starting accumulator is `if t == 0 { 0 } else { tile_ends[t - 1] }`.
    tile_ends: Box<[u32]>,
    /// Posting-list length (row count), so lookups can pre-size.
    len: usize,
}

impl Posting {
    fn from_sorted_rows(rows: &[u32]) -> Self {
        let mut series = Vec::with_capacity(rows.len());
        let mut prev: i64 = 0;
        for (i, &r) in rows.iter().enumerate() {
            if i == 0 {
                series.push(r as f64);
            } else {
                series.push((r as i64 - prev) as f64);
            }
            prev = r as i64;
        }
        let tile_ends: Box<[u32]> = rows
            .chunks(TILE)
            .map(|c| *c.last().expect("non-empty chunk"))
            .collect();
        Posting {
            deltas: CompressedColumn::compress(&series),
            tile_ends,
            len: rows.len(),
        }
    }

    fn decode(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.len);
        let mut ibuf = Vec::with_capacity(TILE);
        let mut fbuf = Vec::new();
        let mut tile_buf = Vec::with_capacity(TILE);
        let mut acc: i64 = 0;
        for t in &self.deltas.tiles {
            acc = decode_delta_prefix_u32_scratch(
                t.codec,
                &t.data,
                t.len,
                acc,
                &mut ibuf,
                &mut fbuf,
                &mut tile_buf,
            );
            out.extend_from_slice(&tile_buf);
        }
        debug_assert_eq!(out.len(), self.len);
        out
    }

    /// Filter strictly-ascending `cand` in place to rows also present in `self`,
    /// decoding only the tiles that overlap surviving candidates.
    fn intersect_sorted(&self, cand: &mut Vec<u32>) {
        if cand.is_empty() || self.tile_ends.is_empty() {
            cand.clear();
            return;
        }
        let max_doc = *self.tile_ends.last().unwrap();
        let mut tile_buf = Vec::new();
        let mut ibuf = Vec::new();
        let mut fbuf = Vec::new();

        // When candidate density is high (e.g. two high-df terms), a sequential
        // two-pointer merge across tiles avoids log2(TILE) binary searches per doc.
        if cand.len().saturating_mul(8) >= self.len {
            let mut acc = 0i64;
            let mut read = 0usize;
            let mut write = 0usize;
            for (ti, t) in self.deltas.tiles.iter().enumerate() {
                if read >= cand.len() {
                    break;
                }
                let tile_end = self.tile_ends[ti];
                if cand[read] > tile_end {
                    acc = tile_end as i64;
                    continue;
                }
                acc = decode_delta_prefix_u32_scratch(
                    t.codec,
                    &t.data,
                    t.len,
                    acc,
                    &mut ibuf,
                    &mut fbuf,
                    &mut tile_buf,
                );
                let mut p = 0usize;
                while read < cand.len() && p < tile_buf.len() {
                    let c = cand[read];
                    if c > tile_end {
                        break;
                    }
                    let d = tile_buf[p];
                    match c.cmp(&d) {
                        std::cmp::Ordering::Less => read += 1,
                        std::cmp::Ordering::Greater => p += 1,
                        std::cmp::Ordering::Equal => {
                            cand[write] = c;
                            write += 1;
                            read += 1;
                            p += 1;
                        }
                    }
                }
                while read < cand.len() && cand[read] <= tile_end {
                    read += 1;
                }
            }
            cand.truncate(write);
            return;
        }

        let mut tile_idx = 0usize;
        let mut loaded_tile: Option<usize> = None;
        let mut tile_cursor = 0usize;
        let mut write = 0usize;
        for read in 0..cand.len() {
            let target = cand[read];
            if target > max_doc {
                break;
            }
            // Advance to the first tile whose last doc >= target using
            // exponential search when jumping over multiple tiles.
            if self.tile_ends[tile_idx] < target {
                let mut step = 1usize;
                let mut lo = tile_idx + 1;
                while lo + step < self.tile_ends.len() && self.tile_ends[lo + step] < target {
                    lo += step;
                    step <<= 1;
                }
                let hi = (lo + step).min(self.tile_ends.len());
                tile_idx = lo + self.tile_ends[lo..hi].partition_point(|&end| end < target);
                if tile_idx >= self.tile_ends.len() {
                    break;
                }
            }
            if loaded_tile != Some(tile_idx) {
                let t = &self.deltas.tiles[tile_idx];
                let prev_acc = if tile_idx == 0 {
                    0i64
                } else {
                    self.tile_ends[tile_idx - 1] as i64
                };
                decode_delta_prefix_u32_scratch(
                    t.codec,
                    &t.data,
                    t.len,
                    prev_acc,
                    &mut ibuf,
                    &mut fbuf,
                    &mut tile_buf,
                );
                loaded_tile = Some(tile_idx);
                tile_cursor = 0;
            }
            // Locate target inside the decoded tile slice starting at tile_cursor.
            let slice = &tile_buf[tile_cursor..];
            if slice.is_empty() {
                continue;
            }
            let found = if slice[0] == target {
                Ok(0)
            } else if slice.len() > 1 && slice[1] == target {
                Ok(1)
            } else {
                slice.binary_search(&target)
            };
            match found {
                Ok(rel) => {
                    cand[write] = target;
                    write += 1;
                    tile_cursor += rel + 1;
                }
                Err(rel) => {
                    tile_cursor += rel;
                }
            }
        }
        cand.truncate(write);
    }

    fn skip_bytes(&self) -> usize {
        self.tile_ends.len() * std::mem::size_of::<u32>()
    }
}

fn merge_union(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

/// Inverted index over one TEXT column. Immutable after build.
pub struct FtsIndex {
    /// Token dictionary: token id → token string.
    vocab: Vec<String>,
    token_id: HashMap<String, u32>,
    postings: Vec<Posting>,
    /// Per-document token-id sequences (phrase positions), stored
    /// flat: document `r`'s sequence is
    /// `doc_tokens[doc_offsets[r]..doc_offsets[r + 1]]`.
    doc_tokens: Vec<u32>,
    doc_offsets: Vec<u32>,
    /// Raw text size: sum of the decoded values' byte lengths.
    raw_text_bytes: usize,
    pub n_docs: usize,
    pub build_time: Duration,
}

impl FtsIndex {
    /// Build the index over a dictionary-encoded TEXT column. The
    /// column is decoded row by row through its L1 dictionary — the
    /// index is over the TOKENS of the decoded values.
    pub fn build(col: &TextColumn) -> FtsIndex {
        let values: Vec<&str> = (0..col.len()).map(|r| col.value_at(r)).collect();
        FtsIndex::build_from_strs(&values)
    }

    /// Build the index over raw document strings (same code path;
    /// used by the synthetic-corpus benches/tests).
    pub fn build_from_strs(docs: &[&str]) -> FtsIndex {
        let t = Instant::now();
        let mut vocab: Vec<String> = Vec::new();
        let mut token_id: HashMap<String, u32> = HashMap::new();
        let mut raw_postings: Vec<Vec<u32>> = Vec::new();
        let mut doc_tokens: Vec<u32> = Vec::new();
        let mut doc_offsets: Vec<u32> = Vec::with_capacity(docs.len() + 1);
        doc_offsets.push(0);
        let mut raw_text_bytes = 0usize;

        for (row, doc) in docs.iter().enumerate() {
            raw_text_bytes += doc.len();
            let toks = tokenize(doc);
            let mut ids: Vec<u32> = Vec::with_capacity(toks.len());
            for tok in toks {
                let id = match token_id.get(&tok) {
                    Some(&id) => id,
                    None => {
                        let id = vocab.len() as u32;
                        token_id.insert(tok.clone(), id);
                        vocab.push(tok);
                        raw_postings.push(Vec::new());
                        id
                    }
                };
                ids.push(id);
            }
            // Posting lists: this row once per distinct token.
            let mut dedup = ids.clone();
            dedup.sort_unstable();
            dedup.dedup();
            for id in dedup {
                raw_postings[id as usize].push(row as u32);
            }
            doc_tokens.extend_from_slice(&ids);
            doc_offsets.push(doc_tokens.len() as u32);
        }

        // Rows were visited in ascending order, so every posting list
        // is already sorted. Compress each as its delta series (F1)
        // with compact per-tile skip metadata.
        let postings: Vec<Posting> = raw_postings
            .iter()
            .map(|rows| Posting::from_sorted_rows(rows))
            .collect();

        FtsIndex {
            vocab,
            token_id,
            postings,
            doc_tokens,
            doc_offsets,
            raw_text_bytes,
            n_docs: docs.len(),
            build_time: t.elapsed(),
        }
    }

    /// Number of distinct tokens in the index.
    pub fn vocab_len(&self) -> usize {
        self.vocab.len()
    }

    /// Total token occurrences across all documents.
    pub fn total_tokens(&self) -> usize {
        self.doc_tokens.len()
    }

    /// One document's token-id sequence (phrase positions).
    pub fn doc_token_seq(&self, row: usize) -> &[u32] {
        &self.doc_tokens[self.doc_offsets[row] as usize..self.doc_offsets[row + 1] as usize]
    }

    /// Sum of the decoded values' byte lengths (the "raw text size"
    /// the index size is compared against).
    pub fn raw_text_bytes(&self) -> usize {
        self.raw_text_bytes
    }

    /// Index size in bytes: F1-compressed posting payloads (incl.
    /// per-list framing estimate of 5 bytes/tile + payload), token
    /// dictionary strings + hash-map allowance, and the per-document
    /// token-id sequences (4 bytes per token occurrence).
    pub fn index_bytes(&self) -> usize {
        let postings: usize = self
            .postings
            .iter()
            .map(|p| p.deltas.framed_bytes() + p.skip_bytes())
            .sum();
        let dict: usize =
            self.vocab.iter().map(|v| v.len() + 32).sum::<usize>() + self.token_id.len() * 16;
        let docs: usize = self.doc_tokens.len() * 4 + self.doc_offsets.len() * 4;
        postings + dict + docs
    }

    /// Posting-list bytes only (the F1-compressed part).
    pub fn posting_bytes(&self) -> usize {
        self.postings.iter().map(|p| p.deltas.payload_bytes()).sum()
    }

    /// The posting list for one term (already tokenised form: the
    /// term is run through [`tokenize`] and must yield exactly one
    /// token; anything else — absent term, multi-token string —
    /// yields an empty list). Sorted ascending.
    pub fn postings_for(&self, term: &str) -> Vec<u32> {
        let toks = tokenize(term);
        if toks.len() != 1 {
            return Vec::new();
        }
        match self.token_id.get(&toks[0]) {
            Some(&id) => self.postings[id as usize].decode(),
            None => Vec::new(),
        }
    }

    /// Document frequency of a single term (0 if absent).
    pub fn doc_freq(&self, term: &str) -> usize {
        let toks = tokenize(term);
        if toks.len() != 1 {
            return 0;
        }
        self.token_id
            .get(&toks[0])
            .map_or(0, |&id| self.postings[id as usize].len)
    }

    /// Run a [`TextMatch`] query: matching row ids, sorted ascending,
    /// each row once. An empty tokenised query matches nothing.
    pub fn search(&self, m: &TextMatch) -> Vec<u32> {
        let toks = tokenize(&m.terms);
        if toks.is_empty() {
            return Vec::new();
        }
        let ids: Vec<Option<u32>> = toks.iter().map(|t| self.token_id.get(t).copied()).collect();
        match m.mode {
            MatchMode::Any => {
                let mut unique: Vec<_> = ids.into_iter().flatten().collect();
                unique.sort_unstable();
                unique.dedup();
                let mut out: Vec<u32> = Vec::new();
                for id in unique {
                    let list = self.postings[id as usize].decode();
                    if out.is_empty() {
                        out = list;
                    } else {
                        out = merge_union(&out, &list);
                    }
                }
                out
            }
            MatchMode::All | MatchMode::Phrase => {
                // Any absent term kills an AND/phrase query.
                if ids.iter().any(|i| i.is_none()) {
                    return Vec::new();
                }
                let ids: Vec<u32> = ids.into_iter().map(Option::unwrap).collect();
                // Intersect shortest first, decoding only tiles that overlap
                // surviving candidates. Preserve `ids` for phrase order.
                let mut unique = ids.clone();
                unique.sort_unstable();
                unique.dedup();
                unique.sort_unstable_by_key(|&id| self.postings[id as usize].len);
                let mut cand = self.postings[unique[0] as usize].decode();
                for &id in &unique[1..] {
                    if cand.is_empty() {
                        return cand;
                    }
                    self.postings[id as usize].intersect_sorted(&mut cand);
                }
                if m.mode == MatchMode::All {
                    return cand;
                }
                // Phrase: keep candidates whose token sequence
                // contains the query ids as a contiguous run.
                cand.retain(|&row| contains_phrase(self.doc_token_seq(row as usize), &ids));
                cand
            }
        }
    }
}

fn contains_phrase(doc: &[u32], phrase: &[u32]) -> bool {
    if phrase.is_empty() || doc.len() < phrase.len() {
        return false;
    }
    doc.windows(phrase.len()).any(|w| w == phrase)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(docs: &[&str]) -> FtsIndex {
        FtsIndex::build_from_strs(docs)
    }

    fn q(terms: &str, mode: MatchMode) -> TextMatch {
        TextMatch {
            text_col: 0,
            terms: terms.to_string(),
            mode,
        }
    }

    #[test]
    fn tokenisation_rules() {
        assert_eq!(tokenize("Hello, World!"), vec!["hello", "world"]);
        assert_eq!(
            tokenize("São Paulo — Đà Nẵng"),
            vec!["são", "paulo", "đà", "nẵng"]
        );
        assert_eq!(
            tokenize("foo_bar baz42 42baz"),
            vec!["foo", "bar", "baz42", "42baz"]
        );
        assert_eq!(tokenize(""), Vec::<String>::new());
        assert_eq!(tokenize(" — ☕ "), Vec::<String>::new());
        assert_eq!(tokenize("Zürich"), vec!["zürich"]);
        assert_eq!(tokenize("naïve café"), vec!["naïve", "café"]);
    }

    #[test]
    fn postings_are_sorted_deduped_and_exact() {
        let ix = idx(&["a b a", "b c", "a", "", "c a b"]);
        assert_eq!(ix.postings_for("a"), vec![0, 2, 4]);
        assert_eq!(ix.postings_for("b"), vec![0, 1, 4]);
        assert_eq!(ix.postings_for("c"), vec![1, 4]);
        assert_eq!(ix.postings_for("absent"), Vec::<u32>::new());
        assert_eq!(ix.doc_freq("a"), 3);
    }

    #[test]
    fn any_all_phrase_modes() {
        let ix = idx(&[
            "the quick brown fox",
            "quick brown",
            "brown quick fox",
            "the fox",
        ]);
        assert_eq!(ix.search(&q("quick fox", MatchMode::Any)), vec![0, 1, 2, 3]);
        assert_eq!(ix.search(&q("quick fox", MatchMode::All)), vec![0, 2]);
        assert_eq!(ix.search(&q("quick brown", MatchMode::Phrase)), vec![0, 1]);
        assert_eq!(ix.search(&q("brown quick", MatchMode::Phrase)), vec![2]);
        assert_eq!(
            ix.search(&q("quick absent", MatchMode::All)),
            Vec::<u32>::new()
        );
        assert_eq!(
            ix.search(&q("quick absent", MatchMode::Phrase)),
            Vec::<u32>::new()
        );
        assert_eq!(ix.search(&q("quick absent", MatchMode::Any)), vec![0, 1, 2]);
        assert_eq!(ix.search(&q("", MatchMode::Any)), Vec::<u32>::new());
        // case/punctuation in the query are normalised away
        assert_eq!(
            ix.search(&q("QUICK, Brown!", MatchMode::Phrase)),
            vec![0, 1]
        );
        // single-term phrase == term lookup
        assert_eq!(
            ix.search(&q("fox", MatchMode::Phrase)),
            ix.postings_for("fox")
        );
    }

    #[test]
    fn phrase_needs_adjacency_within_one_value() {
        // "a" ends one doc and "b" starts the next — never a phrase.
        let ix = idx(&["x a", "b y", "a b", "b a b"]);
        assert_eq!(ix.search(&q("a b", MatchMode::Phrase)), vec![2, 3]);
    }

    #[test]
    fn compressed_postings_roundtrip_on_long_lists() {
        // One token in every row + a sparse token: exercises the F1
        // delta codec across tile boundaries (>1024 postings).
        let docs: Vec<String> = (0..5_000)
            .map(|i| {
                if i % 97 == 0 {
                    "common rare".to_string()
                } else {
                    "common".to_string()
                }
            })
            .collect();
        let refs: Vec<&str> = docs.iter().map(String::as_str).collect();
        let ix = FtsIndex::build_from_strs(&refs);
        let want_common: Vec<u32> = (0..5_000).collect();
        assert_eq!(ix.postings_for("common"), want_common);
        let want_rare: Vec<u32> = (0..5_000).step_by(97).map(|i| i as u32).collect();
        assert_eq!(ix.postings_for("rare"), want_rare);
        assert!(
            ix.posting_bytes() < want_common.len() * 4,
            "delta codec must beat raw u32 postings"
        );
    }
}
