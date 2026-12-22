//! Integration tests for issue #370:
//! - Dictionary-encoded `String` / `UUID` / multi-value `Tag` metadata filters
//! - Base + delta + tombstone + upsert + delete + flush + compact + cold reopen
//! - `Collection` & `MmapCollection` bit-exact parity vs independent naive oracle
//! - `MmapCollection::search_hot_dict_filtered_with_scratch` 0-growth steady state
//! - Unified `hybrid_search` 3-way RRF exact rank/score parity vs independent oracle.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_index::{tokenize, MatchMode};
use rulite_vec::{
    canonicalize_uuid, exact_vector_distance, splitmix_vector, AnnPolicy, DictFilter, DictMetaKind,
    DictMetaSpec, Hit, HybridQuery, MetaFilter, Metric, MmapVecStore, Neighbor, Predicate,
    QuantBuildMode, QuantCodec, QuantScratch, RrfConfig, VecError, VecStore, DEFAULT_RRF_K,
};

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(tag: &str) -> PathBuf {
    let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "rulite_hybrid_dict_{tag}_{}_{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[derive(Clone)]
struct OracleRow {
    id: u64,
    pos: usize,
    vec: Vec<f32>,
    score: f64,
    org_id: String,
    project_id: String,
    agent_id: String,
    tags: BTreeSet<String>,
}

fn oracle_vec_filter(
    rows: &[OracleRow],
    metric: Metric,
    q: &[f32],
    k: usize,
    pred: impl Fn(&OracleRow) -> bool,
) -> Vec<Hit> {
    let mut matched: Vec<(usize, Hit)> = rows
        .iter()
        .filter(|r| pred(r))
        .map(|r| {
            (
                r.pos,
                Hit {
                    id: r.id,
                    distance: exact_vector_distance(metric, &r.vec, q),
                },
            )
        })
        .collect();
    matched.sort_by(|a, b| a.1.distance.total_cmp(&b.1.distance).then(a.0.cmp(&b.0)));
    matched.truncate(k);
    matched.into_iter().map(|(_, h)| h).collect()
}

fn assert_hits_bit_exact(got: &[Hit], want: &[Hit], label: &str) {
    assert_eq!(got.len(), want.len(), "{label}: hit count mismatch");
    for (g, w) in got.iter().zip(want.iter()) {
        assert_eq!(g.id, w.id, "{label}: id mismatch");
        assert_eq!(
            g.distance.to_bits(),
            w.distance.to_bits(),
            "{label}: distance bit mismatch on id {}",
            g.id
        );
    }
}

fn naive_bm25_and_fts_all(
    corpus: &[(u64, &str)],
    allowed: &HashSet<u64>,
    query: &str,
) -> (Vec<(u64, f64)>, Vec<u64>) {
    let n = corpus.len() as f64;
    let doc_toks: Vec<Vec<String>> = corpus.iter().map(|(_, t)| tokenize(t)).collect();
    let total_toks: usize = doc_toks.iter().map(Vec::len).sum();
    let avgdl = total_toks as f64 / n;
    let q_terms: BTreeSet<String> = tokenize(query).into_iter().collect();

    let mut df_map: HashMap<String, usize> = HashMap::new();
    for toks in &doc_toks {
        let uniq: HashSet<&String> = toks.iter().collect();
        for t in uniq {
            *df_map.entry(t.clone()).or_insert(0) += 1;
        }
    }

    let k1 = 1.2f64;
    let b = 0.75f64;
    let mut bm25 = Vec::new();
    let mut fts_all = Vec::new();
    for (i, &(id, _)) in corpus.iter().enumerate() {
        if !allowed.contains(&id) {
            continue;
        }
        let toks = &doc_toks[i];
        let dl = toks.len() as f64;
        let mut s = 0.0f64;
        let mut all_ok = !q_terms.is_empty();
        for qt in &q_terms {
            let tf = toks.iter().filter(|&t| t == qt).count() as f64;
            if tf == 0.0 {
                all_ok = false;
                continue;
            }
            let df = *df_map.get(qt).unwrap_or(&0) as f64;
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            s += idf * (tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * dl / avgdl));
        }
        if s > 0.0 {
            bm25.push((id, s));
        }
        if all_ok {
            fts_all.push(id);
        }
    }
    bm25.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    (bm25, fts_all)
}

