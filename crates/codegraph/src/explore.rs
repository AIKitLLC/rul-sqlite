//! Unified compact code-graph exploration (issue #302).
//!
//! Inspired by Google SpannerCG's single-call `spannercg_explore` surface while
//! preserving `rul-codegraph`'s 100% local, zero-Docker, <20 MiB RSS footprint
//! and strict order-invariant determinism.
//!
//! Replaces 3–4 separate MCP round-trips (`graph_lookup` + `graph_expand` +
//! `graph_blast_radius` + `arcade_report`) with ONE token/byte-budgeted call
//! combining multi-signal retrieval (exact -> prefix/path -> substring ->
//! lexical-token + cosine semantic fallback), direct callers/callees with edge
//! kinds, optional multi-hop blast preview, and SCC cycle risk.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use crate::{tokenize, CodeGraph, NodeKind};

/// Default byte budget for compact `graph_explore` JSON responses.
pub const DEFAULT_BUDGET_BYTES: usize = 8192;
/// Minimum allowed byte budget.
pub const MIN_BUDGET_BYTES: usize = 512;
/// Maximum allowed byte budget.
pub const MAX_BUDGET_BYTES: usize = 65536;
/// Maximum matches returned by `graph_explore`.
pub const MAX_EXPLORE_MATCHES: usize = 25;
/// Maximum neighbors per direction (callers / callees / blast preview).
pub const MAX_EXPLORE_NEIGHBORS: usize = 50;
/// Maximum BFS depth for blast preview.
pub const MAX_EXPLORE_DEPTH: usize = 3;

/// Configuration for [`explore_graph`].
#[derive(Clone, Debug)]
pub struct ExploreOptions<'a> {
    pub query: &'a str,
    pub depth: usize,
    pub max_matches: usize,
    pub max_neighbors: usize,
    pub budget_bytes: usize,
    pub kind_filter: Option<&'a [NodeKind]>,
}

impl<'a> ExploreOptions<'a> {
    pub fn new(query: &'a str) -> Self {
        Self {
            query,
            depth: 1,
            max_matches: 5,
            max_neighbors: 8,
            budget_bytes: DEFAULT_BUDGET_BYTES,
            kind_filter: None,
        }
    }
}

/// One ranked neighbor edge (caller or callee) in a compact explore result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExploreEdge {
    pub id: u32,
    pub name: String,
    pub kind: &'static str,
    pub path: String,
    pub module: String,
    pub fqn: String,
    pub line: u32,
    pub edge: String,
}

/// One node reached at `hop >= 2` in bounded blast preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlastNode {
    pub id: u32,
    pub name: String,
    pub kind: &'static str,
    pub path: String,
    pub module: String,
    pub fqn: String,
    pub hop: u8,
}

/// One ranked match entry produced by [`explore_graph`].
#[derive(Clone, Debug)]
pub struct ExploreMatch {
    pub id: u32,
    pub name: String,
    pub kind: &'static str,
    pub path: String,
    pub module: String,
    pub fqn: String,
    pub line: u32,
    pub score: f64,
    pub match_reason: &'static str,
    pub fan_in: usize,
    pub fan_out: usize,
    pub cyclomatic: u16,
    pub cognitive: u16,
    pub max_loop_depth: u8,
    pub loc: u32,
    pub in_scc: bool,
    pub callers_total: usize,
    pub callees_total: usize,
    pub callers: Vec<ExploreEdge>,
    pub callees: Vec<ExploreEdge>,
    pub blast_count: usize,
    pub blast_preview: Vec<BlastNode>,
}

/// Full deterministic result of [`explore_graph`].
#[derive(Clone, Debug)]
pub struct ExploreResult {
    pub query: String,
    pub depth: usize,
    pub budget_bytes: usize,
    pub wire_bytes: usize,
    pub budget_truncated: bool,
    pub total_candidates: usize,
    pub matches: Vec<ExploreMatch>,
    pub json: String,
}

