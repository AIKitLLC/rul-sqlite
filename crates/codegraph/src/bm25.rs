//! In-memory lexical retrieval over code documents. The host builds postings,
//! gathers/scatters lanes and selects top-k. All score arithmetic lives in Rul.
use rulite_rul::VerifiedHandle;
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use std::sync::Arc;
const BLOCK: usize = 1024;
const PROGRAM: &str = include_str!("../rul/bm25.rl");

/// Row IDs follow insertion order. Insert in path order for path-based ties.
pub struct Bm25Index {
    postings: HashMap<String, Vec<(u32, u32)>>,
    lengths: Vec<u32>,
    total: u64,
    program: VerifiedHandle,
}

fn words(s: &str) -> Vec<String> {
    crate::tokenize(s)
}

impl Bm25Index {
    /// Assemble once. No fallback to host scoring on verifier or engine errors.
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            postings: HashMap::new(),
            lengths: Vec::new(),
            total: 0,
            program: VerifiedHandle::assemble(&PROGRAM.replace("__N__", &BLOCK.to_string()))?,
        })
    }
    /// Index one file, including its path, with the CodeGraph benchmark tokenizer.
    pub fn push(&mut self, path: &str, source: &str) -> Result<u32, String> {
        let id = u32::try_from(self.lengths.len()).map_err(|_| "too many documents")?;
        let mut tokens = words(path);
        tokens.extend(words(source));
        let len = u32::try_from(tokens.len()).map_err(|_| "document too large")?;
        for w in tokens {
            let list = match self.postings.get_mut(w.as_str()) {
                Some(p) => p,
                None => self.postings.entry(w).or_default(),
            };
            if let Some((last, tf)) = list.last_mut() {
                if *last == id {
                    *tf += 1;
                    continue;
                }
            }
            list.push((id, 1));
        }
        self.lengths.push(len);
        self.total += u64::from(len);
        Ok(id)
    }
    /// Return up to k matching (row ID, score) pairs. Repeated query terms count once.
    pub fn search(&self, query: &str, k: usize) -> Result<Vec<(u32, f64)>, String> {
        if k == 0 || self.total == 0 {
            return Ok(vec![]);
        }
        let mut scores = vec![0.; self.lengths.len()];
        let docs = [self.lengths.len() as f64; BLOCK];
        let total = [self.total as f64; BLOCK];
        for term in words(query).into_iter().collect::<BTreeSet<_>>() {
            let Some(list) = self.postings.get(term.as_str()) else {
                continue;
            };
            let df = [list.len() as f64; BLOCK];
            for chunk in list.chunks(BLOCK) {
                let mut tf = [0.; BLOCK];
                let mut dl = [0.; BLOCK];
                let mut prev = [0.; BLOCK];
                for (j, &(row, count)) in chunk.iter().enumerate() {
                    tf[j] = f64::from(count);
                    dl[j] = self.lengths[row as usize].into();
                    prev[j] = scores[row as usize];
                }
                let out = self
                    .program
                    .execute_column(&[&tf, &dl, &prev, &df, &docs, &total])?;
                if out.len() != BLOCK {
                    return Err("unexpected BM25 column length".into());
                }
                for (&(row, _), score) in chunk.iter().zip(out) {
                    if !score.is_finite() || score <= 0. {
                        return Err("invalid BM25 score".into());
                    }
                    scores[row as usize] = score;
                }
            }
        }
        let mut hits: Vec<_> = scores
            .into_iter()
            .enumerate()
            .filter(|(_, s)| *s > 0.)
            .map(|(i, s)| (i as u32, s))
            .collect();
        let cmp = |a: &(u32, f64), b: &(u32, f64)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
        if hits.len() > k {
            hits.select_nth_unstable_by(k, cmp);
            hits.truncate(k);
        }
        hits.sort_unstable_by(cmp);
        Ok(hits)
    }
}
const GROUP: usize = 128;
const ADD: &str = include_str!("../rul/bm25_add.rl");
const ADD4: &str = include_str!("../rul/bm25_add4.rl");
const ADD8: &str = include_str!("../rul/bm25_add8.rl");
const ADD16: &str = include_str!("../rul/bm25_add16.rl");

/// Read-only BM25 snapshot. Impacts depend on all rows, so appending requires a rebuild.
pub struct FrozenBm25 {
    terms: HashMap<String, Impacts>,
    groups: usize,
    add: VerifiedHandle,
    add4: VerifiedHandle,
    add8: VerifiedHandle,
    add16: VerifiedHandle,
}

struct Impacts {
    values: Box<[f64]>,
    rows: Layout,
}

// One row per document at most, so both the lane and the relative
// position of a maximum within a group always fit in seven bits.
const _: () = assert!(GROUP <= 128);
enum Layout {
    Sparse(Box<[u32]>),
    Grouped {
        lanes: Box<[u8]>,
        starts: Box<[u32]>,
        peaks: Box<[u8]>,
    },
}

impl Impacts {
    fn build(list: &[(u32, u32)], scores: &[f64], groups: usize) -> Result<Self, String> {
        if scores.iter().any(|s| !s.is_finite() || *s <= 0.) {
            return Err("invalid BM25 score".into());
        }
        // Grouped rows cost one byte each plus five per group and a u32 sentinel.
        // Require at least two postings per group on average before switching.
        let rows = if list.len() <= 2 * groups || list.len() > u32::MAX as usize {
            Layout::Sparse(list.iter().map(|p| p.0).collect())
        } else {
            let mut starts = Vec::with_capacity(groups + 1);
            let mut peaks = vec![0u8; groups];
            let mut lanes = Vec::with_capacity(list.len());
            for (i, &(row, _)) in list.iter().enumerate() {
                let group = row as usize / GROUP;
                while starts.len() <= group {
                    starts.push(i as u32);
                }
                let start = starts[group] as usize;
                if scores[i] > scores[start + peaks[group] as usize] {
                    peaks[group] = (i - start) as u8;
                }
                lanes.push((row as usize % GROUP) as u8);
            }
            starts.resize(groups + 1, list.len() as u32);
            Layout::Grouped {
                lanes: lanes.into_boxed_slice(),
                starts: starts.into_boxed_slice(),
                peaks: peaks.into_boxed_slice(),
            }
        };
        Ok(Self {
            rows,
            values: scores.into(),
        })
    }