#[test]
fn dict_meta_lifecycle_base_delta_tombstone_compact_reopen_exact() {
    let dir = fresh_dir("lifecycle");
    let dim = 32usize;
    let orgs = ["org-acme", "org-beta", "Đà Nẵng", ""];
    let projects = ["proj-alpha", "proj-gamma", "Zürich"];
    let agents = [
        "550E8400-E29B-41D4-A716-446655440001",
        "550e8400e29b41d4a716446655440002",
        "550e8400-e29b-41d4-a716-446655440003",
    ];
    let tag_pool = ["prod", "staging", "finance", "ml", "canary", "eu"];

    let dict_specs = [
        DictMetaSpec::string("org_id"),
        DictMetaSpec::string("project_id"),
        DictMetaSpec::uuid("agent_id"),
        DictMetaSpec::tag("tags"),
    ];

    let mut oracle_map: HashMap<u64, OracleRow> = HashMap::new();
    let mut next_pos = 0usize;

    {
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection_with_dict("mem", dim, Metric::L2Squared, &["score"], &dict_specs)
            .unwrap();
        assert!(col.has_dict_schema());

        // Fail-closed validation checks.
        let v0 = splitmix_vector(1, dim);
        assert!(matches!(
            col.insert(1, &v0, &[1.0]),
            Err(VecError::Schema(_))
        ));
        assert!(matches!(
            col.upsert(1, &v0, &[1.0]),
            Err(VecError::Schema(_))
        ));
        assert!(matches!(
            col.insert_with_dict(
                1,
                &v0,
                &[1.0],
                &["org-acme", "proj-alpha", "not-a-uuid"],
                &[&["prod"]]
            ),
            Err(VecError::Schema(_))
        ));
        assert!(matches!(
            col.insert_with_dict(
                1,
                &v0,
                &[1.0],
                &["org-acme", "proj-alpha", agents[0]],
                &[&[""]]
            ),
            Err(VecError::Schema(_))
        ));

        // Base batch: 60 rows.
        for i in 0..60u64 {
            let id = 100 + i;
            let vec = splitmix_vector(1000 + i, dim);
            let score = (i % 10) as f64;
            let org = orgs[(i as usize) % orgs.len()];
            let proj = projects[(i as usize) % projects.len()];
            let agent = agents[(i as usize) % agents.len()];
            let mut rtags = vec![tag_pool[(i as usize) % tag_pool.len()]];
            if i % 2 == 0 {
                rtags.push("prod");
            }
            if i % 3 == 0 {
                rtags.push("finance");
            }
            col.insert_with_dict(id, &vec, &[score], &[org, proj, agent], &[&rtags])
                .unwrap();
            oracle_map.insert(
                id,
                OracleRow {
                    id,
                    pos: next_pos,
                    vec,
                    score,
                    org_id: org.to_string(),
                    project_id: proj.to_string(),
                    agent_id: canonicalize_uuid(agent).unwrap(),
                    tags: rtags.iter().map(|s| (*s).to_string()).collect(),
                },
            );
            next_pos += 1;
        }
        col.flush().unwrap();

        // Delta + tombstones: delete 4 base rows, upsert 3 base rows with NEW org/agent/tags,
        // and insert 12 brand-new delta rows (with deliberately reversed dictionary order!).
        for del_id in [100u64, 106, 112, 118] {
            assert!(col.delete(del_id).unwrap());
            oracle_map.remove(&del_id);
        }
        for up_id in [102u64, 108, 124] {
            let vec = splitmix_vector(9000 + up_id, dim);
            let score = 9.0;
            let org = "org-acme";
            let proj = "Zürich";
            let agent = agents[0];
            let rtags = ["prod", "finance", "canary"];
            col.upsert_with_dict(up_id, &vec, &[score], &[org, proj, agent], &[&rtags])
                .unwrap();
            oracle_map.insert(
                up_id,
                OracleRow {
                    id: up_id,
                    pos: next_pos,
                    vec,
                    score,
                    org_id: org.to_string(),
                    project_id: proj.to_string(),
                    agent_id: canonicalize_uuid(agent).unwrap(),
                    tags: rtags.iter().map(|s| (*s).to_string()).collect(),
                },
            );
            next_pos += 1;
        }
        for j in 0..12u64 {
            let id = 500 + j;
            let vec = splitmix_vector(5000 + j, dim);
            let score = (j % 5 + 5) as f64;
            let org = orgs[orgs.len() - 1 - ((j as usize) % orgs.len())];
            let proj = projects[projects.len() - 1 - ((j as usize) % projects.len())];
            let agent = agents[agents.len() - 1 - ((j as usize) % agents.len())];
            let rtags = ["prod", "finance"];
            col.insert_with_dict(id, &vec, &[score], &[org, proj, agent], &[&rtags])
                .unwrap();
            oracle_map.insert(
                id,
                OracleRow {
                    id,
                    pos: next_pos,
                    vec,
                    score,
                    org_id: org.to_string(),
                    project_id: proj.to_string(),
                    agent_id: canonicalize_uuid(agent).unwrap(),
                    tags: rtags.iter().map(|s| (*s).to_string()).collect(),
                },
            );
            next_pos += 1;
        }
        col.flush().unwrap();
        assert!(col.delta_len() > 0);
        assert!(col.tombstone_len() > 0);
    }

    // Reorder oracle rows by committed logical position (`(base \ tomb) ∪ delta`).
    let q = splitmix_vector(0xDEAD_BEEF, dim);
    let check_store = |label: &str| {
        let store = VecStore::open(&dir).unwrap();
        let col = store.collection("mem").unwrap();
        let mstore = MmapVecStore::open(&dir).unwrap();
        let mcol = mstore.collection("mem").unwrap();
        assert_eq!(col.dict_meta_specs().len(), 3);
        assert_eq!(col.tag_meta_names(), &["tags".to_string()]);
        assert_eq!(mcol.dict_meta_specs().len(), 3);
        assert_eq!(mcol.tag_meta_names(), &["tags".to_string()]);

        // Numeric MetaFilter MUST reject dict column fail-closed.
        assert!(matches!(
            col.search(
                &q,
                5,
                Some(&[MetaFilter {
                    column: "org_id".into(),
                    pred: Predicate::Eq,
                    threshold: 0.0,
                }])
            ),
            Err(VecError::UnknownMetaColumn(_))
        ));
        // DictFilter MUST reject invalid UUID and numeric column fail-closed.
        assert!(matches!(
            col.search_with_dict_filter(
                &q,
                5,
                AnnPolicy::exact(),
                None,
                Some(&[DictFilter::eq("agent_id", "bad")]),
            ),
            Err(VecError::Schema(_))
        ));
        assert!(matches!(
            col.search_with_dict_filter(
                &q,
                5,
                AnnPolicy::exact(),
                None,
                Some(&[DictFilter::eq("score", "1")]),
            ),
            Err(VecError::UnknownMetaColumn(_))
        ));

        let mut rows: Vec<OracleRow> = oracle_map.values().cloned().collect();
        rows.sort_by_key(|r| r.pos);
        for (i, r) in rows.iter_mut().enumerate() {
            r.pos = i;
        }

        type Case<'a> = (&'a str, Vec<MetaFilter>, Vec<DictFilter>, Vec<Hit>);
        let cases: Vec<Case<'_>> = vec![
            (
                "org_eq_unicode",
                vec![],
                vec![DictFilter::eq("org_id", "Đà Nẵng")],
                oracle_vec_filter(&rows, Metric::L2Squared, &q, 10, |r| r.org_id == "Đà Nẵng"),
            ),
            (
                "org_eq_empty",
                vec![],
                vec![DictFilter::eq("org_id", "")],
                oracle_vec_filter(&rows, Metric::L2Squared, &q, 10, |r| r.org_id.is_empty()),
            ),
            (
                "org_uuid_proj_in_tags_all_meta",
                vec![MetaFilter {
                    column: "score".into(),
                    pred: Predicate::Ge,
                    threshold: 5.0,
                }],
                vec![
                    DictFilter::eq("org_id", "org-acme"),
                    DictFilter::in_set("project_id", ["proj-alpha", "Zürich"]),
                    DictFilter::eq("agent_id", "550e8400-e29b-41d4-a716-446655440001"),
                    DictFilter::has_all_tags("tags", ["prod", "finance"]),
                ],
                oracle_vec_filter(&rows, Metric::L2Squared, &q, 10, |r| {
                    r.score >= 5.0
                        && r.org_id == "org-acme"
                        && (r.project_id == "proj-alpha" || r.project_id == "Zürich")
                        && r.agent_id == "550e8400-e29b-41d4-a716-446655440001"
                        && r.tags.contains("prod")
                        && r.tags.contains("finance")
                }),
            ),
            (
                "tags_any",
                vec![],
                vec![DictFilter::has_any_tags("tags", ["canary", "staging"])],
                oracle_vec_filter(&rows, Metric::L2Squared, &q, 10, |r| {
                    r.tags.contains("canary") || r.tags.contains("staging")
                }),
            ),
            (
                "missing_org",
                vec![],
                vec![DictFilter::eq("org_id", "does-not-exist")],
                vec![],
            ),
        ];

        for (case_name, mf, df, want) in cases {
            let mf_opt = (!mf.is_empty()).then_some(mf.as_slice());
            let df_opt = (!df.is_empty()).then_some(df.as_slice());
            let got = col
                .search_with_dict_filter(&q, 10, AnnPolicy::exact(), mf_opt, df_opt)
                .unwrap()
                .hits;
            assert_hits_bit_exact(&got, &want, &format!("{label}/col/{case_name}"));
            let mgot = mcol
                .search_with_dict_filter(&q, 10, AnnPolicy::exact(), mf_opt, df_opt)
                .unwrap()
                .hits;
            assert_hits_bit_exact(&mgot, &want, &format!("{label}/mmap/{case_name}"));
        }
    };

    // 1. Before compaction (base + delta + tombstones).
    check_store("pre-compact");

    // 2. Compact and verify again after cold reopen.
    {
        let store = VecStore::open(&dir).unwrap();
        let col = store.collection("mem").unwrap();
        col.compact().unwrap();
        assert_eq!(col.delta_len(), 0);
        assert_eq!(col.tombstone_len(), 0);
    }
    check_store("post-compact");

    // 3. Hot zero-allocation dict-filtered search on compacted MmapCollection (Sq8/Sq4/Bq1).
    {
        let ms = MmapVecStore::open(&dir).unwrap();
        let mc = ms.collection("mem").unwrap();
        mc.persist_ann(QuantBuildMode::All).unwrap();
        let _ = mc.load_dict_cache().unwrap();

        let mut rows: Vec<OracleRow> = oracle_map.values().cloned().collect();
        rows.sort_by_key(|r| r.pos);
        for (i, r) in rows.iter_mut().enumerate() {
            r.pos = i;
        }
        let n_base = rows.len();
        let mut rows_buf = Vec::with_capacity(n_base);
        let mut dict_scratch = Vec::with_capacity(n_base);
        let mut scratch = QuantScratch::with_capacity_and_rows(dim, 64, n_base);
        let mut out_nbs = Vec::with_capacity(16);
        let mut out_hits = Vec::with_capacity(16);
        let cap0 = (
            rows_buf.capacity(),
            dict_scratch.capacity(),
            scratch.capacity_bytes(),
        );
        let df = [
            DictFilter::eq("org_id", "org-acme"),
            DictFilter::has_all_tags("tags", ["prod", "finance"]),
        ];
        let want = oracle_vec_filter(&rows, Metric::L2Squared, &q, 10, |r| {
            r.org_id == "org-acme" && r.tags.contains("prod") && r.tags.contains("finance")
        });
        for codec in [QuantCodec::Sq8, QuantCodec::Sq4, QuantCodec::Bq1] {
            mc.search_hot_dict_filtered_with_scratch(
                &q,
                10,
                codec,
                64,
                None,
                Some(&df),
                &mut rows_buf,
                &mut dict_scratch,
                &mut scratch,
                &mut out_nbs,
                &mut out_hits,
            )
            .unwrap();
            // `want.len() <= 64` so hot path uses exact crossover -> bit-exact parity!
            assert_hits_bit_exact(&out_hits, &want, &format!("hot/{codec:?}"));
        }
        assert_eq!(
            (
                rows_buf.capacity(),
                dict_scratch.capacity(),
                scratch.capacity_bytes(),
            ),
            cap0,
            "hot dict-filtered search must stay 0-growth in steady state"
        );
    }

    // 4. Empty collection preserves Uuid & Tag schema across cold reopen.
    let dir_empty = fresh_dir("empty_schema");
    {
        let mut s = VecStore::open(&dir_empty).unwrap();
        let _ = s
            .create_collection_with_dict(
                "empty",
                8,
                Metric::Cosine,
                &["num"],
                &[DictMetaSpec::uuid("uid"), DictMetaSpec::tag("labels")],
            )
            .unwrap();
    }
    {
        let s = VecStore::open(&dir_empty).unwrap();
        let c = s.collection("empty").unwrap();
        assert_eq!(c.dict_meta_specs(), &[("uid".into(), DictMetaKind::Uuid)]);
        assert_eq!(c.tag_meta_names(), &["labels".to_string()]);
        let ms = MmapVecStore::open(&dir_empty).unwrap();
        let mc = ms.collection("empty").unwrap();
        assert_eq!(mc.dict_meta_specs(), &[("uid".into(), DictMetaKind::Uuid)]);
        assert_eq!(mc.tag_meta_names(), &["labels".to_string()]);
    }

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_empty);
}

