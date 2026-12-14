//! Doc channel — $0 local F9 FTS + Rul-BM25 + F2 exact vector
//! retrieval over ingested documents (issues, PRs, reviews, lessons)
//! behind explicit handles (`d1`, `d2`, ...), mirroring `channels::graph`.

use std::collections::{BTreeMap, HashMap, HashSet};

use rulite_codegraph::bm25::Bm25Index;
use rulite_codegraph::{CodeGraph, EMBED_DIM};
use rulite_columns::{TextColumn, VectorColumn};
use rulite_index::{nearest_k, FtsIndex, MatchMode, NearestK, TextMatch, VectorMetric};

use super::MAX_K;
use crate::json::{self, Value};
use crate::McpServer;

pub const MAX_DOCS: usize = 50_000;
pub const MAX_DOC_CHARS: usize = 16_384;
const RRF_K: f64 = 60.0;

pub struct StoredDoc {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub meta: String,
}

pub struct DocEntry {
    pub docs: Vec<StoredDoc>,
    pub fts: FtsIndex,
    pub bm25: Bm25Index,
    pub embeddings: VectorColumn,
    pub epoch: u64,
}

#[derive(Default)]
pub struct DocRegistry {
    next_id: u64,
    epoch: u64,
    entries: HashMap<String, DocEntry>,
}

fn parse_embedding(val: &Value, idx: usize) -> Result<Vec<f32>, String> {
    let arr = val
        .as_arr()
        .ok_or_else(|| format!("docs[{idx}].embedding must be an array"))?;
    if arr.len() != EMBED_DIM {
        return Err(format!(
            "docs[{idx}].embedding must have {EMBED_DIM} floats, got {}",
            arr.len()
        ));
    }
    arr.iter()
        .enumerate()
        .map(|(j, v)| match v {
            Value::Num(n) if (*n as f32).is_finite() => Ok(*n as f32),
            _ => Err(format!(
                "docs[{idx}].embedding[{j}] must be a finite number"
            )),
        })
        .collect()
}

fn cosine_distance(a: &[f32], b: &[f32]) -> f64 {
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    if na == 0.0 || nb == 0.0 {
        1.0
    } else {
        (1.0 - dot / (na.sqrt() * nb.sqrt())).clamp(0.0, 2.0)
    }
}

fn clamp_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

const MAX_META_IDENT_CHARS: usize = 256;