    fn bounds(&self, col: &mut [f64]) {
        match &self.rows {
            Layout::Sparse(rows) => {
                for (&row, &value) in rows.iter().zip(&self.values) {
                    let slot = &mut col[row as usize / GROUP];
                    *slot = slot.max(value);
                }
            }
            Layout::Grouped { starts, peaks, .. } => {
                for (group, &peak) in peaks.iter().enumerate() {
                    if starts[group] != starts[group + 1] {
                        col[group] = self.values[starts[group] as usize + peak as usize];
                    }
                }
            }
        }
    }

    fn gather(&self, batch: &[usize], col: &mut [f64]) {
        for (&group, block) in batch.iter().zip(col.chunks_mut(GROUP)) {
            match &self.rows {
                Layout::Sparse(rows) => {
                    let start = group * GROUP;
                    let pos = rows.partition_point(|&row| (row as usize) < start);
                    for (&row, &score) in rows[pos..].iter().zip(&self.values[pos..]) {
                        let lane = row as usize - start;
                        if lane >= GROUP {
                            break;
                        }
                        block[lane] = score;
                    }
                }
                Layout::Grouped { lanes, starts, .. } => {
                    let range = starts[group] as usize..starts[group + 1] as usize;
                    for (&lane, &score) in lanes[range.clone()].iter().zip(&self.values[range]) {
                        block[lane as usize] = score;
                    }
                }
            }
        }
    }

    fn payload_bytes(&self) -> usize {
        use std::mem::size_of_val;
        size_of_val(&*self.values)
            + match &self.rows {
                Layout::Sparse(rows) => size_of_val(&**rows),
                Layout::Grouped {
                    lanes,
                    starts,
                    peaks,
                } => lanes.len() + size_of_val(&**starts) + peaks.len(),
            }
    }
}

impl Bm25Index {
    /// Materialize Rul term scores once for repeated queries. Consumes the mutable index.
    pub fn freeze(self) -> Result<FrozenBm25, String> {
        let mut terms = HashMap::with_capacity(self.postings.len());
        let docs = [self.lengths.len() as f64; BLOCK];
        let total = [self.total as f64; BLOCK];
        let zero = [0.; BLOCK];
        // Share a Rul block across many rare terms. Each lane carries its
        // own document frequency, so boundaries need no padding between terms.
        let mut pending = self.postings.into_iter().peekable();
        while pending.peek().is_some() {
            let mut batch = Vec::new();
            let mut count = 0;
            while count < BLOCK {
                let Some(entry) = pending.next() else { break };
                count += entry.1.len();
                batch.push(entry);
            }
            let mut postings = batch
                .iter()
                .flat_map(|(_, list)| list.iter().map(|&(row, tf)| (row, tf, list.len())));
            let mut impacts = Vec::with_capacity(count);
            while impacts.len() < count {
                let mut tf = [0.; BLOCK];
                let mut dl = [0.; BLOCK];
                let mut df = [1.; BLOCK];
                let len = (count - impacts.len()).min(BLOCK);
                for (j, (row, freq, docs_with_term)) in postings.by_ref().take(len).enumerate() {
                    tf[j] = f64::from(freq);
                    dl[j] = self.lengths[row as usize].into();
                    df[j] = docs_with_term as f64;
                }
                let out = self
                    .program
                    .execute_column(&[&tf, &dl, &zero, &df, &docs, &total])?;
                if out.len() != BLOCK {
                    return Err("unexpected BM25 column length".into());
                }
                impacts.extend_from_slice(&out[..len]);
            }
            let mut scores = impacts.as_slice();
            for (term, list) in batch {
                let (current, rest) = scores.split_at(list.len());
                terms.insert(
                    term,
                    Impacts::build(&list, current, self.lengths.len().div_ceil(GROUP))?,
                );
                scores = rest;
            }
        }
        Ok(FrozenBm25 {
            terms,
            groups: self.lengths.len().div_ceil(GROUP),
            add: VerifiedHandle::assemble(&ADD.replace("__N__", &BLOCK.to_string()))?,
            add4: VerifiedHandle::assemble(&ADD4.replace("__N__", &BLOCK.to_string()))?,
            add8: VerifiedHandle::assemble(&ADD8.replace("__N__", &BLOCK.to_string()))?,
            add16: VerifiedHandle::assemble(&ADD16.replace("__N__", &BLOCK.to_string()))?,
        })
    }
}