fn kind_priority(kind: NodeKind) -> u8 {
    match kind {
        NodeKind::Function => 4,
        NodeKind::Type => 3,
        NodeKind::Trait => 3,
        NodeKind::Module => 2,
        NodeKind::File => 1,
    }
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if hb.len() < nb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

fn starts_with_ascii_ci(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    hb.len() >= nb.len() && hb[..nb.len()].eq_ignore_ascii_case(nb)
}

fn ends_with_ascii_ci(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    hb.len() >= nb.len() && hb[hb.len() - nb.len()..].eq_ignore_ascii_case(nb)
}

/// Compute the set of nodes participating in any non-trivial SCC or self-loop
/// using deterministic Tarjan SCC (O(V + E)).
pub fn compute_scc_membership(g: &CodeGraph) -> Vec<bool> {
    let n = g.node_count();
    let mut in_scc = vec![false; n];
    if n == 0 {
        return in_scc;
    }

    // Check self-loops first.
    for (u, slot) in in_scc.iter_mut().enumerate().take(n) {
        for &(_, dst) in g.outgoing(u as u32) {
            if dst as usize == u {
                *slot = true;
            }
        }
    }

    // Iterative Tarjan SCC to avoid stack overflow on large graphs.
    let mut index_counter = 1u32;
    let mut indices = vec![0u32; n];
    let mut lowlink = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();

    for start in 0..n {
        if indices[start] != 0 {
            continue;
        }
        indices[start] = index_counter;
        lowlink[start] = index_counter;
        index_counter += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        call_stack.push((start, 0));

        while let Some((v, next_idx)) = call_stack.last_mut() {
            let v_val = *v;
            let adj = g.outgoing(v_val as u32);
            if *next_idx < adj.len() {
                let w = adj[*next_idx].1 as usize;
                *next_idx += 1;
                if indices[w] == 0 {
                    indices[w] = index_counter;
                    lowlink[w] = index_counter;
                    index_counter += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    call_stack.push((w, 0));
                } else if on_stack[w] && indices[w] < lowlink[v_val] {
                    lowlink[v_val] = indices[w];
                }
            } else {
                let finished = v_val;
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    if lowlink[finished] < lowlink[parent] {
                        lowlink[parent] = lowlink[finished];
                    }
                }
                if lowlink[finished] == indices[finished] {
                    let mut comp = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        comp.push(w);
                        if w == finished {
                            break;
                        }
                    }
                    if comp.len() > 1 {
                        for w in comp {
                            in_scc[w] = true;
                        }
                    }
                }
            }
        }
    }

    in_scc
}

fn is_test_or_example_path(path: &str) -> bool {
    path.contains("/tests/")
        || path.starts_with("tests/")
        || path.contains("/examples/")
        || path.starts_with("examples/")
        || path.ends_with("_tests.rs")
        || path.ends_with("_test.rs")
}