impl McpServer {
    /// Ingest an immutable snapshot of documents (issues, fork PRs,
    /// lessons, comments) into F9 `FtsIndex`, Rul-verified `Bm25Index`,
    /// and F2 `VectorColumn`, returning a fresh `d<n>` handle.
    pub fn doc_ingest(&self, docs_val: &Value) -> Result<Value, String> {
        let arr = docs_val
            .as_arr()
            .ok_or_else(|| "argument docs must be an array of document objects".to_string())?;
        if arr.is_empty() {
            return Err("docs array must not be empty".to_string());
        }
        if arr.len() > MAX_DOCS {
            return Err(format!("docs count {} exceeds cap {MAX_DOCS}", arr.len()));
        }

        let mut stored = Vec::with_capacity(arr.len());
        let mut fts_texts = Vec::with_capacity(arr.len());
        let mut bm25 = Bm25Index::new()?;
        let mut flat_vecs = Vec::with_capacity(arr.len() * EMBED_DIM);
        let mut kind_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut seen_ids: HashSet<String> = HashSet::with_capacity(arr.len());

        for (idx, item) in arr.iter().enumerate() {
            let obj = match item {
                Value::Obj(m) => m,
                _ => return Err(format!("docs[{idx}] must be an object")),
            };
            for (k, _) in obj {
                if !matches!(
                    k.as_str(),
                    "id" | "kind" | "title" | "body" | "meta" | "embedding"
                ) {
                    return Err(format!("unknown field {k:?} in docs[{idx}]"));
                }
            }
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("docs[{idx}].id must be a non-empty string"))?
                .to_string();
            if id.chars().count() > MAX_META_IDENT_CHARS {
                return Err(format!(
                    "docs[{idx}].id exceeds {MAX_META_IDENT_CHARS} chars"
                ));
            }
            if !seen_ids.insert(id.clone()) {
                return Err(format!("duplicate doc id {id:?} at docs[{idx}]"));
            }
            let kind = match item.get("kind") {
                None => "doc".to_string(),
                Some(v) => v
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("docs[{idx}].kind must be a non-empty string"))?
                    .to_string(),
            };
            if kind.chars().count() > MAX_META_IDENT_CHARS {
                return Err(format!(
                    "docs[{idx}].kind exceeds {MAX_META_IDENT_CHARS} chars"
                ));
            }
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("docs[{idx}].title must be a string"))?;
            let body = match item.get("body") {
                None => "",
                Some(v) => v
                    .as_str()
                    .ok_or_else(|| format!("docs[{idx}].body must be a string"))?,
            };
            let meta = match item.get("meta") {
                None => String::new(),
                Some(v) => clamp_chars(
                    v.as_str()
                        .ok_or_else(|| format!("docs[{idx}].meta must be a string"))?,
                    MAX_DOC_CHARS,
                ),
            };
            let safe_title = clamp_chars(title, 1_024);
            let safe_body = clamp_chars(body, MAX_DOC_CHARS);
            let combined = if safe_body.is_empty() {
                safe_title.clone()
            } else {
                format!("{safe_title}\n{safe_body}")
            };
            let vec = match item.get("embedding") {
                Some(v) => parse_embedding(v, idx)?,
                None => CodeGraph::embed_text(&combined),
            };
            flat_vecs.extend_from_slice(&vec);
            bm25.push(&safe_title, &safe_body)?;
            fts_texts.push(combined);
            *kind_counts.entry(kind.clone()).or_insert(0) += 1;
            stored.push(StoredDoc {
                id,
                kind,
                title: safe_title,
                meta,
            });
        }

        let text_col = TextColumn::from_strings(&fts_texts);
        let fts = FtsIndex::build(&text_col);
        let embeddings = VectorColumn::from_flat(EMBED_DIM, flat_vecs)
            .map_err(|e| format!("doc_ingest embeddings: {e:?}"))?;

        let mut reg = self.docs.borrow_mut();
        reg.next_id += 1;
        reg.epoch += 1;
        let handle = format!("d{}", reg.next_id);
        let epoch = reg.epoch;
        let doc_count = stored.len();
        reg.entries.insert(
            handle.clone(),
            DocEntry {
                docs: stored,
                fts,
                bm25,
                embeddings,
                epoch,
            },
        );

        let kinds_json: Vec<Value> = kind_counts
            .into_iter()
            .map(|(k, c)| {
                json::obj(vec![
                    ("kind", Value::Str(k)),
                    ("count", json::num(c as f64)),
                ])
            })
            .collect();

        Ok(json::obj(vec![
            ("handle", Value::Str(handle)),
            ("doc_epoch", json::num(epoch as f64)),
            ("docs", json::num(doc_count as f64)),
            ("kinds", Value::Arr(kinds_json)),
        ]))
    }

    /// Hybrid F9 FTS + Rul-verified BM25 + exact F2 Cosine search over an
    /// ingested document handle (`mode`: `hybrid` | `bm25` | `fts_all` |
    /// `fts_any` | `fts_phrase` | `vector`).
    pub fn doc_search(
        &self,
        handle: &str,
        query: &str,
        k: usize,
        mode: &str,
        kinds: Option<&[String]>,
    ) -> Result<Value, String> {
        if !matches!(
            mode,
            "hybrid" | "bm25" | "fts_all" | "fts_any" | "fts_phrase" | "vector"
        ) {
            return Err(format!(
                "unknown doc_search mode {mode:?} (expected hybrid|bm25|fts_all|fts_any|fts_phrase|vector)"
            ));
        }

        let reg = self.docs.borrow();
        let entry = reg
            .entries
            .get(handle)
            .ok_or_else(|| format!("unknown doc handle {handle:?} (doc_ingest first)"))?;
        let n = entry.docs.len();
        let epoch = entry.epoch;

        let k = k.min(MAX_K);
        let trimmed = query.trim();
        if k == 0 || trimmed.is_empty() {
            return Ok(json::obj(vec![
                ("handle", Value::Str(handle.to_string())),
                ("doc_epoch", json::num(epoch as f64)),
                ("mode", Value::Str(mode.to_string())),
                ("total_docs", json::num(n as f64)),
                ("hits", Value::Arr(Vec::new())),
            ]));
        }

        let normalized_kinds: Option<Vec<String>> = match kinds {
            None => None,
            Some(ks) => {
                let mut out = Vec::with_capacity(ks.len());
                for (i, raw_k) in ks.iter().enumerate() {
                    let trimmed_k = raw_k.trim();
                    if trimmed_k.is_empty() {
                        return Err(format!("argument kind[{i}] must be a non-empty string"));
                    }
                    out.push(trimmed_k.to_string());
                }
                Some(out)
            }
        };

        let allowed_mask: Vec<bool> = match &normalized_kinds {
            None => vec![true; n],
            Some(ks) => entry.docs.iter().map(|d| ks.contains(&d.kind)).collect(),
        };
        let filter_ids: Option<Vec<u32>> = normalized_kinds.map(|_| {
            (0..n as u32)
                .filter(|&i| allowed_mask[i as usize])
                .collect::<Vec<u32>>()
        });
        let q_vec = CodeGraph::embed_text(trimmed);

        let fts_match_mode = match mode {
            "fts_all" => MatchMode::All,
            "fts_phrase" => MatchMode::Phrase,
            _ => MatchMode::Any,
        };
        let fts_rows: HashSet<u32> = entry
            .fts
            .search(&TextMatch {
                text_col: 0,
                terms: trimmed.to_string(),
                mode: fts_match_mode,
            })
            .into_iter()
            .filter(|&row| allowed_mask[row as usize])
            .collect();

        let bm25_all = entry.bm25.search(trimmed, n)?;
        let bm25_filtered: Vec<(u32, f64)> = bm25_all
            .into_iter()
            .filter(|(row, _)| allowed_mask[*row as usize])
            .collect();
        let bm25_map: HashMap<u32, f64> = bm25_filtered.iter().copied().collect();

        // Ranked output tuples: (doc_idx, fused_score, bm25_score, vector_distance, fts_matched)
        let mut ranked: Vec<(u32, f64, f64, f64, bool)> = Vec::new();

        match mode {
            "bm25" => {
                for (row, score) in bm25_filtered.into_iter().take(k) {
                    let dist = cosine_distance(entry.embeddings.row(row as usize), &q_vec);
                    ranked.push((row, score, score, dist, fts_rows.contains(&row)));
                }
            }
            "fts_all" | "fts_any" | "fts_phrase" => {
                let mut rows: Vec<u32> = fts_rows.iter().copied().collect();
                rows.sort_by(|&a, &b| {
                    let sa = bm25_map.get(&a).copied().unwrap_or(0.0);
                    let sb = bm25_map.get(&b).copied().unwrap_or(0.0);
                    sb.total_cmp(&sa).then(a.cmp(&b))
                });
                rows.truncate(k);
                for row in rows {
                    let bm = bm25_map.get(&row).copied().unwrap_or(0.0);
                    let dist = cosine_distance(entry.embeddings.row(row as usize), &q_vec);
                    ranked.push((row, bm, bm, dist, true));
                }
            }
            "vector" => {
                let neighbors = nearest_k(
                    &entry.embeddings,
                    &NearestK {
                        vector_col: 0,
                        query: q_vec.clone(),
                        k: k.min(MAX_K),
                        metric: VectorMetric::Cosine,
                        filter: filter_ids,
                    },
                )
                .map_err(|e| format!("doc_search vector: {e:?}"))?;
                for nb in neighbors {
                    let bm = bm25_map.get(&nb.row).copied().unwrap_or(0.0);
                    let sim = (1.0 - nb.distance).max(0.0);
                    ranked.push((nb.row, sim, bm, nb.distance, fts_rows.contains(&nb.row)));
                }
            }
            "hybrid" => {
                let vec_k = k.saturating_mul(16).clamp(100, MAX_K * 10);
                let neighbors = nearest_k(
                    &entry.embeddings,
                    &NearestK {
                        vector_col: 0,
                        query: q_vec.clone(),
                        k: vec_k,
                        metric: VectorMetric::Cosine,
                        filter: filter_ids,
                    },
                )
                .map_err(|e| format!("doc_search hybrid vector: {e:?}"))?;

                let fts_all_rows: HashSet<u32> = entry
                    .fts
                    .search(&TextMatch {
                        text_col: 0,
                        terms: trimmed.to_string(),
                        mode: MatchMode::All,
                    })
                    .into_iter()
                    .filter(|&row| allowed_mask[row as usize])
                    .collect();

                let mut bm25_rank: HashMap<u32, usize> = HashMap::new();
                for (rank_idx, (row, _)) in bm25_filtered.iter().enumerate() {
                    bm25_rank.insert(*row, rank_idx + 1);
                }
                let mut fts_all_sorted: Vec<u32> = fts_all_rows.iter().copied().collect();
                fts_all_sorted.sort_by(|&a, &b| {
                    let sa = bm25_map.get(&a).copied().unwrap_or(0.0);
                    let sb = bm25_map.get(&b).copied().unwrap_or(0.0);
                    sb.total_cmp(&sa).then(a.cmp(&b))
                });
                let mut fts_all_rank: HashMap<u32, usize> = HashMap::new();
                for (rank_idx, row) in fts_all_sorted.iter().enumerate() {
                    fts_all_rank.insert(*row, rank_idx + 1);
                }

                let mut cands: HashSet<u32> = HashSet::new();
                for (row, _) in bm25_filtered.iter().take(vec_k) {
                    cands.insert(*row);
                }
                for row in fts_all_sorted.iter().take(vec_k) {
                    cands.insert(*row);
                }
                for nb in &neighbors {
                    if nb.distance < 0.9999 {
                        cands.insert(nb.row);
                    }
                }

                // Rank all candidates by exact cosine distance so top lexical hits also get their true vector rank.
                let mut vec_dists: Vec<(u32, f64)> = cands
                    .iter()
                    .map(|&row| {
                        (
                            row,
                            cosine_distance(entry.embeddings.row(row as usize), &q_vec),
                        )
                    })
                    .filter(|&(_, d)| d < 0.9999)
                    .collect();
                vec_dists.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
                let mut vec_rank: HashMap<u32, (usize, f64)> = HashMap::new();
                for (rank_idx, &(row, dist)) in vec_dists.iter().enumerate() {
                    vec_rank.insert(row, (rank_idx + 1, dist));
                }

                for row in cands {
                    let bm = bm25_map.get(&row).copied().unwrap_or(0.0);
                    let r_bm = bm25_rank
                        .get(&row)
                        .map_or(0.0, |r| 1.0 / (RRF_K + *r as f64));
                    let r_fts = fts_all_rank
                        .get(&row)
                        .map_or(0.0, |r| 1.0 / (RRF_K + *r as f64));
                    let (r_vec, dist) = match vec_rank.get(&row) {
                        Some(&(r, d)) => (1.0 / (RRF_K + r as f64), d),
                        None => (
                            0.0,
                            cosine_distance(entry.embeddings.row(row as usize), &q_vec),
                        ),
                    };
                    let rrf = r_bm + r_fts + r_vec;
                    ranked.push((row, rrf, bm, dist, fts_rows.contains(&row)));
                }
                ranked.sort_by(|a, b| {
                    b.1.total_cmp(&a.1)
                        .then(b.2.total_cmp(&a.2))
                        .then(a.0.cmp(&b.0))
                });
                ranked.truncate(k);
            }
            _ => unreachable!("mode validated above"),
        }

        let hits_json: Vec<Value> = ranked
            .into_iter()
            .map(|(row, score, bm25_score, vector_distance, fts_matched)| {
                let d = &entry.docs[row as usize];
                json::obj(vec![
                    ("id", Value::Str(d.id.clone())),
                    ("kind", Value::Str(d.kind.clone())),
                    ("title", Value::Str(d.title.clone())),
                    ("meta", Value::Str(d.meta.clone())),
                    ("score", json::num(score)),
                    ("bm25_score", json::num(bm25_score)),
                    ("vector_distance", json::num(vector_distance)),
                    ("fts_matched", Value::Bool(fts_matched)),
                ])
            })
            .collect();

        Ok(json::obj(vec![
            ("handle", Value::Str(handle.to_string())),
            ("doc_epoch", json::num(epoch as f64)),
            ("mode", Value::Str(mode.to_string())),
            ("total_docs", json::num(n as f64)),
            ("hits", Value::Arr(hits_json)),
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_docs() -> Value {
        Value::Arr(vec![
            json::obj(vec![
                ("id", Value::Str("issue:101".into())),
                ("kind", Value::Str("issue".into())),
                (
                    "title",
                    Value::Str("AgentProcessPersistenceException lost on restore".into()),
                ),
                (
                    "body",
                    Value::Str("Snapshot restore drops embeddingCost and tokens usage".into()),
                ),
                (
                    "meta",
                    Value::Str("url=https://example.test/issues/101".into()),
                ),
            ]),
            json::obj(vec![
                ("id", Value::Str("pr:202".into())),
                ("kind", Value::Str("fork_pr".into())),
                (
                    "title",
                    Value::Str(
                        "Fix snapshot restore dropping embedding cost and token usage".into(),
                    ),
                ),
                (
                    "body",
                    Value::Str(
                        "Preserves embeddingCost and usage metrics during JDBC reload".into(),
                    ),
                ),
            ]),
            json::obj(vec![
                ("id", Value::Str("doc:303".into())),
                ("kind", Value::Str("lesson".into())),
                (
                    "title",
                    Value::Str("Gradle build cache cleanup on CI".into()),
                ),
                (
                    "body",
                    Value::Str("Clean stale temporary caches before packaging".into()),
                ),
            ]),
        ])
    }

    #[test]
    fn doc_ingest_and_all_search_modes_work_and_filter_exact() {
        let srv = McpServer::new(0);
        let ing = srv.doc_ingest(&sample_docs()).unwrap();
        let handle = ing
            .get("handle")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        assert_eq!(handle, "d1");
        assert_eq!(ing.get("docs").and_then(Value::as_f64), Some(3.0));

        // Hybrid query with kind filter returns pr:202 first
        let kinds = vec!["fork_pr".to_string()];
        let res = srv
            .doc_search(
                &handle,
                "restore drops embedding cost token usage",
                5,
                "hybrid",
                Some(&kinds),
            )
            .unwrap();
        let hits = res.get("hits").and_then(Value::as_arr).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].get("id").and_then(Value::as_str), Some("pr:202"));
        assert_eq!(hits[0].get("fts_matched"), Some(&Value::Bool(true)));
        assert!(hits[0].get("bm25_score").and_then(Value::as_f64).unwrap() > 0.0);

        // FTS phrase exact match
        let phrase = srv
            .doc_search(&handle, "stale temporary caches", 5, "fts_phrase", None)
            .unwrap();
        let ph_hits = phrase.get("hits").and_then(Value::as_arr).unwrap();
        assert_eq!(ph_hits.len(), 1);
        assert_eq!(
            ph_hits[0].get("id").and_then(Value::as_str),
            Some("doc:303")
        );

        // Vector mode agrees with direct exact F2 cosine order
        let vec_res = srv
            .doc_search(
                &handle,
                "AgentProcessPersistenceException",
                2,
                "vector",
                None,
            )
            .unwrap();
        let vec_hits = vec_res.get("hits").and_then(Value::as_arr).unwrap();
        assert_eq!(vec_hits.len(), 2);
        assert_eq!(
            vec_hits[0].get("id").and_then(Value::as_str),
            Some("issue:101")
        );

        // F5 strict argument checks
        assert!(srv.doc_search(&handle, "test", 5, "bogus", None).is_err());
        assert!(srv.doc_search("d999", "test", 5, "hybrid", None).is_err());
        assert!(srv.doc_ingest(&Value::Arr(vec![])).is_err());
        let empty_kind = vec!["   ".to_string()];
        assert!(srv
            .doc_search(&handle, "restore", 5, "hybrid", Some(&empty_kind))
            .is_err());
        // Empty kind list matches nothing cleanly
        assert_eq!(
            srv.doc_search(&handle, "restore", 5, "hybrid", Some(&[]))
                .unwrap()
                .get("hits")
                .and_then(Value::as_arr)
                .unwrap()
                .len(),
            0
        );
        // Reject duplicate doc IDs, unknown fields, and bad embeddings
        let dup_docs = Value::Arr(vec![
            json::obj(vec![
                ("id", Value::Str("a".into())),
                ("title", Value::Str("one".into())),
            ]),
            json::obj(vec![
                ("id", Value::Str("a".into())),
                ("title", Value::Str("two".into())),
            ]),
        ]);
        assert!(srv.doc_ingest(&dup_docs).unwrap_err().contains("duplicate"));
        let bad_field = Value::Arr(vec![json::obj(vec![
            ("id", Value::Str("x".into())),
            ("title", Value::Str("one".into())),
            ("extra", Value::Str("nope".into())),
        ])]);
        assert!(srv
            .doc_ingest(&bad_field)
            .unwrap_err()
            .contains("unknown field"));
        let bad_emb = Value::Arr(vec![json::obj(vec![
            ("id", Value::Str("x".into())),
            ("title", Value::Str("one".into())),
            ("embedding", Value::Arr(vec![json::num(0.0); 4])),
        ])]);
        assert!(srv.doc_ingest(&bad_emb).is_err());

        // Reject overflow k without panicking and validate 3-way RRF boosts exact all-term match
        let exact_rare = srv
            .doc_search(
                &handle,
                "AgentProcessPersistenceException restore",
                usize::MAX,
                "hybrid",
                None,
            )
            .unwrap();
        let exact_hits = exact_rare.get("hits").and_then(Value::as_arr).unwrap();
        assert_eq!(
            exact_hits[0].get("id").and_then(Value::as_str),
            Some("issue:101")
        );
    }
}