#[cfg(test)]
thread_local! {
    static ADD_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl FrozenBm25 {
    /// Retained posting arrays only. Excludes vocabulary, map, programs and allocator overhead.
    pub fn posting_bytes(&self) -> usize {
        self.terms.values().map(Impacts::payload_bytes).sum()
    }

    // Keep the accumulator in the first arena. Greedily fuse up to 15, 7, or 3
    // additional columns per verified Rul invocation without changing left-fold order.
    fn accumulate(
        &self,
        lists: &[&Impacts],
        size: usize,
        mut fill: impl FnMut(&Impacts, &mut [f64]),
    ) -> Result<Vec<f64>, String> {
        debug_assert!(size.is_multiple_of(BLOCK));
        let mut sum = vec![0.; size];
        fill(lists[0], &mut sum);
        if lists.len() == 1 {
            return Ok(sum);
        }
        let max_batch = 15.min(lists.len() - 1);
        let mut scratch = vec![0.; size * max_batch];
        let mut rest = &lists[1..];
        while !rest.is_empty() {
            let (prog, take) = if rest.len() >= 15 {
                (&self.add16, 15)
            } else if rest.len() >= 7 {
                (&self.add8, 7)
            } else if rest.len() >= 3 {
                (&self.add4, 3)
            } else {
                (&self.add, 1)
            };
            let batch = &rest[..take];
            let active = &mut scratch[..size * take];
            active.fill(0.);
            for (list, col) in batch.iter().zip(active.chunks_mut(size)) {
                fill(list, col);
            }
            for (i, col) in sum.chunks_mut(BLOCK).enumerate() {
                let mut inputs: [&[f64]; 16] = [&[]; 16];
                inputs[0] = col;
                for (j, slot) in inputs[1..=take].iter_mut().enumerate() {
                    let start = j * size + i * BLOCK;
                    *slot = &active[start..start + BLOCK];
                }
                #[cfg(test)]
                ADD_CALLS.set(ADD_CALLS.get() + 1);
                let out = prog.execute_column(&inputs[..=take])?;
                if out.len() != BLOCK {
                    return Err("unexpected BM25 sum length".into());
                }
                col.copy_from_slice(&out);
            }
            rest = &rest[take..];
        }
        Ok(sum)
    }

    /// Exact block-max search. Upper bounds and scores use the same Rul addition
    /// in lexical order. A tied bound may still improve the row-ID tie break.
    pub fn search(&self, query: &str, k: usize) -> Result<Vec<(u32, f64)>, String> {
        if k == 0 {
            return Ok(vec![]);
        }
        let lists: Vec<_> = words(query)
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|term| self.terms.get(term.as_str()))
            .collect();
        if lists.is_empty() {
            return Ok(vec![]);
        }
        let size = self.groups.next_multiple_of(BLOCK);
        let mut candidates = Vec::with_capacity(self.groups);
        // For a one-batch corpus every row is visited anyway.
        if self.groups > BLOCK / GROUP {
            let bounds = self.accumulate(&lists, size, Impacts::bounds)?;
            // Positive finite f64 values have the same order as their bit
            // patterns. Prefer smaller group IDs for equal upper bounds.
            for (id, &bound) in bounds[..self.groups].iter().enumerate() {
                if bound > 0. {
                    candidates.push((bound.to_bits(), Reverse(id)));
                }
            }
        } else {
            candidates.extend((0..self.groups).map(|id| (f64::INFINITY.to_bits(), Reverse(id))));
        }
        let mut hits: Vec<(u32, f64)> = Vec::new();
        let cmp = |a: &(u32, f64), b: &(u32, f64)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
        let mut threshold = 0.;
        // Score up to eight promising groups per verified Rul invocation.
        // Linear heap construction. Only order the groups actually scored.
        let mut frontier = BinaryHeap::from(candidates);
        let mut ids = [0usize; BLOCK / GROUP];
        loop {
            let mut len = 0;
            for id in &mut ids {
                let Some((bits, Reverse(group))) = frontier.pop() else {
                    break;
                };
                if f64::from_bits(bits) < threshold {
                    break;
                }
                *id = group;
                len += 1;
            }
            if len == 0 {
                break;
            }
            let batch = &ids[..len];
            let scores = self.accumulate(&lists, BLOCK, |list, col| list.gather(batch, col))?;
            for (&group, lanes) in batch.iter().zip(scores.chunks(GROUP)) {
                for (lane, &score) in lanes.iter().enumerate() {
                    if score > 0. && score >= threshold {
                        hits.push(((group * GROUP + lane) as u32, score));
                    }
                }
            }
            // Amortize selection even when k covers most of the corpus.
            if hits.len() >= k && (threshold == 0. || hits.len() >= k.saturating_mul(2)) {
                let (_, kth, _) = hits.select_nth_unstable_by(k - 1, cmp);
                threshold = kth.1;
                hits.truncate(k);
            }
        }
        hits.sort_unstable_by(cmp);
        hits.truncate(k);
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn score() {
        let mut index = Bm25Index::new().unwrap();
        index.push("", "alpha beta").unwrap();
        let r = index.search("alpha", 1).unwrap();
        assert!((r[0].1 - (2f64 / 1.5).ln()).abs() < 1e-12, "{r:?}");
    }

    #[test]
    fn empty_unknown_duplicate_and_ties() {
        let mut index = Bm25Index::new().unwrap();
        assert!(index.search("abc", 1).unwrap().is_empty());
        index.push("", "a !").unwrap();
        assert!(index.search("a", 1).unwrap().is_empty());
        for _ in 0..4 {
            index.push("Path_Name.rs", "beta").unwrap();
        }
        assert!(index.search("missing", 99).unwrap().is_empty());
        assert!(index.search("beta", 0).unwrap().is_empty());
        let hits = index.search("PATH", 2).unwrap();
        assert_eq!(hits, index.search("path path x", 2).unwrap());
        assert_eq!(hits.iter().map(|h| h.0).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(index.search("name", usize::MAX).unwrap().len(), 4);
    }

    #[test]
    fn differential_multi_term_and_tail_blocks() {
        let mut index = Bm25Index::new().unwrap();
        // Independent counts from the fixture, without consulting host postings.
        let n = BLOCK * 2 + 3;
        let mut docs = vec![];
        for i in 0..n {
            let counts = [1 + i % 5, usize::from(i % 3 == 0), usize::from(i == n - 1)];
            let text =
                "foo ".repeat(counts[0]) + &"bar ".repeat(counts[1]) + &"rare ".repeat(counts[2]);
            assert_eq!(index.push("", &text).unwrap(), i as u32);
            docs.push(counts);
        }
        let avg = docs.iter().flatten().sum::<usize>() as f64 / n as f64;
        let mut expected = vec![0.; n];
        for term in [1, 0, 2] {
            let df = docs.iter().filter(|counts| counts[term] > 0).count() as f64;
            let idf = (1. + (n as f64 - df + 0.5) / (df + 0.5)).ln();
            for (id, counts) in docs.iter().enumerate() {
                let tf = counts[term] as f64;
                let dl = counts.iter().sum::<usize>() as f64;
                expected[id] += idf * (tf * 2.2) / (tf + 1.2 * (0.25 + 0.75 * dl / avg));
            }
        }
        let hits = index.search("foo rare bar foo", n).unwrap();
        assert_eq!(hits.len(), n);
        for &(id, score) in &hits {
            assert!(
                (expected[id as usize] - score).abs() < 1e-10,
                "{id} {score}"
            );
        }
        assert_eq!(hits[0].0, n as u32 - 1);
        assert_eq!(index.search("bar foo rare", 10).unwrap(), hits[..10]);
    }

    #[test]
    fn frozen_equivalence_with_mixed_terms_and_ties() {
        let mut empty = Bm25Index::new().unwrap();
        empty.push("", "").unwrap();
        assert!(empty
            .freeze()
            .unwrap()
            .search("unused", 1)
            .unwrap()
            .is_empty());
        let mut index = Bm25Index::new().unwrap();
        for i in 0..(BLOCK * 3 + 17) {
            let mut doc = format!("common unique{i} ");
            if i % 5 == 0 {
                doc.push_str("apple apple ");
            }
            if i % 11 == 0 {
                doc.push_str("pear ");
            }
            if i % 257 == 0 {
                doc.push_str("grape ");
            }
            if i == BLOCK * 3 + 16 {
                doc.push_str("final final final ");
            }
            index.push("path.rs", &doc).unwrap();
        }
        let queries = [
            "",
            "missing",
            "common",
            "unique2000 unique10",
            "FINAL pear",
            "apple grape pear",
            "path Apple apple common",
            "rs missing grape common pear apple",
        ];
        let expected: Vec<_> = queries
            .iter()
            .map(|q| index.search(q, usize::MAX).unwrap())
            .collect();
        let frozen = index.freeze().unwrap();
        for (q, all) in queries.into_iter().zip(expected) {
            for k in [0, 1, 9, GROUP - 1, GROUP, GROUP + 1, BLOCK, usize::MAX] {
                assert_eq!(
                    frozen.search(q, k).unwrap(),
                    all[..k.min(all.len())],
                    "{q} k={k}"
                );
            }
        }
    }

    #[test]
    fn ordered_additions_match_mutable_across_arities() {
        let mut index = Bm25Index::new().unwrap();
        let terms: Vec<_> = (0..16).map(|i| format!("term{i:02}")).collect();
        for row in 0..BLOCK + 17 {
            let mut text = String::new();
            for (i, term) in terms.iter().enumerate() {
                for _ in 0..(row + i) % (i + 2) {
                    text.push_str(term);
                    text.push(' ');
                }
            }
            index.push("", &text).unwrap();
        }
        let cases: Vec<_> = (1..=16)
            .map(|n| {
                let q = terms[..n].join(" ");
                let hits = index.search(&q, usize::MAX).unwrap();
                (q, hits)
            })
            .collect();
        let frozen = index.freeze().unwrap();
        for (q, hits) in cases {
            assert_eq!(frozen.search(&q, usize::MAX).unwrap(), hits);
            assert_eq!(frozen.search(&q, 10).unwrap(), hits[..10]);
        }
    }

    #[test]
    fn frozen_small_index_handles_gaps() {
        let mut index = Bm25Index::new().unwrap();
        for row in 0..GROUP + 1 {
            index
                .push("", if row == GROUP { "beta alpha" } else { "beta" })
                .unwrap();
        }
        let expected = index.search("alpha beta", 10).unwrap();
        assert_eq!(
            index.freeze().unwrap().search("alpha beta", 10).unwrap(),
            expected
        );
    }

    #[test]
    fn bound_tie_keeps_smaller_row_and_crosses_sum_blocks() {
        let mut index = Bm25Index::new().unwrap();
        // Eight groups have loose bounds from distinct winners. The first
        // batch sets the threshold equal to row zero's score. Row zero
        // must still win even though it is visited in the second batch.
        for i in 0..BLOCK * GROUP + 2 {
            index
                .push(
                    "",
                    match i {
                        0 => "foo",
                        n if n >= (BLOCK - 7) * GROUP && n % GROUP == 0 => "foo",
                        n if n >= (BLOCK - 7) * GROUP && n % GROUP == 1 => "bar",
                        n if n == GROUP => "bar",
                        _ => "other",
                    },
                )
                .unwrap();
        }
        let reference = index.search("foo bar", 1).unwrap();
        assert_eq!(reference[0].0, 0);
        assert_eq!(
            index.freeze().unwrap().search("foo bar", 1).unwrap(),
            reference
        );
    }

    #[test]
    fn gate_posting_bytes_and_verified_work() {
        // Top ten occur in the first group. The other groups must be pruned.
        let mut index = Bm25Index::new().unwrap();
        let n = 16 * BLOCK;
        for i in 0..n {
            index
                .push(
                    "",
                    if i < 10 {
                        "alpha beta gamma delta"
                    } else {
                        "alpha beta gamma delta pad pad pad pad"
                    },
                )
                .unwrap();
        }
        let query = "alpha beta gamma delta";
        let expected = index.search(query, 10).unwrap();
        let frozen = index.freeze().unwrap();
        // At most ten retained bytes per dense posting including group metadata.
        assert!(frozen.posting_bytes() <= 10 * (5 * n - 10));
        ADD_CALLS.set(0);
        assert_eq!(frozen.search(query, 10).unwrap(), expected);
        // One four-input Rul call for bounds, one for the winning batch.
        assert_eq!(ADD_CALLS.get(), 2);
        ADD_CALLS.set(0);
        assert!(frozen.search("absent", 10).unwrap().is_empty());
        assert_eq!(ADD_CALLS.get(), 0);
    }

    #[test]
    fn gate_fused_add8_and_add16_single_call_exact_parity() {
        let mut index = Bm25Index::new().unwrap();
        let terms: Vec<_> = (0..16).map(|i| format!("tok{i:02}")).collect();
        let all_terms = terms.join(" ");
        let padded = format!("{all_terms} pad pad pad pad");
        for i in 0..(16 * BLOCK) {
            index
                .push("", if i < 10 { &all_terms } else { &padded })
                .unwrap();
        }
        let q8 = terms[..8].join(" ");
        let q16 = terms.join(" ");
        let exp8 = index.search(&q8, 10).unwrap();
        let exp16 = index.search(&q16, 10).unwrap();
        let frozen = index.freeze().unwrap();

        ADD_CALLS.set(0);
        let got8 = frozen.search(&q8, 10).unwrap();
        assert_eq!(got8, exp8);
        assert_eq!(ADD_CALLS.get(), 2, "8 terms: 1 add8 bounds + 1 add8 batch");

        ADD_CALLS.set(0);
        let got16 = frozen.search(&q16, 10).unwrap();
        assert_eq!(got16, exp16);
        assert_eq!(
            ADD_CALLS.get(),
            2,
            "16 terms: 1 add16 bounds + 1 add16 batch"
        );
    }

    #[test]
    fn gate_sparse_dense_boundary_and_empty_groups() {
        let groups = 12;
        for count in [1, 2 * groups, 2 * groups + 1, GROUP, GROUP + 1] {
            // Empty first, middle and trailing groups, peak at lane 127.
            let rows: Vec<_> = (0..count)
                .map(|i| ((i + GROUP + if i >= GROUP { GROUP } else { 0 }) as u32, 1))
                .collect();
            let scores: Vec<_> = (1..=count).map(|i| i as f64).collect();
            let impacts = Impacts::build(&rows, &scores, groups).unwrap();
            assert!(impacts.payload_bytes() <= 12 * count);
            let mut bounds = vec![0.; groups];
            impacts.bounds(&mut bounds);
            let mut actual = vec![0.; groups * GROUP];
            impacts.gather(&(0..groups).collect::<Vec<_>>(), &mut actual);
            let mut expected = vec![0.; actual.len()];
            for ((row, _), score) in rows.into_iter().zip(scores) {
                expected[row as usize] = score;
            }
            assert_eq!(actual, expected);
            for (bound, block) in bounds.iter().zip(expected.chunks(GROUP)) {
                assert_eq!(*bound, block.iter().copied().fold(0., f64::max));
            }
        }
    }
}

struct AddPrograms {
    add: VerifiedHandle,
    add4: VerifiedHandle,
    add8: VerifiedHandle,
    add16: VerifiedHandle,
}

impl AddPrograms {
    fn assemble() -> Result<Self, String> {
        let n = BLOCK.to_string();
        Ok(Self {
            add: VerifiedHandle::assemble(&ADD.replace("__N__", &n))?,
            add4: VerifiedHandle::assemble(&ADD4.replace("__N__", &n))?,
            add8: VerifiedHandle::assemble(&ADD8.replace("__N__", &n))?,
            add16: VerifiedHandle::assemble(&ADD16.replace("__N__", &n))?,
        })
    }

    fn accumulate(
        &self,
        lists: &[&Impacts],
        size: usize,
        mut fill: impl FnMut(&Impacts, &mut [f64]),
    ) -> Result<Vec<f64>, String> {
        debug_assert!(size.is_multiple_of(BLOCK));
        let mut sum = vec![0.; size];
        fill(lists[0], &mut sum);
        if lists.len() == 1 {
            return Ok(sum);
        }
        let max_batch = 15.min(lists.len() - 1);
        let mut scratch = vec![0.; size * max_batch];
        let mut rest = &lists[1..];
        while !rest.is_empty() {
            let (prog, take) = if rest.len() >= 15 {
                (&self.add16, 15)
            } else if rest.len() >= 7 {
                (&self.add8, 7)
            } else if rest.len() >= 3 {
                (&self.add4, 3)
            } else {
                (&self.add, 1)
            };
            let batch = &rest[..take];
            let active = &mut scratch[..size * take];
            active.fill(0.);
            for (list, col) in batch.iter().zip(active.chunks_mut(size)) {
                fill(list, col);
            }
            for (i, col) in sum.chunks_mut(BLOCK).enumerate() {
                let mut inputs: [&[f64]; 16] = [&[]; 16];
                inputs[0] = col;
                for (j, slot) in inputs[1..=take].iter_mut().enumerate() {
                    let start = j * size + i * BLOCK;
                    *slot = &active[start..start + BLOCK];
                }
                let out = prog.execute_column(&inputs[..=take])?;
                if out.len() != BLOCK {
                    return Err("unexpected BM25 sum length".into());
                }
                col.copy_from_slice(&out);
            }
            rest = &rest[take..];
        }
        Ok(sum)
    }
}

type ScoredTerms = Vec<(String, Arc<Impacts>)>;

fn score_posting_batches(
    program: &VerifiedHandle,
    lengths: &[u32],
    groups: usize,
    entries: Vec<(String, Vec<(u32, u32)>)>,
    live_docs: usize,
    total_len: u64,
) -> Result<(ScoredTerms, usize), String> {
    let mut built = Vec::with_capacity(entries.len());
    let mut refreshed_postings = 0usize;
    let docs = [live_docs as f64; BLOCK];
    let total = [total_len as f64; BLOCK];
    let zero = [0.; BLOCK];
    let mut pending = entries.into_iter().peekable();
    while pending.peek().is_some() {
        let mut batch = Vec::new();
        let mut count = 0usize;
        while count < BLOCK {
            let Some(entry) = pending.next() else { break };
            count += entry.1.len();
            batch.push(entry);
        }
        refreshed_postings += count;
        let mut postings = batch
            .iter()
            .flat_map(|(_, list)| list.iter().map(|&(row, tf)| (row, tf, list.len())));
        let mut impacts = Vec::with_capacity(count);
        while impacts.len() < count {
            let mut tf = [0.; BLOCK];
            let mut dl = [0.; BLOCK];
            let mut df = [1.; BLOCK];
            let len = (count - impacts.len()).min(BLOCK);
            for (j, (row, freq, docs_with_term)) in postings.by_ref().take(len).enumerate() {
                tf[j] = f64::from(freq);
                dl[j] = lengths[row as usize].into();
                df[j] = docs_with_term as f64;
            }
            let out = program.execute_column(&[&tf, &dl, &zero, &df, &docs, &total])?;
            if out.len() != BLOCK {
                return Err("unexpected BM25 column length".into());
            }
            impacts.extend_from_slice(&out[..len]);
        }
        let mut scores = impacts.as_slice();
        for (term, list) in batch {
            let (current, rest) = scores.split_at(list.len());
            built.push((term, Arc::new(Impacts::build(&list, current, groups)?)));
            scores = rest;
        }
    }
    Ok((built, refreshed_postings))
}

fn search_terms<I>(
    terms: &HashMap<String, I>,
    groups: usize,
    query: &str,
    k: usize,
    accumulate: impl FnOnce(&[&Impacts], usize, fn(&Impacts, &mut [f64])) -> Result<Vec<f64>, String>,
    accumulate_batch: impl Fn(&[&Impacts], usize, &[usize]) -> Result<Vec<f64>, String>,
) -> Result<Vec<(u32, f64)>, String>
where
    I: std::ops::Deref<Target = Impacts>,
{
    if k == 0 || groups == 0 {
        return Ok(vec![]);
    }
    let lists: Vec<&Impacts> = words(query)
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|term| terms.get(term.as_str()).map(|imp| imp.deref()))
        .collect();
    if lists.is_empty() {
        return Ok(vec![]);
    }
    let size = groups.next_multiple_of(BLOCK);
    let mut candidates = Vec::with_capacity(groups);
    if groups > BLOCK / GROUP {
        let bounds = accumulate(&lists, size, Impacts::bounds)?;
        for (id, &bound) in bounds[..groups].iter().enumerate() {
            if bound > 0. {
                candidates.push((bound.to_bits(), Reverse(id)));
            }
        }
    } else {
        candidates.extend((0..groups).map(|id| (f64::INFINITY.to_bits(), Reverse(id))));
    }
    let mut hits: Vec<(u32, f64)> = Vec::new();
    let cmp = |a: &(u32, f64), b: &(u32, f64)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
    let mut threshold = 0.;
    let mut frontier = BinaryHeap::from(candidates);
    let mut ids = [0usize; BLOCK / GROUP];
    loop {
        let mut len = 0;
        for id in &mut ids {
            let Some((bits, Reverse(group))) = frontier.pop() else {
                break;
            };
            if f64::from_bits(bits) < threshold {
                break;
            }
            *id = group;
            len += 1;
        }
        if len == 0 {
            break;
        }
        let batch = &ids[..len];
        let scores = accumulate_batch(&lists, BLOCK, batch)?;
        for (&group, lanes) in batch.iter().zip(scores.chunks(GROUP)) {
            for (lane, &score) in lanes.iter().enumerate() {
                if score > 0. && score >= threshold {
                    hits.push(((group * GROUP + lane) as u32, score));
                }
            }
        }
        if hits.len() >= k && (threshold == 0. || hits.len() >= k.saturating_mul(2)) {
            let (_, kth, _) = hits.select_nth_unstable_by(k - 1, cmp);
            threshold = kth.1;
            hits.truncate(k);
        }
    }
    hits.sort_unstable_by(cmp);
    hits.truncate(k);
    Ok(hits)
}

/// Telemetry returned by [`IncrementalBm25::freeze_snapshot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefreshStats {
    pub generation: u64,
    pub live_docs: usize,
    pub total_tokens: u64,
    pub stats_shifted: bool,
    pub refreshed_terms: usize,
    pub refreshed_postings: usize,
    pub reused_terms: usize,
}