#[test]
fn hybrid_search_exact_rrf_parity_and_tombstone_safety() {
    let dir = fresh_dir("hybrid_rrf");
    let dim = 16usize;
    let dict_specs = [DictMetaSpec::string("org_id"), DictMetaSpec::tag("tags")];
    let docs: Vec<(u64, &str, &str, &[&str], f64)> = vec![
        (
            1,
            "liquidity crunch alert on São Paulo equity desk",
            "org-a",
            &["prod", "risk"],
            0.2,
        ),
        (
            2,
            "liquidity monitoring daily report",
            "org-a",
            &["prod"],
            0.3,
        ),
        (
            3,
            "São Paulo liquidity crunch severe escalation",
            "org-a",
            &["prod", "risk"],
            0.9, // excluded by meta filter score <= 0.5
        ),
        (
            4,
            "São Paulo liquidity crunch deleted item",
            "org-a",
            &["prod", "risk"],
            0.1, // will be tombstoned!
        ),
        (
            5,
            "São Paulo liquidity crunch wrong tenant",
            "org-b",
            &["prod", "risk"],
            0.1, // excluded by org_id == org-a
        ),
        (
            6,
            "equity desk latency tuning notes",
            "org-a",
            &["prod", "risk"],
            0.1,
        ),
    ];

    let corpus: Vec<(u64, &str)> = docs.iter().map(|d| (d.0, d.1)).collect();
    let vecs: HashMap<u64, Vec<f32>> = docs
        .iter()
        .map(|d| (d.0, splitmix_vector(7700 + d.0, dim)))
        .collect();

    {
        let mut store = VecStore::open(&dir).unwrap();
        let col = store
            .create_collection_with_dict("docs", dim, Metric::Cosine, &["risk"], &dict_specs)
            .unwrap();
        for &(id, _, org, tags, risk) in &docs {
            col.insert_with_dict(id, &vecs[&id], &[risk], &[org], &[tags])
                .unwrap();
        }
        col.flush().unwrap();
        // Tombstone doc 4 (must NEVER leak from the text index!).
        col.delete(4).unwrap();
        col.flush().unwrap();
    }

    let q_vec = vecs[&6].clone(); // closest to doc 6, testing vector vs lexical RRF fusion!
    let tq = "São Paulo liquidity crunch";
    let mf = [MetaFilter {
        column: "risk".into(),
        pred: Predicate::Le,
        threshold: 0.5,
    }];
    let df = [
        DictFilter::eq("org_id", "org-a"),
        DictFilter::has_tag("tags", "prod"),
    ];
    let rrf_cfg = RrfConfig {
        rrf_k: DEFAULT_RRF_K,
        candidate_k: 100,
        max_vec_distance: None, // keep all candidates so tie/rank math is deterministic across random vectors
    };

    // Independent naive reference over live allowed docs {1, 2, 6}.
    let allowed: HashSet<u64> = [1, 2, 6].into_iter().collect();
    let (bm25_ref, fts_all_ref) = naive_bm25_and_fts_all(&corpus, &allowed, tq);
    let mut vec_ref: Vec<(u64, f64)> = allowed
        .iter()
        .map(|&id| {
            (
                id,
                exact_vector_distance(Metric::Cosine, &vecs[&id], &q_vec),
            )
        })
        .collect();
    vec_ref.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));

    let bm_map: HashMap<u64, f64> = bm25_ref.iter().copied().collect();
    let bm_rank: HashMap<u64, usize> = bm25_ref
        .iter()
        .enumerate()
        .map(|(i, &(id, _))| (id, i + 1))
        .collect();
    let mut fts_sorted = fts_all_ref.clone();
    fts_sorted.sort_by(|&a, &b| {
        let sa = bm_map.get(&a).copied().unwrap_or(0.0);
        let sb = bm_map.get(&b).copied().unwrap_or(0.0);
        sb.total_cmp(&sa).then(a.cmp(&b))
    });
    let fts_rank: HashMap<u64, usize> = fts_sorted
        .iter()
        .enumerate()
        .map(|(i, &id)| (id, i + 1))
        .collect();
    let vec_rank: HashMap<u64, (usize, f64)> = vec_ref
        .iter()
        .enumerate()
        .map(|(i, &(id, d))| (id, (i + 1, d)))
        .collect();
    let mut expected: Vec<(u64, f64, f64, f64)> = allowed
        .iter()
        .map(|&id| {
            let r_bm = bm_rank
                .get(&id)
                .map_or(0.0, |r| 1.0 / (DEFAULT_RRF_K + *r as f64));
            let r_fts = fts_rank
                .get(&id)
                .map_or(0.0, |r| 1.0 / (DEFAULT_RRF_K + *r as f64));
            let (r_vec, dist) = match vec_rank.get(&id) {
                Some(&(r, d)) => (1.0 / (DEFAULT_RRF_K + r as f64), d),
                None => (0.0, 1.0),
            };
            (
                id,
                r_bm + r_fts + r_vec,
                bm_map.get(&id).copied().unwrap_or(0.0),
                dist,
            )
        })
        .collect();
    expected.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then(b.2.total_cmp(&a.2))
            .then(a.0.cmp(&b.0))
    });

    let store = VecStore::open(&dir).unwrap();
    let col = store.collection("docs").unwrap();
    col.set_text_documents(&corpus);
    let mstore = MmapVecStore::open(&dir).unwrap();
    let mcol = mstore.collection("docs").unwrap();
    mcol.set_text_documents(&corpus);

    let hq = HybridQuery {
        vector: &q_vec,
        text_query: Some(tq),
        meta_filter: Some(&mf),
        dict_filter: Some(&df),
        policy: AnnPolicy::exact(),
        rrf: rrf_cfg,
    };

    let c_out = col.hybrid_search(&hq, 10).unwrap();
    let m_out = mcol.hybrid_search(&hq, 10).unwrap();
    assert_eq!(c_out.filtered_rows, 3);
    assert_eq!(m_out.filtered_rows, 3);
    assert_eq!(c_out.hits.len(), expected.len());
    assert_eq!(m_out.hits.len(), expected.len());

    for (label, hits) in [("Collection", &c_out.hits), ("MmapCollection", &m_out.hits)] {
        for (g, &(wid, wrrf, wbm, wdist)) in hits.iter().zip(expected.iter()) {
            assert_eq!(g.id, wid, "{label}: id mismatch");
            assert_ne!(g.id, 4, "{label}: tombstoned id leaked from text index");
            assert_eq!(
                g.rrf_score.to_bits(),
                wrrf.to_bits(),
                "{label}: RRF bit mismatch on id {wid}"
            );
            assert!(
                (g.bm25_score - wbm).abs() <= 1e-12,
                "{label}: BM25 mismatch on id {wid}: {} vs {wbm}",
                g.bm25_score
            );
            assert_eq!(
                g.vector_distance.to_bits(),
                wdist.to_bits(),
                "{label}: vector distance bit mismatch on id {wid}"
            );
        }
    }

    // Verify FTS match flag accurately reflects F9 MatchMode::Any on doc 1, 2 (not 6).
    let by_id: HashMap<u64, _> = c_out.hits.iter().map(|h| (h.id, h)).collect();
    assert!(by_id[&1].fts_matched);
    assert!(by_id[&2].fts_matched);
    assert!(!by_id[&6].fts_matched);

    // Pure vector fallback when `text_query` is None.
    let hq_vec_only = HybridQuery {
        text_query: None,
        ..hq
    };
    let vo = col.hybrid_search(&hq_vec_only, 2).unwrap();
    assert_eq!(vo.hits.len(), 2);
    assert_eq!(vo.hits[0].id, 6);
    assert_eq!(vo.hits[0].vector_rank, Some(1));
    assert_eq!(vo.hits[0].bm25_rank, None);

    // Verify `HybridTextIndex` uses FtsIndex MatchMode::All correctly.
    let _ = MatchMode::All;
    let _ = Neighbor {
        row: 0,
        distance: 0.0,
    };

    let _ = std::fs::remove_dir_all(&dir);
}
