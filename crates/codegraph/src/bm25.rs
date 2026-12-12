//! In-memory lexical retrieval over code documents. The host builds postings,
//! gathers/scatters lanes and selects top-k. All score arithmetic lives in Rul.
use rulite_rul::{assemble_rul, run_assembled_column, RulProgram};
use std::collections::{BTreeSet, HashMap};
const BLOCK: usize = 1024;
const PROGRAM: &str = include_str!("../rul/bm25.rl");

/// Row IDs follow insertion order. Insert in path order for path-based ties.
pub struct Bm25Index {
    postings: HashMap<String, Vec<(u32, u32)>>,
    lengths: Vec<u32>,
    total: u64,
    program: RulProgram,
}

fn words(s: &str) -> impl Iterator<Item = &str> + Clone {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.len() >= 2)
}

impl Bm25Index {
    /// Assemble once. No fallback to host scoring on verifier or engine errors.
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            postings: HashMap::new(),
            lengths: Vec::new(),
            total: 0,
            program: assemble_rul(&PROGRAM.replace("__N__", &BLOCK.to_string()))?,
        })
    }
    /// Index one file, including its path, with the CodeGraph benchmark tokenizer.
    pub fn push(&mut self, path: &str, source: &str) -> Result<u32, String> {
        let id = u32::try_from(self.lengths.len()).map_err(|_| "too many documents")?;
        let path = path.to_lowercase();
        let source = source.to_lowercase();
        let tokens = words(&path).chain(words(&source));
        let len = u32::try_from(tokens.clone().count()).map_err(|_| "document too large")?;
        for w in tokens {
            let list = match self.postings.get_mut(w) {
                Some(p) => p,
                None => self.postings.entry(w.to_owned()).or_default(),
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
        let query = query.to_lowercase();
        let mut scores = vec![0.; self.lengths.len()];
        let docs = [self.lengths.len() as f64; BLOCK];
        let total = [self.total as f64; BLOCK];
        for term in words(&query).collect::<BTreeSet<_>>() {
            let Some(list) = self.postings.get(term) else {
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
                let out =
                    run_assembled_column(&self.program, &[&tf, &dl, &prev, &df, &docs, &total])?;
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
}