/// Immutable, generation-tagged BM25 snapshot. Readers holding an older
/// `Arc<Bm25Snapshot>` stay completely isolated from subsequent mutations.
pub struct Bm25Snapshot {
    generation: u64,
    live_docs: usize,
    total_len: u64,
    groups: usize,
    terms: HashMap<String, Arc<Impacts>>,
    adds: Arc<AddPrograms>,
}

impl Bm25Snapshot {
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn live_docs(&self) -> usize {
        self.live_docs
    }
    pub fn total_tokens(&self) -> u64 {
        self.total_len
    }
    pub fn posting_bytes(&self) -> usize {
        self.terms.values().map(|t| t.payload_bytes()).sum()
    }
    /// Exact block-max search over this snapshot's corpus statistics.
    pub fn search(&self, query: &str, k: usize) -> Result<Vec<(u32, f64)>, String> {
        if self.live_docs == 0 || self.total_len == 0 {
            return Ok(vec![]);
        }
        search_terms(
            &self.terms,
            self.groups,
            query,
            k,
            |lists, size, fill| self.adds.accumulate(lists, size, fill),
            |lists, size, batch| self.adds.accumulate(lists, size, |l, c| l.gather(batch, c)),
        )
    }
}

struct DocEntry {
    terms: Vec<(String, u32)>,
    len: u32,
}