/// Rank candidate nodes deterministically by combining:
/// 1. Fast dictionary path for single-identifier queries (O(unique names/paths),
///    skipping O(V*D) vector scan whenever lexical matches satisfy `max_matches`).
/// 2. IDF-weighted multi-token lexical overlap over `(name, path)` as the
///    primary signal for multi-word queries (immune to 128-dim hash collisions).
/// 3. Bounded cosine semantic tie-breaker / fallback (`<= 0.24`) so random
///    embedding bucket collisions never outrank real exact token matches.
fn rank_candidates(
    g: &CodeGraph,
    query: &str,
    max_matches: usize,
    kind_filter: Option<&[NodeKind]>,
) -> Vec<(u32, f64, &'static str)> {
    let trimmed = query.trim();
    if trimmed.is_empty() || g.node_count() == 0 {
        return Vec::new();
    }

    let q_is_ascii = trimmed.is_ascii();
    let q_lower = if q_is_ascii {
        String::new()
    } else {
        trimmed.to_lowercase()
    };
    let is_multi_word = trimmed.contains(char::is_whitespace);

    let kind_allowed = |k: NodeKind| -> bool {
        match kind_filter {
            None | Some([]) => true,
            Some(list) => list.contains(&k),
        }
    };

    let n_nodes = g.node_count();
    let mut best: BTreeMap<u32, (f64, &'static str)> = BTreeMap::new();

    if !is_multi_word {
        // Fast path: match over unique dictionary strings first, avoiding
        // O(V * |Q|) token scans and O(V * D) vector scans on symbol lookups.
        let exact_code = g.name_dict.code(trimmed);
        let mut name_scores: Vec<(f64, &'static str)> = vec![(0.0, ""); g.name_dict.len()];
        for (code, sym) in g.name_dict.values().iter().enumerate() {
            if exact_code == Some(code as u32) {
                name_scores[code] = (1.00, "exact");
            } else if (q_is_ascii && sym.eq_ignore_ascii_case(trimmed))
                || (!q_is_ascii && sym.to_lowercase() == q_lower)
            {
                name_scores[code] = (0.96, "exact_ci");
            } else if q_is_ascii && starts_with_ascii_ci(sym, trimmed) {
                name_scores[code] = (0.88, "prefix");
            } else if (q_is_ascii && contains_ascii_ci(sym, trimmed))
                || (!q_is_ascii && sym.to_lowercase().contains(&q_lower))
            {
                name_scores[code] = (0.76, "substring");
            }
        }

        let mut path_scores: Vec<(f64, &'static str)> = vec![(0.0, ""); g.path_dict.len()];
        for (code, p) in g.path_dict.values().iter().enumerate() {
            if q_is_ascii && ends_with_ascii_ci(p, trimmed) {
                path_scores[code] = (0.86, "path_suffix");
            } else if (q_is_ascii && contains_ascii_ci(p, trimmed))
                || (!q_is_ascii && p.to_lowercase().contains(&q_lower))
            {
                path_scores[code] = (0.68, "path_substring");
            }
        }

        for (id_usize, node) in g.nodes.iter().enumerate() {
            let id = id_usize as u32;
            if !kind_allowed(g.kind_of(id)) {
                continue;
            }
            let (ns, nr) = name_scores[node.name as usize];
            let (ps, pr) = path_scores[node.path as usize];
            let (score, reason) = if ns >= ps { (ns, nr) } else { (ps, pr) };
            if score > 0.0 {
                let adj = if score < 0.95 && is_test_or_example_path(g.path_of(id)) {
                    score * 0.93
                } else {
                    score
                };
                best.insert(id, (adj, reason));
            }
        }

        if best.len() >= max_matches || best.values().any(|(s, _)| *s >= 0.95) {
            let mut ranked: Vec<(u32, f64, &'static str)> = best
                .into_iter()
                .map(|(id, (score, reason))| (id, score, reason))
                .collect();
            ranked.sort_unstable_by(|a, b| {
                b.1.total_cmp(&a.1)
                    .then_with(|| kind_priority(g.kind_of(b.0)).cmp(&kind_priority(g.kind_of(a.0))))
                    .then_with(|| g.fan_in(b.0).cmp(&g.fan_in(a.0)))
                    .then_with(|| a.0.cmp(&b.0))
            });
            return ranked;
        }
    }

    // Multi-word or fallback path: IDF-weighted lexical overlap over unique
    // dictionary entries + bounded semantic tie-breaker (immune to hash collisions).
    let q_tokens: Vec<String> = {
        let mut set = BTreeSet::new();
        for t in tokenize(trimmed) {
            if t.len() >= 2 {
                set.insert(t);
            }
        }
        set.into_iter().collect()
    };

    if !q_tokens.is_empty() {
        // Precompute bitmasks (up to 64 query tokens) per unique name & path.
        let tok_count = q_tokens.len().min(64);
        let q_toks = &q_tokens[..tok_count];

        let mut name_masks = vec![0u64; g.name_dict.len()];
        for (code, sym) in g.name_dict.values().iter().enumerate() {
            let mut mask = 0u64;
            for (ti, tok) in q_toks.iter().enumerate() {
                if contains_ascii_ci(sym, tok) {
                    mask |= 1u64 << ti;
                }
            }
            name_masks[code] = mask;
        }

        let mut path_masks = vec![0u64; g.path_dict.len()];
        for (code, p) in g.path_dict.values().iter().enumerate() {
            let mut mask = 0u64;
            for (ti, tok) in q_toks.iter().enumerate() {
                if contains_ascii_ci(p, tok) {
                    mask |= 1u64 << ti;
                }
            }
            path_masks[code] = mask;
        }

        let mut dfs = vec![0usize; tok_count];
        for (id_usize, node) in g.nodes.iter().enumerate() {
            if !kind_allowed(g.kind_of(id_usize as u32)) {
                continue;
            }
            let combined = name_masks[node.name as usize] | path_masks[node.path as usize];
            if combined == 0 {
                continue;
            }
            let mut m = combined;
            while m != 0 {
                let ti = m.trailing_zeros() as usize;
                dfs[ti] += 1;
                m &= m - 1;
            }
        }

        let n_f = n_nodes as f64;
        let token_idfs: Vec<f64> = dfs
            .into_iter()
            .map(|df| ((n_f + 1.0) / (df as f64 + 1.0)).ln().max(0.1))
            .collect();
        let total_idf: f64 = token_idfs.iter().sum::<f64>().max(1e-9);

        for (id_usize, node) in g.nodes.iter().enumerate() {
            let id = id_usize as u32;
            if !kind_allowed(g.kind_of(id)) {
                continue;
            }
            let nm = name_masks[node.name as usize];
            let pm = path_masks[node.path as usize];
            let combined = nm | pm;
            if combined == 0 {
                continue;
            }
            let mut matched_idf = 0.0f64;
            let mut name_idf = 0.0f64;
            let mut m = combined;
            while m != 0 {
                let ti = m.trailing_zeros() as usize;
                let w = token_idfs[ti];
                matched_idf += w;
                if (nm & (1u64 << ti)) != 0 {
                    name_idf += w;
                }
                m &= m - 1;
            }
            let coverage = matched_idf / total_idf;
            let name_bonus = (name_idf / total_idf) * 0.16;
            let mut tok_score = 0.30 + 0.54 * coverage + name_bonus;
            if is_test_or_example_path(g.path_of(id)) {
                tok_score *= 0.90;
            }
            best.entry(id)
                .and_modify(|(s, r)| {
                    if tok_score > *s {
                        *s = tok_score;
                        *r = "token_overlap";
                    }
                })
                .or_insert((tok_score, "token_overlap"));
        }
    }

    // Bounded semantic tie-breaker / fallback:
    // - Enhances lexical hits (`+0.08 * cos_sim`, turning `token_overlap` -> `hybrid`).
    // - Pure semantic hits are capped at `<= 0.24` so 128-dim hash collisions
    //   NEVER outrank real lexical token matches (always >= 0.30).
    let q_vec = CodeGraph::embed_text(trimmed);
    let q_norm_sq: f32 = q_vec.iter().map(|v| v * v).sum();
    if q_norm_sq > 0.0 {
        if let Ok(neighbors) = g.nearest(&q_vec, 48, kind_filter) {
            for nb in neighbors {
                let cos_sim = (1.0 - nb.distance).clamp(0.0, 1.0);
                if cos_sim <= 0.15 {
                    continue;
                }
                let pure_sem = 0.08 + 0.16 * cos_sim;
                best.entry(nb.row)
                    .and_modify(|(s, r)| {
                        *s = (*s + 0.08 * cos_sim).min(0.99);
                        if *r == "token_overlap" {
                            *r = "hybrid";
                        }
                    })
                    .or_insert((pure_sem, "semantic"));
            }
        }
    }

    let mut ranked: Vec<(u32, f64, &'static str)> = best
        .into_iter()
        .map(|(id, (score, reason))| (id, score, reason))
        .collect();

    ranked.sort_unstable_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| kind_priority(g.kind_of(b.0)).cmp(&kind_priority(g.kind_of(a.0))))
            .then_with(|| g.fan_in(b.0).cmp(&g.fan_in(a.0)))
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked
}

fn collect_neighbors(
    g: &CodeGraph,
    adj: &[(u32, u32)],
    max_neighbors: usize,
) -> (usize, Vec<ExploreEdge>) {
    let mut sorted: Vec<(u32, u32)> = adj.to_vec();
    sorted.sort_unstable_by(|a, b| {
        g.fan_in(b.1)
            .cmp(&g.fan_in(a.1))
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    let total = sorted.len();
    sorted.truncate(max_neighbors);
    let edges = sorted
        .into_iter()
        .map(|(ek, nid)| ExploreEdge {
            id: nid,
            name: g.name_of(nid).to_string(),
            kind: g.kind_of(nid).as_str(),
            path: g.path_of(nid).to_string(),
            module: g.module_of(nid),
            fqn: g.fqn_of(nid),
            line: g.line_of(nid),
            edge: g.edge_kind_name(ek).to_string(),
        })
        .collect();
    (total, edges)
}

fn bounded_blast(
    g: &CodeGraph,
    seed: u32,
    depth: usize,
    max_preview: usize,
) -> (usize, Vec<BlastNode>) {
    if depth < 2 {
        return (0, Vec::new());
    }
    let mut visited = vec![false; g.node_count()];
    let mut q = VecDeque::new();
    visited[seed as usize] = true;
    q.push_back((seed, 0u8));

    let mut multi_hop: Vec<(u8, u32)> = Vec::new();
    while let Some((cur, d)) = q.pop_front() {
        if d as usize >= depth {
            continue;
        }
        let next_d = d + 1;
        for &(_, nbr) in g.incoming(cur).iter().chain(g.outgoing(cur).iter()) {
            if !visited[nbr as usize] {
                visited[nbr as usize] = true;
                if next_d >= 2 {
                    multi_hop.push((next_d, nbr));
                }
                q.push_back((nbr, next_d));
            }
        }
    }

    multi_hop.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| g.fan_in(b.1).cmp(&g.fan_in(a.1)))
            .then_with(|| a.1.cmp(&b.1))
    });
    let total = multi_hop.len();
    multi_hop.truncate(max_preview);
    let preview = multi_hop
        .into_iter()
        .map(|(hop, id)| BlastNode {
            id,
            name: g.name_of(id).to_string(),
            kind: g.kind_of(id).as_str(),
            path: g.path_of(id).to_string(),
            module: g.module_of(id),
            fqn: g.fqn_of(id),
            hop,
        })
        .collect();
    (total, preview)
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn serialize_edges(out: &mut String, edges: &[ExploreEdge]) {
    out.push('[');
    for (i, e) in edges.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{{\"id\":{},\"name\":", e.id);
        push_json_str(out, &e.name);
        out.push_str(",\"kind\":");
        push_json_str(out, e.kind);
        out.push_str(",\"path\":");
        push_json_str(out, &e.path);
        out.push_str(",\"module\":");
        push_json_str(out, &e.module);
        out.push_str(",\"fqn\":");
        push_json_str(out, &e.fqn);
        if e.line > 0 {
            let _ = write!(out, ",\"line\":{}", e.line);
        }
        out.push_str(",\"edge\":");
        push_json_str(out, &e.edge);
        out.push('}');
    }
    out.push(']');
}

fn serialize_match(m: &ExploreMatch) -> String {
    let mut out = String::with_capacity(256);
    let _ = write!(out, "{{\"id\":{},\"name\":", m.id);
    push_json_str(&mut out, &m.name);
    out.push_str(",\"kind\":");
    push_json_str(&mut out, m.kind);
    out.push_str(",\"path\":");
    push_json_str(&mut out, &m.path);
    out.push_str(",\"module\":");
    push_json_str(&mut out, &m.module);
    out.push_str(",\"fqn\":");
    push_json_str(&mut out, &m.fqn);
    if m.line > 0 {
        let _ = write!(out, ",\"line\":{}", m.line);
    }
    let _ = write!(out, ",\"score\":{:.4},\"reason\":", m.score);
    push_json_str(&mut out, m.match_reason);
    let _ = write!(
        out,
        ",\"fan_in\":{},\"fan_out\":{},\"in_scc\":{}",
        m.fan_in, m.fan_out, m.in_scc
    );
    if m.kind == "function" {
        let _ = write!(
            out,
            ",\"complexity\":{{\"cyc\":{},\"cog\":{},\"loops\":{},\"loc\":{}}}",
            m.cyclomatic, m.cognitive, m.max_loop_depth, m.loc
        );
    }
    let _ = write!(out, ",\"callers_total\":{},\"callers\":", m.callers_total);
    serialize_edges(&mut out, &m.callers);
    let _ = write!(out, ",\"callees_total\":{},\"callees\":", m.callees_total);
    serialize_edges(&mut out, &m.callees);
    if m.blast_count > 0 {
        let _ = write!(
            out,
            ",\"blast_2hop_count\":{},\"blast_preview\":[",
            m.blast_count
        );
        for (i, bn) in m.blast_preview.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{{\"id\":{},\"name\":", bn.id);
            push_json_str(&mut out, &bn.name);
            out.push_str(",\"kind\":");
            push_json_str(&mut out, bn.kind);
            out.push_str(",\"path\":");
            push_json_str(&mut out, &bn.path);
            out.push_str(",\"module\":");
            push_json_str(&mut out, &bn.module);
            out.push_str(",\"fqn\":");
            push_json_str(&mut out, &bn.fqn);
            let _ = write!(out, ",\"hop\":{}}}", bn.hop);
        }
        out.push(']');
    }
    out.push('}');
    out
}

/// Run unified, compact, deterministic code-graph exploration with strict
/// `budget_bytes` enforcement (issue #302).
///
/// If `scc_membership` is `Some`, reuses precomputed SCC flags; otherwise
/// computes them in O(V + E) via [`compute_scc_membership`].
pub fn explore_graph(
    g: &CodeGraph,
    opts: &ExploreOptions<'_>,
    scc_membership: Option<&[bool]>,
) -> ExploreResult {
    let depth = opts.depth.clamp(1, MAX_EXPLORE_DEPTH);
    let max_matches = opts.max_matches.clamp(1, MAX_EXPLORE_MATCHES);
    let max_neighbors = opts.max_neighbors.min(MAX_EXPLORE_NEIGHBORS);
    let budget_bytes = opts.budget_bytes.clamp(MIN_BUDGET_BYTES, MAX_BUDGET_BYTES);

    let ranked = rank_candidates(g, opts.query, max_matches, opts.kind_filter);
    let total_candidates = ranked.len();
    let owned_scc;
    let scc_flags: &[bool] = match scc_membership {
        Some(slice) if slice.len() == g.node_count() => slice,
        _ => {
            owned_scc = compute_scc_membership(g);
            &owned_scc
        }
    };

    // Reserve conservative envelope headroom so final JSON strictly obeys budget_bytes.
    let envelope_overhead = 220 + opts.query.len();
    let mut kept_matches: Vec<ExploreMatch> = Vec::new();
    let mut kept_json_items: Vec<String> = Vec::new();
    let mut used_bytes = envelope_overhead;
    let mut budget_truncated = false;

    for &(id, score, reason) in ranked.iter().take(max_matches) {
        let (callers_total, callers) = collect_neighbors(g, g.incoming(id), max_neighbors);
        let (callees_total, callees) = collect_neighbors(g, g.outgoing(id), max_neighbors);
        let (blast_count, blast_preview) = bounded_blast(g, id, depth, max_neighbors);
        let c = g.complexity_of(id);
        let mut item = ExploreMatch {
            id,
            name: g.name_of(id).to_string(),
            kind: g.kind_of(id).as_str(),
            path: g.path_of(id).to_string(),
            module: g.module_of(id),
            fqn: g.fqn_of(id),
            line: g.line_of(id),
            score,
            match_reason: reason,
            fan_in: g.fan_in(id),
            fan_out: g.fan_out(id),
            cyclomatic: c.cyclomatic,
            cognitive: c.cognitive,
            max_loop_depth: c.max_loop_depth,
            loc: c.loc,
            in_scc: scc_flags[id as usize],
            callers_total,
            callees_total,
            callers,
            callees,
            blast_count,
            blast_preview,
        };

        let mut encoded = serialize_match(&item);
        let sep = usize::from(!kept_json_items.is_empty());
        if used_bytes + sep + encoded.len() > budget_bytes {
            // If this is the first match or trimming neighbors lets it fit, shrink neighbors first.
            if kept_json_items.is_empty() {
                while (!item.callers.is_empty()
                    || !item.callees.is_empty()
                    || !item.blast_preview.is_empty())
                    && used_bytes + encoded.len() > budget_bytes
                {
                    if item.blast_preview.len() > 2 {
                        item.blast_preview.truncate(item.blast_preview.len() / 2);
                    } else if !item.blast_preview.is_empty() {
                        item.blast_preview.clear();
                    } else if item.callers.len() >= item.callees.len() && !item.callers.is_empty() {
                        item.callers.pop();
                    } else if !item.callees.is_empty() {
                        item.callees.pop();
                    }
                    encoded = serialize_match(&item);
                }
                budget_truncated = true;
                used_bytes += encoded.len();
                kept_json_items.push(encoded);
                kept_matches.push(item);
                break;
            }
            budget_truncated = true;
            break;
        }
        used_bytes += sep + encoded.len();
        kept_json_items.push(encoded);
        kept_matches.push(item);
    }

    let mut json = String::with_capacity(used_bytes + 64);
    json.push_str("{\"query\":");
    push_json_str(&mut json, opts.query);
    let _ = write!(
        json,
        ",\"depth\":{},\"total_candidates\":{},\"returned\":{},\"budget_bytes\":{},\"budget_truncated\":{},\"matches\":[",
        depth,
        total_candidates,
        kept_matches.len(),
        budget_bytes,
        budget_truncated
    );
    for (i, item_json) in kept_json_items.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(item_json);
    }
    json.push_str("]}");
    let wire_bytes = json.len();

    ExploreResult {
        query: opts.query.to_string(),
        depth,
        budget_bytes,
        wire_bytes,
        budget_truncated,
        total_candidates,
        matches: kept_matches,
        json,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest_rust_files;

    #[test]
    fn explore_ranks_exact_and_returns_callers_callees_and_budget() {
        let files = vec![
            (
                "src/core.rs".to_string(),
                "pub fn compute_hash(x: u64) -> u64 { x.wrapping_mul(31) }\n".to_string(),
            ),
            (
                "src/service.rs".to_string(),
                "use crate::core::compute_hash;\npub fn process_batch(v: u64) -> u64 { compute_hash(v) }\n"
                    .to_string(),
            ),
            (
                "src/api.rs".to_string(),
                "use crate::service::process_batch;\npub fn handle_req(v: u64) -> u64 { process_batch(v) }\n"
                    .to_string(),
            ),
        ];
        let g = ingest_rust_files(&files);
        let mut opts = ExploreOptions::new("compute_hash");
        opts.depth = 2;
        opts.budget_bytes = 4096;
        let res = explore_graph(&g, &opts, None);

        assert!(!res.matches.is_empty());
        assert_eq!(res.matches[0].name, "compute_hash");
        assert_eq!(res.matches[0].module, "src");
        assert_eq!(res.matches[0].fqn, "src::core::compute_hash");
        assert_eq!(res.matches[0].match_reason, "exact");
        assert!(res.matches[0]
            .callers
            .iter()
            .any(|c| c.name == "process_batch" && c.fqn == "src::service::process_batch"));
        assert!(res.matches[0].blast_count >= 1);
        assert!(res.wire_bytes <= opts.budget_bytes);

        // Determinism: running twice produces byte-identical JSON.
        let res2 = explore_graph(&g, &opts, None);
        assert_eq!(res.json, res2.json);
    }

    #[test]
    fn explore_enforces_tight_byte_budget() {
        let mut files = Vec::new();
        for i in 0..30 {
            files.push((
                format!("src/m{i}.rs"),
                format!("pub fn helper_{i}(x: i32) -> i32 {{ x + {i} }}\n"),
            ));
        }
        let g = ingest_rust_files(&files);
        let mut opts = ExploreOptions::new("helper");
        opts.max_matches = 25;
        opts.budget_bytes = 600;
        let res = explore_graph(&g, &opts, None);
        assert!(res.budget_truncated, "tight budget must truncate cleanly");
        assert!(
            res.wire_bytes <= opts.budget_bytes,
            "wire_bytes {} exceeded budget {}",
            res.wire_bytes,
            opts.budget_bytes
        );
        assert!(
            !res.matches.is_empty(),
            "at least top match must be returned"
        );
    }
}
