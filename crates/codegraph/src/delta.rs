//! ARCADE report delta — issue #108 P4b.
//!
//! Given two [`Report`]s (base and head — typically two
//! commits of the same repo), emit ONLY what changed:
//! summary counters that moved, added/removed nodes, fan-in /
//! fan-out movers, coupling changes, module stat changes, and
//! added/removed SCCs / self-loops.
//!
//! Identity discipline: node ids are ingest-local (they shift
//! when files are added), so nodes are identified across
//! reports by `path::name` (plus kind for disambiguation in
//! the fan table internals). SCCs — stored as id sets in a
//! report — are compared as sorted name sets resolved through
//! each report's own fan table. Everything emitted is sorted
//! canonically; the same pair of reports always produces the
//! same bytes.
//!
//! Big O: O(V + E_report) hash-map work over the two reports'
//! tables — the delta never touches the graphs themselves.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::arcade::{esc, CouplingEntry, ModuleStats, NodeFan, Report};

/// Identity of a node across reports.
fn ident(f: &NodeFan) -> String {
    format!("{}::{}", f.path, f.name)
}

fn fan_map(r: &Report) -> HashMap<String, &NodeFan> {
    r.node_fans.iter().map(|f| (ident(f), f)).collect()
}

/// Resolve an SCC's member ids to sorted identity strings via
/// the report's own fan table.
fn scc_names(r: &Report, nodes: &[u32]) -> Vec<String> {
    let by_id: HashMap<u32, &NodeFan> = r.node_fans.iter().map(|f| (f.node, f)).collect();
    let mut names: Vec<String> = nodes
        .iter()
        .filter_map(|id| by_id.get(id).map(|f| ident(f)))
        .collect();
    names.sort();
    names
}

fn push_str_field(out: &mut String, key: &str, val: &str) {
    esc(key, out);
    out.push(':');
    esc(val, out);
}

fn push_usize_pair(out: &mut String, key: &str, base: usize, head: usize, first: &mut bool) {
    if base == head {
        return;
    }
    if !*first {
        out.push(',');
    }
    *first = false;
    esc(key, out);
    out.push_str(&format!(":{{\"base\":{base},\"head\":{head}}}"));
}