/// Mutable BM25 index supporting generation-aware incremental snapshot freezes
/// (`push`, `remove`, `replace`). Guarantees exact corpus statistics (`N`, `avgdl`)
/// matching a full [`Bm25Index::freeze`] rebuild: when `(live_docs, total_len)` are
/// unchanged, only dirty terms are re-scored via Rul and untouched terms share
/// `Arc<Impacts>` zero-copy; when corpus statistics shift, all live posting lists are
/// re-scored from retained postings without re-tokenizing untouched documents.
pub struct IncrementalBm25 {
    docs: Vec<Option<DocEntry>>,
    lengths: Vec<u32>,
    postings: HashMap<String, Vec<(u32, u32)>>,
    live_docs: usize,
    total_len: u64,
    generation: u64,
    dirty_terms: BTreeSet<String>,
    prev_stats: Option<(usize, u64)>,
    prev_terms: HashMap<String, Arc<Impacts>>,
    prev_groups: usize,
    program: VerifiedHandle,
    adds: Arc<AddPrograms>,
}

fn tokenize_counts(path: &str, source: &str) -> Result<DocEntry, String> {
    let mut tokens = words(path);
    tokens.extend(words(source));
    let len = u32::try_from(tokens.len()).map_err(|_| "document too large")?;
    let mut counts: HashMap<String, u32> = HashMap::new();
    for w in tokens {
        *counts.entry(w).or_insert(0) += 1;
    }
    let mut terms: Vec<(String, u32)> = counts.into_iter().collect();
    terms.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(DocEntry { terms, len })
}

