//! In-memory lexical retrieval over code documents. The host builds postings,
//! gathers/scatters lanes and selects top-k. All score arithmetic lives in Rul.
use rulite_rul::VerifiedHandle;
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap};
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