/// Compute the delta JSON between `base` and `head` reports.
/// Only changed metrics are emitted; an unchanged pair yields
/// `"changed":false` with empty sections.
pub fn delta_json(base: &Report, head: &Report) -> String {
    let mut out = String::with_capacity(4096);
    out.push_str("{\n\"summary\":{");
    let mut first = true;
    push_usize_pair(
        &mut out,
        "nodes",
        base.summary.nodes,
        head.summary.nodes,
        &mut first,
    );
    push_usize_pair(
        &mut out,
        "edges",
        base.summary.edges,
        head.summary.edges,
        &mut first,
    );
    push_usize_pair(
        &mut out,
        "modules",
        base.summary.modules,
        head.summary.modules,
        &mut first,
    );
    push_usize_pair(
        &mut out,
        "scc_count",
        base.summary.scc_count,
        head.summary.scc_count,
        &mut first,
    );
    push_usize_pair(
        &mut out,
        "self_loop_count",
        base.summary.self_loop_count,
        head.summary.self_loop_count,
        &mut first,
    );
    out.push('}');

    // --- nodes added / removed
    let bf = fan_map(base);
    let hf = fan_map(head);
    let added: Vec<&String> = hf.keys().filter(|k| !bf.contains_key(*k)).collect();
    let removed: Vec<&String> = bf.keys().filter(|k| !hf.contains_key(*k)).collect();
    let mut added: Vec<&String> = added;
    let mut removed: Vec<&String> = removed;
    added.sort();
    removed.sort();
    out.push_str(",\n\"nodes\":{\"added\":[");
    for (i, n) in added.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        esc(n, &mut out);
    }
    out.push_str("],\"removed\":[");
    for (i, n) in removed.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        esc(n, &mut out);
    }
    out.push_str("],\"added_symbols\":[");
    for (i, n) in added.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let f = hf[n.as_str()];
        out.push('{');
        push_str_field(&mut out, "module", &f.module);
        out.push(',');
        push_str_field(&mut out, "fqn", &f.fqn);
        out.push('}');
    }
    out.push_str("],\"removed_symbols\":[");
    for (i, n) in removed.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let f = bf[n.as_str()];
        out.push('{');
        push_str_field(&mut out, "module", &f.module);
        out.push(',');
        push_str_field(&mut out, "fqn", &f.fqn);
        out.push('}');
    }
    out.push_str("]}");

    // --- fan movers (present in both, fan changed)
    let mut movers: Vec<(&String, &NodeFan, &NodeFan)> = Vec::new();
    for (k, b) in &bf {
        if let Some(h) = hf.get(k.as_str()) {
            if b.fan_in != h.fan_in || b.fan_out != h.fan_out {
                movers.push((k, b, h));
            }
        }
    }
    movers.sort_by(|a, b| {
        let da = a.1.fan_in.abs_diff(a.2.fan_in) + a.1.fan_out.abs_diff(a.2.fan_out);
        let db = b.1.fan_in.abs_diff(b.2.fan_in) + b.1.fan_out.abs_diff(b.2.fan_out);
        db.cmp(&da).then(a.0.cmp(b.0))
    });
    let mover_total = movers.len();
    movers.truncate(100);
    out.push_str(",\n\"fan_movers\":[");
    for (i, (name, b, h)) in movers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('{');
        push_str_field(&mut out, "node", name);
        out.push(',');
        push_str_field(&mut out, "module", &h.module);
        out.push(',');
        push_str_field(&mut out, "fqn", &h.fqn);
        out.push_str(&format!(
            ",\"fan_in\":{{\"base\":{},\"head\":{}}},\"fan_out\":{{\"base\":{},\"head\":{}}}}}",
            b.fan_in, h.fan_in, b.fan_out, h.fan_out
        ));
    }
    out.push_str(&format!("],\n\"fan_movers_total\":{mover_total}"));

    // --- complexity movers (functions present in both whose complexity changed)
    let mut comp_movers: Vec<(&String, &NodeFan, &NodeFan, bool)> = Vec::new();
    for (k, b) in &bf {
        if let Some(h) = hf.get(k.as_str()) {
            if b.kind == "function"
                && h.kind == "function"
                && (b.cyclomatic != h.cyclomatic
                    || b.cognitive != h.cognitive
                    || b.max_loop_depth != h.max_loop_depth
                    || b.loc != h.loc)
            {
                let regression = h.max_loop_depth > b.max_loop_depth
                    || h.cyclomatic > b.cyclomatic
                    || h.cognitive > b.cognitive;
                comp_movers.push((k, b, h, regression));
            }
        }
    }
    let comp_impact = |b: &NodeFan, h: &NodeFan| -> usize {
        let hub = h.fan_in.max(b.fan_in) + 1;
        let dl = b.max_loop_depth.abs_diff(h.max_loop_depth) as usize * 8;
        let dc = b.cyclomatic.abs_diff(h.cyclomatic) as usize;
        let dg = b.cognitive.abs_diff(h.cognitive) as usize;
        hub * (dl + dc + dg)
    };
    comp_movers.sort_by(|a, b| {
        b.3.cmp(&a.3)
            .then_with(|| comp_impact(b.1, b.2).cmp(&comp_impact(a.1, a.2)))
            .then_with(|| b.1.loc.abs_diff(b.2.loc).cmp(&a.1.loc.abs_diff(a.2.loc)))
            .then(a.0.cmp(b.0))
    });
    let comp_total = comp_movers.len();
    comp_movers.truncate(100);
    out.push_str(",\n\"complexity_movers\":[");
    for (i, (name, b, h, regression)) in comp_movers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('{');
        push_str_field(&mut out, "node", name);
        out.push(',');
        push_str_field(&mut out, "module", &h.module);
        out.push(',');
        push_str_field(&mut out, "fqn", &h.fqn);
        out.push_str(&format!(
            ",\"fan_in\":{},\"regression\":{},\"cyclomatic\":{{\"base\":{},\"head\":{}}},\"cognitive\":{{\"base\":{},\"head\":{}}},\"max_loop_depth\":{{\"base\":{},\"head\":{}}},\"loc\":{{\"base\":{},\"head\":{}}}}}",
            h.fan_in,
            regression,
            b.cyclomatic,
            h.cyclomatic,
            b.cognitive,
            h.cognitive,
            b.max_loop_depth,
            h.max_loop_depth,
            b.loc,
            h.loc
        ));
    }
    out.push_str(&format!("],\n\"complexity_movers_total\":{comp_total}"));

    // --- coupling changes
    fn cmap(r: &Report) -> BTreeMap<(String, String), &CouplingEntry> {
        r.coupling
            .iter()
            .map(|c| ((c.from.clone(), c.to.clone()), c))
            .collect()
    }
    let (bc, hc) = (cmap(base), cmap(head));
    let pairs: BTreeSet<&(String, String)> = bc.keys().chain(hc.keys()).collect();
    out.push_str(",\n\"coupling_changes\":[");
    let mut ci = 0;
    for pair in pairs {
        let b = bc.get(pair).map(|c| c.total).unwrap_or(0);
        let h = hc.get(pair).map(|c| c.total).unwrap_or(0);
        if b == h {
            continue;
        }
        if ci > 0 {
            out.push(',');
        }
        ci += 1;
        out.push('{');
        push_str_field(&mut out, "from", &pair.0);
        out.push(',');
        push_str_field(&mut out, "to", &pair.1);
        out.push_str(&format!(",\"total\":{{\"base\":{b},\"head\":{h}}}}}"));
    }
    out.push(']');

    // --- module changes
    fn mmap(r: &Report) -> BTreeMap<String, &ModuleStats> {
        r.modules.iter().map(|m| (m.module.clone(), m)).collect()
    }
    let (bm, hm) = (mmap(base), mmap(head));
    let mods: BTreeSet<&String> = bm.keys().chain(hm.keys()).collect();
    out.push_str(",\n\"module_changes\":[");
    let mut mi = 0;
    for name in mods {
        let b = bm.get(name);
        let h = hm.get(name);
        let changed = match (b, h) {
            (Some(b), Some(h)) => {
                b.nodes != h.nodes
                    || b.afferent != h.afferent
                    || b.efferent != h.efferent
                    || b.instability != h.instability
            }
            _ => true,
        };
        if !changed {
            continue;
        }
        if mi > 0 {
            out.push(',');
        }
        mi += 1;
        out.push('{');
        push_str_field(&mut out, "module", name);
        let get =
            |m: Option<&&ModuleStats>, f: fn(&ModuleStats) -> usize| m.map(|m| f(m)).unwrap_or(0);
        out.push_str(&format!(
            ",\"nodes\":{{\"base\":{},\"head\":{}}},\"afferent\":{{\"base\":{},\"head\":{}}},\"efferent\":{{\"base\":{},\"head\":{}}},\"instability\":{{\"base\":{:.4},\"head\":{:.4}}}}}",
            get(b, |m| m.nodes),
            get(h, |m| m.nodes),
            get(b, |m| m.afferent),
            get(h, |m| m.afferent),
            get(b, |m| m.efferent),
            get(h, |m| m.efferent),
            b.map(|m| m.instability).unwrap_or(0.0),
            h.map(|m| m.instability).unwrap_or(0.0),
        ));
    }
    out.push(']');

    // --- SCC changes (as name sets)
    let bsccs: BTreeSet<Vec<String>> = base
        .sccs
        .iter()
        .map(|s| scc_names(base, &s.nodes))
        .collect();
    let hsccs: BTreeSet<Vec<String>> = head
        .sccs
        .iter()
        .map(|s| scc_names(head, &s.nodes))
        .collect();
    let push_scc_list = |out: &mut String, sets: &BTreeSet<Vec<String>>| {
        for (i, set) in sets.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('[');
            for (j, n) in set.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                esc(n, out);
            }
            out.push(']');
        }
    };
    out.push_str(",\n\"sccs\":{\"added\":[");
    push_scc_list(&mut out, &hsccs.difference(&bsccs).cloned().collect());
    out.push_str("],\"removed\":[");
    push_scc_list(&mut out, &bsccs.difference(&hsccs).cloned().collect());
    out.push_str("]}");

    // --- self-loop changes (by identity + canonical (module, fqn) symbols)
    let loop_names = |r: &Report| -> BTreeSet<String> {
        let by_id: HashMap<u32, &NodeFan> = r.node_fans.iter().map(|f| (f.node, f)).collect();
        r.self_loops
            .iter()
            .filter_map(|id| by_id.get(id).map(|f| ident(f)))
            .collect()
    };
    let (bl, hl) = (loop_names(base), loop_names(head));
    let loop_added: Vec<&String> = hl.difference(&bl).collect();
    let loop_removed: Vec<&String> = bl.difference(&hl).collect();
    out.push_str(",\n\"self_loops\":{\"added\":[");
    for (i, n) in loop_added.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        esc(n, &mut out);
    }
    out.push_str("],\"removed\":[");
    for (i, n) in loop_removed.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        esc(n, &mut out);
    }
    out.push_str("],\"added_symbols\":[");
    for (i, n) in loop_added.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let f = hf[n.as_str()];
        out.push('{');
        push_str_field(&mut out, "module", &f.module);
        out.push(',');
        push_str_field(&mut out, "fqn", &f.fqn);
        out.push('}');
    }
    out.push_str("],\"removed_symbols\":[");
    for (i, n) in loop_removed.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let f = bf[n.as_str()];
        out.push('{');
        push_str_field(&mut out, "module", &f.module);
        out.push(',');
        push_str_field(&mut out, "fqn", &f.fqn);
        out.push('}');
    }
    out.push_str("]}");

    let changed = base != head;
    out.push_str(&format!(",\n\"changed\":{changed}\n}}\n"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest_ts::ingest_ts_dir;
    use crate::{build_report, ingest_dir};
    use std::fs;

    fn write_pair(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base_dir =
            std::env::temp_dir().join(format!("rulite-delta-base-{}-{tag}", std::process::id()));
        let head_dir =
            std::env::temp_dir().join(format!("rulite-delta-head-{}-{tag}", std::process::id()));
        for d in [&base_dir, &head_dir] {
            let _ = fs::remove_dir_all(d);
            fs::create_dir_all(d).unwrap();
        }
        // base: a <-> b cycle (SCC), c alone
        fs::write(
            base_dir.join("x.rs"),
            "pub fn a() {\n    b();\n}\npub fn b() {\n    a();\n}\npub fn c() {\n}\n",
        )
        .unwrap();
        // head: cycle broken (b no longer calls a), c now calls a,
        // new node d added
        fs::write(
            head_dir.join("x.rs"),
            "pub fn a() {\n    b();\n}\npub fn b() {\n}\npub fn c() {\n    a();\n}\npub fn d() {\n    c();\n}\n",
        )
        .unwrap();
        (base_dir, head_dir)
    }

    #[test]
    fn delta_on_fixture_pair() {
        let (bd, hd) = write_pair("main");
        let base = build_report(&ingest_dir(&bd).unwrap());
        let head = build_report(&ingest_dir(&hd).unwrap());
        let d = delta_json(&base, &head);

        // The a<->b SCC exists in base and is gone in head.
        assert!(
            d.contains("\"sccs\":{\"added\":[]"),
            "no SCC should be added: {d}"
        );
        assert!(
            d.contains("x.rs::a"),
            "removed SCC must name its members: {d}"
        );
        // d is an added node (with canonical module + fqn).
        assert!(d.contains("\"added\":[\"x.rs::d\"]"), "added node: {d}");
        assert!(
            d.contains("\"added_symbols\":[{\"module\":\"x.rs\",\"fqn\":\"x.rs::x::d\"}]"),
            "added_symbols: {d}"
        );
        // c's fan-out changed 0 -> 1; it must be a mover with module + fqn.
        assert!(
            d.contains("\"node\":\"x.rs::c\",\"module\":\"x.rs\",\"fqn\":\"x.rs::x::c\""),
            "fan mover c: {d}"
        );
        assert!(d.contains("\"changed\":true"), "{d}");
        // Determinism.
        assert_eq!(d, delta_json(&base, &head));
        // Identity: delta of a report with itself is empty.
        let same = delta_json(&base, &base);
        assert!(same.contains("\"changed\":false"), "{same}");
        assert!(same.contains("\"fan_movers_total\":0"), "{same}");
        let _ = fs::remove_dir_all(&bd);
        let _ = fs::remove_dir_all(&hd);
    }

    #[test]
    fn delta_works_on_ts_graphs_too() {
        // The delta is frontend-agnostic: two TS ingests of the
        // same tree give an empty delta.
        let dir = std::env::temp_dir().join(format!("rulite-delta-ts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("m.ts"),
            "export function f(): void {\n    g();\n}\nfunction g(): void {\n}\n",
        )
        .unwrap();
        let r = build_report(&ingest_ts_dir(&dir).unwrap());
        let d = delta_json(&r, &r);
        assert!(d.contains("\"changed\":false"), "{d}");
        assert!(d.contains("\"complexity_movers_total\":0"), "{d}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delta_complexity_movers_flags_regressions_on_high_fan_in_hubs() {
        let base_src = r#"
pub fn leaf_fn() -> i32 { 1 }
pub fn hub_fn() -> i32 { 2 }
pub fn c1() -> i32 { hub_fn() + leaf_fn() }
pub fn c2() -> i32 { hub_fn() }
pub fn c3() -> i32 { hub_fn() }
"#;
        let head_src = r#"
pub fn leaf_fn() -> i32 {
    for i in 0..3 {
        if i > 1 { return i; }
    }
    0
}
pub fn hub_fn() -> i32 {
    let mut s = 0;
    for i in 0..5 {
        for j in 0..5 {
            if i == j { s += 1; }
        }
    }
    s
}
pub fn c1() -> i32 { hub_fn() + leaf_fn() }
pub fn c2() -> i32 { hub_fn() }
pub fn c3() -> i32 { hub_fn() }
"#;
        let base = build_report(&crate::ingest_rust_files(&[(
            "m.rs".into(),
            base_src.into(),
        )]));
        let head = build_report(&crate::ingest_rust_files(&[(
            "m.rs".into(),
            head_src.into(),
        )]));
        let d = delta_json(&base, &head);
        assert!(d.contains("\"changed\":true"), "{d}");
        assert!(d.contains("\"complexity_movers_total\":2"), "{d}");
        assert!(d.contains("\"regression\":true"), "{d}");
        let hub_pos = d.find("\"node\":\"m.rs::hub_fn\"").expect("hub_fn mover");
        let leaf_pos = d.find("\"node\":\"m.rs::leaf_fn\"").expect("leaf_fn mover");
        assert!(
            hub_pos < leaf_pos,
            "higher fan_in nested-loop hub regression must rank before leaf regression: {d}"
        );
    }
}