impl IncrementalBm25 {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            docs: Vec::new(),
            lengths: Vec::new(),
            postings: HashMap::new(),
            live_docs: 0,
            total_len: 0,
            generation: 0,
            dirty_terms: BTreeSet::new(),
            prev_stats: None,
            prev_terms: HashMap::new(),
            prev_groups: 0,
            program: VerifiedHandle::assemble(&PROGRAM.replace("__N__", &BLOCK.to_string()))?,
            adds: Arc::new(AddPrograms::assemble()?),
        })
    }

    pub fn live_docs(&self) -> usize {
        self.live_docs
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_len
    }

    pub fn push(&mut self, path: &str, source: &str) -> Result<u32, String> {
        let id = u32::try_from(self.docs.len()).map_err(|_| "too many documents")?;
        let entry = tokenize_counts(path, source)?;
        self.lengths.push(entry.len);
        self.attach_postings(id, &entry);
        self.total_len += u64::from(entry.len);
        self.live_docs += 1;
        self.docs.push(Some(entry));
        Ok(id)
    }

    pub fn remove(&mut self, doc_id: u32) -> bool {
        let Some(slot) = self.docs.get_mut(doc_id as usize) else {
            return false;
        };
        let Some(old) = slot.take() else {
            return false;
        };
        self.lengths[doc_id as usize] = 0;
        self.live_docs -= 1;
        self.total_len -= u64::from(old.len);
        self.detach_postings(doc_id, &old);
        true
    }

    /// Replace an existing document slot (live or tombstoned) in-place, preserving `doc_id`.
    /// Returns `Ok(false)` if `doc_id` was never allocated via `push`.
    pub fn replace(&mut self, doc_id: u32, path: &str, source: &str) -> Result<bool, String> {
        let idx = doc_id as usize;
        if idx >= self.docs.len() {
            return Ok(false);
        }
        let entry = tokenize_counts(path, source)?;
        if let Some(old) = self.docs[idx].take() {
            self.live_docs -= 1;
            self.total_len -= u64::from(old.len);
            self.detach_postings(doc_id, &old);
        }
        self.lengths[idx] = entry.len;
        self.attach_postings(doc_id, &entry);
        self.total_len += u64::from(entry.len);
        self.live_docs += 1;
        self.docs[idx] = Some(entry);
        Ok(true)
    }

    fn attach_postings(&mut self, doc_id: u32, entry: &DocEntry) {
        for (term, tf) in &entry.terms {
            let list = self.postings.entry(term.clone()).or_default();
            match list.binary_search_by_key(&doc_id, |&(d, _)| d) {
                Ok(pos) => list[pos].1 = *tf,
                Err(pos) => list.insert(pos, (doc_id, *tf)),
            }
            self.dirty_terms.insert(term.clone());
        }
    }

    fn detach_postings(&mut self, doc_id: u32, old: &DocEntry) {
        for (term, _) in &old.terms {
            if let Some(list) = self.postings.get_mut(term.as_str()) {
                if let Ok(pos) = list.binary_search_by_key(&doc_id, |&(d, _)| d) {
                    list.remove(pos);
                }
                if list.is_empty() {
                    self.postings.remove(term.as_str());
                }
            }
            self.dirty_terms.insert(term.clone());
        }
    }

    /// Build the next immutable generation snapshot with exact corpus statistics.
    pub fn freeze_snapshot(&mut self) -> Result<(Arc<Bm25Snapshot>, RefreshStats), String> {
        self.generation += 1;
        let groups = self.docs.len().div_ceil(GROUP);
        let cur_stats = (self.live_docs, self.total_len);
        if self.live_docs == 0 || self.total_len == 0 {
            self.dirty_terms.clear();
            self.prev_stats = Some(cur_stats);
            self.prev_terms.clear();
            self.prev_groups = groups;
            let snap = Arc::new(Bm25Snapshot {
                generation: self.generation,
                live_docs: self.live_docs,
                total_len: self.total_len,
                groups,
                terms: HashMap::new(),
                adds: Arc::clone(&self.adds),
            });
            return Ok((
                snap,
                RefreshStats {
                    generation: self.generation,
                    live_docs: self.live_docs,
                    total_tokens: self.total_len,
                    stats_shifted: true,
                    refreshed_terms: 0,
                    refreshed_postings: 0,
                    reused_terms: 0,
                },
            ));
        }

        let stats_shifted = self.prev_stats != Some(cur_stats) || self.prev_groups != groups;
        let mut next_terms = HashMap::with_capacity(self.postings.len());
        let mut to_refresh: Vec<(String, Vec<(u32, u32)>)> = Vec::new();
        let mut reused_terms = 0usize;

        if stats_shifted {
            for (term, list) in &self.postings {
                to_refresh.push((term.clone(), list.clone()));
            }
        } else {
            for (term, list) in &self.postings {
                if self.dirty_terms.contains(term.as_str()) {
                    to_refresh.push((term.clone(), list.clone()));
                } else if let Some(prev) = self.prev_terms.get(term.as_str()) {
                    next_terms.insert(term.clone(), Arc::clone(prev));
                    reused_terms += 1;
                } else {
                    to_refresh.push((term.clone(), list.clone()));
                }
            }
        }
        let refreshed_terms = to_refresh.len();
        let (built, refreshed_postings) = score_posting_batches(
            &self.program,
            &self.lengths,
            groups,
            to_refresh,
            self.live_docs,
            self.total_len,
        )?;
        for (term, imp) in built {
            next_terms.insert(term, imp);
        }
        self.dirty_terms.clear();
        self.prev_stats = Some(cur_stats);
        self.prev_groups = groups;
        self.prev_terms = next_terms.clone();

        let snap = Arc::new(Bm25Snapshot {
            generation: self.generation,
            live_docs: self.live_docs,
            total_len: self.total_len,
            groups,
            terms: next_terms,
            adds: Arc::clone(&self.adds),
        });
        Ok((
            snap,
            RefreshStats {
                generation: self.generation,
                live_docs: self.live_docs,
                total_tokens: self.total_len,
                stats_shifted,
                refreshed_terms,
                refreshed_postings,
                reused_terms,
            },
        ))
    }
}

#[cfg(test)]
mod incremental_tests {
    use super::*;

    fn oracle_from_docs(docs: &[(String, String)]) -> FrozenBm25 {
        let mut idx = Bm25Index::new().unwrap();
        for (path, src) in docs {
            idx.push(path, src).unwrap();
        }
        idx.freeze().unwrap()
    }

    fn oracle_matching_ids(docs: &[Option<(String, String)>]) -> FrozenBm25 {
        let mut idx = Bm25Index::new().unwrap();
        for item in docs.iter().flatten() {
            idx.push(&item.0, &item.1).unwrap();
        }
        idx.freeze().unwrap()
    }

    fn map_oracle_hits(
        docs: &[Option<(String, String)>],
        hits: Vec<(u32, f64)>,
    ) -> Vec<(u32, u64)> {
        let live_ids: Vec<u32> = docs
            .iter()
            .enumerate()
            .filter_map(|(i, d)| d.as_ref().map(|_| i as u32))
            .collect();
        hits.into_iter()
            .map(|(live_pos, score)| (live_ids[live_pos as usize], score.to_bits()))
            .collect()
    }

    #[test]
    fn incremental_stale_reader_snapshot_isolation() {
        let mut inc = IncrementalBm25::new().unwrap();
        let d0 = inc.push("a.rs", "alpha shared common").unwrap();
        let d1 = inc.push("b.rs", "beta shared common").unwrap();
        let d2 = inc.push("c.rs", "gamma common").unwrap();
        let (snap1, s1) = inc.freeze_snapshot().unwrap();
        assert_eq!(s1.generation, 1);
        let snap1_expected = oracle_from_docs(&[
            ("a.rs".into(), "alpha shared common".into()),
            ("b.rs".into(), "beta shared common".into()),
            ("c.rs".into(), "gamma common".into()),
        ])
        .search("shared common", 10)
        .unwrap();
        let snap1_bits: Vec<_> = snap1_expected
            .iter()
            .map(|&(id, sc)| (id, sc.to_bits()))
            .collect();
        assert_eq!(
            snap1
                .search("shared common", 10)
                .unwrap()
                .into_iter()
                .map(|(id, sc)| (id, sc.to_bits()))
                .collect::<Vec<_>>(),
            snap1_bits
        );

        assert!(inc.remove(d1));
        assert!(inc
            .replace(d0, "a.rs", "alpha omega omega omega common")
            .unwrap());
        let d3 = inc.push("d.rs", "delta shared common").unwrap();
        let (snap2, s2) = inc.freeze_snapshot().unwrap();
        assert_eq!(s2.generation, 2);
        assert!(s2.stats_shifted);
        assert_eq!(s2.live_docs, 3);
        assert_eq!(d2, 2);
        assert_eq!(d3, 3);

        // Stale reader on snap1 must remain completely untouched bit-for-bit.
        assert_eq!(
            snap1
                .search("shared common", 10)
                .unwrap()
                .into_iter()
                .map(|(id, sc)| (id, sc.to_bits()))
                .collect::<Vec<_>>(),
            snap1_bits
        );

        let cur_docs = vec![
            Some(("a.rs".into(), "alpha omega omega omega common".into())),
            None,
            Some(("c.rs".into(), "gamma common".into())),
            Some(("d.rs".into(), "delta shared common".into())),
        ];
        let exp2 = map_oracle_hits(
            &cur_docs,
            oracle_matching_ids(&cur_docs)
                .search("shared common omega", 10)
                .unwrap(),
        );
        let got2: Vec<_> = snap2
            .search("shared common omega", 10)
            .unwrap()
            .into_iter()
            .map(|(id, sc)| (id, sc.to_bits()))
            .collect();
        assert_eq!(got2, exp2);
    }

    #[test]
    fn incremental_remove_readd_and_empty_corpus() {
        let mut inc = IncrementalBm25::new().unwrap();
        let (empty0, st0) = inc.freeze_snapshot().unwrap();
        assert_eq!(st0.live_docs, 0);
        assert!(empty0.search("anything", 10).unwrap().is_empty());

        let d0 = inc.push("x.rs", "alpha beta").unwrap();
        let d1 = inc.push("y.rs", "beta gamma").unwrap();
        let (_s1, _) = inc.freeze_snapshot().unwrap();

        assert!(!inc.remove(99));
        assert!(inc.remove(d0));
        assert!(!inc.remove(d0));
        assert!(inc.remove(d1));

        let (empty1, st1) = inc.freeze_snapshot().unwrap();
        assert_eq!(st1.live_docs, 0);
        assert_eq!(st1.total_tokens, 0);
        assert!(empty1.search("alpha beta gamma", 10).unwrap().is_empty());

        assert!(!inc.replace(99, "z.rs", "zzz").unwrap());
        assert!(inc.replace(d0, "x.rs", "zeta alpha").unwrap());
        let (s2, _) = inc.freeze_snapshot().unwrap();
        assert!(s2.search("gamma", 10).unwrap().is_empty());
        assert!(s2.search("beta", 10).unwrap().is_empty());
        assert_eq!(s2.search("zeta", 10).unwrap()[0].0, d0);
    }

    #[test]
    fn incremental_equal_stats_edit_reuses_untouched_terms() {
        let mut inc = IncrementalBm25::new().unwrap();
        for i in 0..20 {
            inc.push("", &format!("shared uniq{i:02} keep{i:02}"))
                .unwrap();
        }
        let (snap1, _) = inc.freeze_snapshot().unwrap();
        assert!(inc.replace(5, "", "shared uniq05 swapped05").unwrap());
        let (snap2, st2) = inc.freeze_snapshot().unwrap();
        assert!(!st2.stats_shifted, "equal-length swap keeps (N, total_len)");
        assert_eq!(
            st2.refreshed_terms, 3,
            "shared, uniq05, swapped05 (keep05 removed from postings)"
        );
        assert!(st2.reused_terms >= 38);
        assert_eq!(snap1.search("keep05", 5).unwrap().len(), 1);
        assert!(snap2.search("keep05", 5).unwrap().is_empty());
        assert_eq!(snap2.search("swapped05", 5).unwrap()[0].0, 5);
        assert!(Arc::ptr_eq(
            snap1.terms.get("uniq00").unwrap(),
            snap2.terms.get("uniq00").unwrap()
        ));
    }

    #[test]
    fn incremental_randomized_churn_200_ops_bit_exact_oracle() {
        let vocab = [
            "alpha", "beta", "gamma", "delta", "eps", "zeta", "eta", "theta", "shared", "rare",
        ];
        let mut state = 0x5EED_CAFE_1234_5678u64;
        let mut next = || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let gen_doc = |rng: &mut dyn FnMut() -> u64| {
            let n = (rng() % 8) as usize;
            (0..n)
                .map(|_| vocab[(rng() as usize) % vocab.len()])
                .collect::<Vec<_>>()
                .join(" ")
        };

        let mut inc = IncrementalBm25::new().unwrap();
        let mut model: Vec<Option<(String, String)>> = Vec::new();
        for step in 0..200 {
            let op = next() % 4;
            if model.is_empty() || op == 0 {
                let src = gen_doc(&mut next);
                let path = format!("f{}.rs", model.len());
                let id = inc.push(&path, &src).unwrap();
                assert_eq!(id as usize, model.len());
                model.push(Some((path, src)));
            } else if op == 1 {
                let id = (next() as usize) % model.len();
                let removed = inc.remove(id as u32);
                assert_eq!(removed, model[id].is_some());
                model[id] = None;
            } else {
                let id = (next() as usize) % model.len();
                let src = gen_doc(&mut next);
                let path = format!("f{id}.rs");
                assert!(inc.replace(id as u32, &path, &src).unwrap());
                model[id] = Some((path, src));
            }
            if step % 10 == 9 {
                let (snap, _) = inc.freeze_snapshot().unwrap();
                let oracle = oracle_matching_ids(&model);
                for q in ["shared alpha", "beta gamma rare", "eps zeta eta theta"] {
                    let got: Vec<_> = snap
                        .search(q, 10)
                        .unwrap()
                        .into_iter()
                        .map(|(id, sc)| (id, sc.to_bits()))
                        .collect();
                    let exp = map_oracle_hits(&model, oracle.search(q, 10).unwrap());
                    assert_eq!(got, exp, "mismatch at step={step} query={q:?}");
                }
            }
        }
    }
}
