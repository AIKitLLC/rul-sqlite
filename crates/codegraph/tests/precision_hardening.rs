//! Heavy adversarial, scale, and Cargo-DAG soundness test suite for `rulite-codegraph`.
//!
//! Guards the precision, lexical hygiene, Cargo workspace boundary enforcement,
//! determinism, and Rul-vs-Oracle exactness invariants established by dogfooding
//! `rulite-codegraph` on `AIKitLLC/rul-sqlite`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use rulite_codegraph::atlas_export::{
    export_atlas_bundle, ingest_dir_for_lang, ingest_memory_files,
};
use rulite_codegraph::metrics::compute_metrics;
use rulite_codegraph::recover::{recover, RecoveryAlgorithm};
use rulite_codegraph::rul_host::{build_report_rul, RulHost};
use rulite_codegraph::smells::{detect_smells, SmellKind};
use rulite_codegraph::{build_report, ingest_dir, ingest_rust_files, EdgeKind, NodeKind};

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rulite-cg-hardening-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(root: &Path, rel: &str, body: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, body).unwrap();
}

fn parse_workspace_cargo_deps(crates_dir: &Path) -> BTreeMap<String, BTreeSet<String>> {
    let mut ws_pkg_to_dir: BTreeMap<String, String> = BTreeMap::new();
    if let Some(root_manifest) = crates_dir.parent().map(|p| p.join("Cargo.toml")) {
        if let Ok(root_text) = fs::read_to_string(root_manifest) {
            let mut in_ws_deps = false;
            for line in root_text.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') {
                    in_ws_deps = trimmed == "[workspace.dependencies]";
                    continue;
                }
                if !in_ws_deps {
                    continue;
                }
                if let Some((pkg, rhs)) = trimmed.split_once('=') {
                    if let Some(idx) = rhs.find("path = \"crates/") {
                        let rest = &rhs[idx + "path = \"crates/".len()..];
                        if let Some(end) = rest.find('"') {
                            ws_pkg_to_dir.insert(pkg.trim().to_string(), rest[..end].to_string());
                        }
                    }
                }
            }
        }
    }
    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for entry in fs::read_dir(crates_dir).unwrap() {
        let path = entry.unwrap().path();
        if !path.is_dir() {
            continue;
        }
        let manifest = path.join("Cargo.toml");
        if !manifest.exists() {
            continue;
        }
        let crate_dir = path.file_name().unwrap().to_string_lossy().to_string();
        let text = fs::read_to_string(&manifest).unwrap();
        let mut deps = BTreeSet::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if let Some(idx) = trimmed.find("path = \"../") {
                let rest = &trimmed[idx + "path = \"../".len()..];
                if let Some(end) = rest.find('"') {
                    deps.insert(rest[..end].to_string());
                }
            } else if let Some((pkg, rhs)) = trimmed.split_once('=') {
                if rhs.contains("workspace = true") {
                    if let Some(dir) = ws_pkg_to_dir.get(pkg.trim()) {
                        deps.insert(dir.clone());
                    }
                }
            }
        }
        map.insert(crate_dir, deps);
    }
    map
}

#[test]
fn dogfood_rul_sqlite_cargo_dag_zero_phantom_edges_and_zero_fake_traits() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let crates_dir = repo_root.join("crates");
    let cargo_deps = parse_workspace_cargo_deps(&crates_dir);
    assert!(cargo_deps.len() >= 14, "expected all workspace crates");

    let g = ingest_dir(&crates_dir).unwrap();
    let rep = build_report(&g);

    // 1. ZERO phantom cross-crate edges relative to Cargo.toml.
    let mut phantom_pairs = Vec::new();
    for c in &rep.coupling {
        if c.from == c.to {
            continue;
        }
        let allowed = cargo_deps
            .get(&c.from)
            .is_some_and(|deps| deps.contains(&c.to));
        if !allowed {
            phantom_pairs.push((c.from.clone(), c.to.clone(), c.total));
        }
    }
    assert!(
        phantom_pairs.is_empty(),
        "found illegal cross-crate edges contradicting Cargo.toml: {phantom_pairs:?}"
    );

    // 2. ZERO multi-node SCCs, ZERO crate-level cycles; any self-loops must be
    // genuine direct self-recursive functions (never files/types/modules).
    assert!(
        rep.sccs.is_empty(),
        "expected 0 node-level SCCs on rul-sqlite/crates, got {:?}",
        rep.sccs
    );
    for &sl in &rep.self_loops {
        assert_eq!(
            g.kind_of(sl),
            NodeKind::Function,
            "non-function self-loop detected: {} ({})",
            g.name_of(sl),
            g.path_of(sl)
        );
    }

    let pkg_arch = recover(&g, RecoveryAlgorithm::Pkg, None);
    let pkg_smells = detect_smells(&pkg_arch, &g);
    let pkg_metrics = compute_metrics(&pkg_arch, &g, &pkg_smells);
    assert_eq!(
        pkg_metrics.two_way_pair_ratio, 0.0,
        "Cargo workspace DAG cannot have bidirectional crate pairs"
    );
    assert!(
        !pkg_smells
            .iter()
            .any(|s| s.kind == SmellKind::DependencyCycle),
        "Cargo workspace DAG cannot have crate dependency cycles: {pkg_smells:?}"
    );

    // 3. Foundation crates have efferent == 0 (I == 0.0); leaf crates have afferent == 0 (I == 1.0).
    let mod_map: BTreeMap<&str, _> = rep.modules.iter().map(|m| (m.module.as_str(), m)).collect();
    for base in ["columns", "frames", "kernels"] {
        let m = mod_map[base];
        assert_eq!(
            m.efferent, 0,
            "foundation crate `{base}` must have 0 efferent edges"
        );
        assert_eq!(m.instability, 0.0);
    }
    for leaf in ["bench", "mcp", "test-xray", "vec"] {
        let m = mod_map[leaf];
        assert_eq!(
            m.afferent, 0,
            "leaf crate `{leaf}` must have 0 afferent edges"
        );
        assert_eq!(m.instability, 1.0);
    }

    // 4. ZERO false-positive Trait nodes leaked from strings/comments/tests.
    let trait_names: Vec<&str> = (0..g.node_count() as u32)
        .filter(|&n| g.kind_of(n) == NodeKind::Trait)
        .map(|n| g.name_of(n))
        .collect();
    for bogus in ["HasAudit", "Speak", "trimmed"] {
        assert!(
            !trait_names.contains(&bogus),
            "false-positive trait `{bogus}` leaked into production graph: {trait_names:?}"
        );
    }

    // 5. Repo-root ingest surfaces `#[path = "..."]` imports from `wasm/src/lib.rs` to `rul-adapter` & `kernels`.
    let g_root = ingest_dir(&repo_root).unwrap();
    let rep_root = build_report(&g_root);
    assert!(
        rep_root.coupling.iter().any(|c| c.from == "wasm"
            && c.to == "rul-adapter"
            && c.by_kind[EdgeKind::Imports as usize] >= 1),
        "expected #[path] import edge wasm -> rul-adapter (guards #250)"
    );
    assert!(
        rep_root.coupling.iter().any(|c| c.from == "wasm"
            && c.to == "kernels"
            && c.by_kind[EdgeKind::Imports as usize] >= 1),
        "expected #[path] import edge wasm -> kernels"
    );
}

#[test]
fn rust_lexical_adversarial_strings_raw_strings_nested_comments_chars_lifetimes() {
    let src = r####"
/* outer block comment
   /* nested block comment:
      pub trait FakeNestedTrait {}
      pub struct FakeNestedStruct;
      pub fn fake_nested_fn() { real_leaf(); }
      unbalanced braces: { { {
   */
   still inside outer comment:
   pub trait FakeOuterTrait {}
*/

// line comment: pub trait FakeLineTrait {} fn fake_line_fn() {}

/// Real doc comment for RealService.
pub struct RealService<'a, 'b: 'a> {
    pub label: &'a str,
    pub backup: &'b str,
}

pub trait RealContract<'a> {
    fn invoke(&self, input: &'a str) -> char;
}

impl<'a, 'b: 'a> RealContract<'a> for RealService<'a, 'b> {
    fn invoke(&self, _input: &'a str) -> char {
        let s1 = "pub trait FakeStrTrait {} fn fake_str_fn() { real_leaf(); } \" { { ";
        let s2 = r#"
            pub trait FakeRawTrait {}
            pub struct FakeRawStruct;
            pub fn fake_raw_fn() { real_leaf(); }
            } } }
        "#;
        let s3 = r###" "nested quotes" # "## pub trait FakeRaw3 {} "###;
        let b1 = br#"pub trait FakeByteRaw {} "#;
        let c1 = '{';
        let c2 = '}';
        let c3 = '"';
        let c4 = '\'';
        let c5 = '\u{007B}';
        let b2 = b'{';
        let _ = (s1, s2, s3, b1, c1, c2, c3, c4, c5, b2);
        let trimmed = "trait ";
        if trimmed.starts_with("trait ") {
            real_leaf();
        }
        'x'
    }
}

pub fn real_leaf() {}
"####;

    let g = ingest_rust_files(&[("src/torture.rs".to_string(), src.to_string())]);
    let traits: Vec<&str> = (0..g.node_count() as u32)
        .filter(|&n| g.kind_of(n) == NodeKind::Trait)
        .map(|n| g.name_of(n))
        .collect();
    assert_eq!(
        traits,
        vec!["RealContract"],
        "only RealContract should exist"
    );

    let types: Vec<&str> = (0..g.node_count() as u32)
        .filter(|&n| g.kind_of(n) == NodeKind::Type)
        .map(|n| g.name_of(n))
        .collect();
    assert_eq!(types, vec!["RealService"], "only RealService should exist");

    let fns: Vec<String> = (0..g.node_count() as u32)
        .filter(|&n| g.kind_of(n) == NodeKind::Function)
        .map(|n| g.fqn_of(n))
        .collect();
    assert_eq!(
        fns,
        vec![
            "src::torture::RealContract::invoke",
            "src::torture::RealService::RealContract::invoke",
            "src::torture::real_leaf",
        ]
    );

    // Verify exact 1-based line numbers preserved across multi-line comments & raw strings.
    let find = |k: NodeKind, nm: &str| {
        (0..g.node_count() as u32)
            .find(|&n| g.kind_of(n) == k && g.name_of(n) == nm)
            .unwrap()
    };
    let lines: Vec<&str> = src.lines().collect();
    let line_of_substr =
        |needle: &str| (lines.iter().position(|l| l.contains(needle)).unwrap() + 1) as u32;
    assert_eq!(
        g.line_of(find(NodeKind::Type, "RealService")),
        line_of_substr("pub struct RealService")
    );
    assert_eq!(
        g.line_of(find(NodeKind::Trait, "RealContract")),
        line_of_substr("pub trait RealContract")
    );
    assert_eq!(
        g.line_of(find(NodeKind::Function, "real_leaf")),
        line_of_substr("pub fn real_leaf")
    );

    // Verify real call & inherits edges survived the torture cleanly.
    let invoke = (0..g.node_count() as u32)
        .find(|&n| g.fqn_of(n) == "src::torture::RealService::RealContract::invoke")
        .unwrap();
    let leaf = find(NodeKind::Function, "real_leaf");
    let svc = find(NodeKind::Type, "RealService");
    let contract = find(NodeKind::Trait, "RealContract");
    assert!(g
        .edges
        .iter()
        .any(|e| e.src == invoke && e.dst == leaf && e.kind == EdgeKind::Calls as u32));
    assert!(g
        .edges
        .iter()
        .any(|e| e.src == svc && e.dst == contract && e.kind == EdgeKind::Inherits as u32));
}

#[test]
fn rust_cfg_test_isolation_blocks_fixtures_and_cycles() {
    let src = r#"
pub fn prod_entry() {
    prod_helper();
}

pub fn prod_helper() {}

#[cfg(test)]
mod tests {
    pub trait DeadOne {}
    pub trait DeadTwo {}
    pub trait DeadThree {}
    pub trait DeadFour {}

    fn ping_cycle() {
        pong_cycle();
    }

    fn pong_cycle() {
        ping_cycle();
    }

    #[test]
    fn verify_it() {
        ping_cycle();
        super::prod_entry();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod extra_tests {
    pub trait DeadFive {}
    fn extra_a() { extra_b(); }
    fn extra_b() { extra_a(); }
}

pub fn prod_after_tests() {
    prod_helper();
}
"#;
    let g = ingest_rust_files(&[("src/lib.rs".to_string(), src.to_string())]);
    let rep = build_report(&g);
    assert!(
        rep.sccs.is_empty(),
        "test cycles must not leak: {:?}",
        rep.sccs
    );
    assert_eq!(
        g.count_kind(NodeKind::Trait),
        0,
        "test traits must not leak"
    );
    let fns: Vec<&str> = (0..g.node_count() as u32)
        .filter(|&n| g.kind_of(n) == NodeKind::Function)
        .map(|n| g.name_of(n))
        .collect();
    assert_eq!(fns, vec!["prod_after_tests", "prod_entry", "prod_helper"]);
}

#[test]
fn rust_stdlib_and_qualified_collision_torture_zero_phantom_edges() {
    let dir = unique_tmp("stdlib-collision");
    write_file(
        &dir,
        "crates/alpha/Cargo.toml",
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        &dir,
        "crates/alpha/src/lib.rs",
        r#"
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::path::PathBuf;

pub struct AlphaBox;
impl AlphaBox {
    pub fn new() -> Self { Self }
    pub fn len(&self) -> usize { 0 }
    pub fn push(&mut self, _v: i32) {}
    pub fn get(&self, _i: usize) -> Option<i32> { None }
    pub fn expect(&self, _m: &str) -> i32 { 0 }
    pub fn open(_p: &str) -> Self { Self }
    pub fn compress(b: &[u8]) -> Vec<u8> { b.to_vec() }
}

pub fn real_alpha_op() -> usize {
    let mut v = Vec::new();
    v.push(1);
    let _f = File::open("x");
    let _m: HashMap<i32, i32> = HashMap::new();
    let _b: BTreeMap<i32, i32> = BTreeMap::new();
    let _p = PathBuf::from("a").join("b");
    let _c = lz4_flex::compress(&[1u8]);
    let _x = Some(1).expect("ok");
    v.len()
}
"#,
    );
    write_file(
        &dir,
        "crates/beta/Cargo.toml",
        "[package]\nname = \"beta\"\nversion = \"0.1.0\"\n[dependencies]\nalpha = { path = \"../alpha\" }\n",
    );
    write_file(
        &dir,
        "crates/beta/src/lib.rs",
        r#"
use alpha::real_alpha_op;

pub fn push() {}
pub fn new() {}
pub fn len() -> usize { 1 }
pub fn get() {}
pub fn expect() {}
pub fn open() {}
pub fn join() {}

pub fn real_beta_op() -> usize {
    let mut v = Vec::new();
    v.push(42);
    let _ = v.get(0).expect("present");
    let _ = v.len();
    real_alpha_op()
}
"#,
    );
    write_file(
        &dir,
        "crates/gamma/Cargo.toml",
        "[package]\nname = \"gamma\"\nversion = \"0.1.0\"\n[dependencies]\nbeta = { path = \"../beta\" }\n",
    );
    write_file(
        &dir,
        "crates/gamma/src/lib.rs",
        r#"
use beta::real_beta_op;

pub fn spawn() {}
pub fn execute() {}

pub fn real_gamma_op() -> usize {
    let mut v = Vec::new();
    v.push(7);
    let _ = v.is_empty();
    let _ = std::process::Command::new("true").spawn();
    real_beta_op()
}
"#,
    );
    // Leaf integration tests and bin targets must never link to each other or be called by lib.
    write_file(
        &dir,
        "crates/gamma/tests/it_one.rs",
        "fn spawn() { let _ = std::process::Command::new(\"x\").spawn(); }\n#[test] fn t1() { spawn(); }\n",
    );
    write_file(
        &dir,
        "crates/gamma/src/bin/runner.rs",
        "fn spawn() { let _ = std::process::Command::new(\"y\").spawn(); }\nfn main() { spawn(); }\n",
    );

    let g = ingest_dir(&dir.join("crates")).unwrap();
    let rep = build_report(&g);

    assert!(
        rep.sccs.is_empty(),
        "stdlib collisions must not create SCCs: {:?}",
        rep.sccs
    );
    assert!(rep.self_loops.is_empty());

    // Only legal DAG edges: gamma -> beta and beta -> alpha. NEVER alpha -> anything or gamma -> alpha.
    let pairs: BTreeSet<(&str, &str)> = rep
        .coupling
        .iter()
        .map(|c| (c.from.as_str(), c.to.as_str()))
        .collect();
    assert_eq!(
        pairs,
        BTreeSet::from([("beta", "alpha"), ("gamma", "beta")]),
        "coupling must match exact Cargo DAG: {pairs:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rust_cross_file_impl_trait_multiline_use_and_path_attr() {
    let dir = unique_tmp("cross-file-traits");
    write_file(
        &dir,
        "crates/core/Cargo.toml",
        "[package]\nname = \"core_mod\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        &dir,
        "crates/core/src/contracts.rs",
        "pub trait StorageContract<T> {\n    fn load_item(&self) -> T;\n}\n",
    );
    write_file(
        &dir,
        "crates/core/src/domain.rs",
        "pub fn alpha_op() {}\npub fn beta_op() {}\npub fn gamma_op() {}\n",
    );
    write_file(
        &dir,
        "crates/core/src/engine.rs",
        r#"
use crate::contracts::StorageContract;
use crate::domain::{
    alpha_op,
    beta_op as b_op,
    gamma_op,
};

pub struct ColumnStore<T>(pub T);

impl<T: Clone> StorageContract<T> for ColumnStore<T> {
    fn load_item(&self) -> T {
        alpha_op();
        gamma_op();
        self.0.clone()
    }
}
"#,
    );
    write_file(
        &dir,
        "crates/wasm_host/Cargo.toml",
        "[package]\nname = \"wasm_host\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        &dir,
        "crates/wasm_host/src/lib.rs",
        "#[path = \"../../core/src/domain.rs\"]\nmod domain;\npub fn boot() {}\n",
    );

    let g = ingest_dir(&dir.join("crates")).unwrap();
    let find = |k: NodeKind, nm: &str| {
        (0..g.node_count() as u32)
            .find(|&n| g.kind_of(n) == k && g.name_of(n) == nm)
            .unwrap_or_else(|| panic!("missing {k:?} {nm}"))
    };

    // 1. Cross-file `impl<T: Clone> StorageContract<T> for ColumnStore<T>` -> Inherits edge.
    let store = find(NodeKind::Type, "ColumnStore");
    let contract = find(NodeKind::Trait, "StorageContract");
    assert!(
        g.edges
            .iter()
            .any(|e| e.src == store && e.dst == contract && e.kind == EdgeKind::Inherits as u32),
        "expected cross-file Inherits edge ColumnStore -> StorageContract"
    );

    // 2. Multi-line grouped `use` resolved all imported symbols.
    let engine_file = find(NodeKind::File, "core/src/engine.rs");
    for sym in ["alpha_op", "beta_op", "gamma_op"] {
        let dst = find(NodeKind::Function, sym);
        assert!(
            g.edges.iter().any(|e| e.src == engine_file
                && e.dst == dst
                && e.kind == EdgeKind::Imports as u32),
            "expected multi-line use import edge engine.rs -> {sym}"
        );
    }

    // 3. `#[path = "../../core/src/domain.rs"]` created explicit file-to-file Imports edge.
    let wasm_file = find(NodeKind::File, "wasm_host/src/lib.rs");
    let domain_file = find(NodeKind::File, "core/src/domain.rs");
    assert!(
        g.edges.iter().any(|e| e.src == wasm_file
            && e.dst == domain_file
            && e.kind == EdgeKind::Imports as u32),
        "expected #[path] import edge wasm_host/src/lib.rs -> core/src/domain.rs"
    );

    // 4. Because `StorageContract` has an incoming cross-file Inherits edge, it is NOT unused.
    let arch = recover(&g, RecoveryAlgorithm::Pkg, None);
    let smells = detect_smells(&arch, &g);
    assert!(
        !smells.iter().any(|s| s.kind == SmellKind::UnusedInterface),
        "cross-file implemented trait must not be flagged UnusedInterface: {smells:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn heavy_scale_500_files_5000_symbols_dag_soundness_determinism_and_oracle_parity() {
    let dir = unique_tmp("scale-500-files");
    let crates_root = dir.join("crates");
    let num_crates = 20usize;
    let files_per_crate = 25usize; // 20 * 25 = 500 Rust files!
    let fns_per_file = 9usize; // 500 * (1 file + 1 type + 9 fns) = 5,500+ symbols!

    let mut expected_dag: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut mem_files: Vec<(String, String)> = Vec::with_capacity(num_crates * files_per_crate);

    // Deterministic xorshift64 PRNG (zero external deps, 100% reproducible).
    let mut seed: u64 = 0x5EED_C0DE_6A17_0500;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    for ci in 0..num_crates {
        let cname = format!("crate_{ci:02}");
        let mut deps = BTreeSet::new();
        // Strict DAG: crate_ci may only depend on up to 3 lower-numbered crates.
        for _ in 0..3 {
            if ci > 0 {
                let target = (next_u64() as usize) % ci;
                deps.insert(format!("crate_{target:02}"));
            }
        }
        let mut toml =
            format!("[package]\nname = \"{cname}\"\nversion = \"0.1.0\"\n[dependencies]\n");
        for d in &deps {
            toml.push_str(&format!("{d} = {{ path = \"../{d}\" }}\n"));
        }
        write_file(&crates_root, &format!("{cname}/Cargo.toml"), &toml);
        expected_dag.insert(cname.clone(), deps.clone());

        let dep_vec: Vec<String> = deps.into_iter().collect();
        for fi in 0..files_per_crate {
            let rel = format!("{cname}/src/mod_{fi:02}.rs");
            let mut body = String::with_capacity(1200);
            body.push_str("/* block comment /* nested pub trait Bogus {} */ */\n");
            body.push_str(&format!("pub struct Entity_{ci:02}_{fi:02};\n"));
            // Include stdlib-colliding methods in every file to torture the resolver!
            body.push_str("pub fn len() -> usize { 0 }\n");
            body.push_str("pub fn push(_x: i32) {}\n");
            for k in 0..(fns_per_file - 2) {
                let fname = format!("op_{ci:02}_{fi:02}_{k}");
                let mut calls = String::new();
                // Stdlib & raw-string noise
                calls.push_str("    let mut buf = Vec::new(); buf.push(1); let _ = buf.len();\n");
                calls.push_str("    let _raw = r#\"pub trait FakeInRaw {} fn bogus_raw() {}\"#;\n");
                // Legal intra-file call (acyclic: higher k calls lower k)
                if k > 0 {
                    calls.push_str(&format!("    op_{ci:02}_{fi:02}_{}();\n", k - 1));
                }
                // Legal intra-crate call (higher fi calls lower fi)
                if fi > 0 && k == 0 {
                    calls.push_str(&format!("    op_{ci:02}_{:02}_0();\n", fi - 1));
                }
                // Legal cross-crate call into an allowed dependency crate
                if !dep_vec.is_empty() && k == 1 {
                    let dep_name = &dep_vec[(fi + ci) % dep_vec.len()];
                    let dep_idx: usize = dep_name["crate_".len()..].parse().unwrap();
                    let dep_fi = (fi * 3 + k) % files_per_crate;
                    calls.push_str(&format!(
                        "    {dep_name}::op_{dep_idx:02}_{dep_fi:02}_0();\n"
                    ));
                }
                body.push_str(&format!("pub fn {fname}() {{\n{calls}}}\n"));
            }
            // Add a #[cfg(test)] block with a cycle and dummy traits in every 5th file.
            if fi % 5 == 0 {
                body.push_str(
                    "#[cfg(test)]\nmod tests {\n  pub trait TestOnlyTrait {}\n  fn cyc_a() { cyc_b(); }\n  fn cyc_b() { cyc_a(); }\n}\n",
                );
            }
            write_file(&crates_root, &rel, &body);
            mem_files.push((rel, body));
        }
    }

    // 1. Ingest all 500 files from disk (with Cargo DAG enforcement).
    let g1 = ingest_dir(&crates_root).unwrap();
    let g2 = ingest_dir(&crates_root).unwrap();
    assert_eq!(g1.count_kind(NodeKind::File), 500);
    assert!(
        g1.node_count() >= 5_500,
        "expected >= 5,500 nodes across 500 files, got {}",
        g1.node_count()
    );
    assert_eq!(g1.count_kind(NodeKind::Trait), 0, "no fake traits may leak");

    // 2. Bit-identical determinism across repeated runs.
    assert_eq!(g1.nodes, g2.nodes);
    assert_eq!(g1.edges, g2.edges);
    assert_eq!(g1.embeddings.as_slice(), g2.embeddings.as_slice());

    // 3. In-memory determinism even when input file order is reversed/shuffled.
    let mut rev_files = mem_files.clone();
    rev_files.reverse();
    let gm1 = ingest_rust_files(&mem_files);
    let gm2 = ingest_rust_files(&rev_files);
    assert_eq!(gm1.nodes, gm2.nodes);
    assert_eq!(gm1.edges, gm2.edges);
    assert_eq!(gm1.embeddings.as_slice(), gm2.embeddings.as_slice());

    // 4. ZERO illegal cross-crate edges, ZERO SCCs, ZERO self-loops on the 500-file DAG.
    let rep = build_report(&g1);
    assert!(
        rep.sccs.is_empty(),
        "acyclic 500-file DAG must have 0 SCCs: {:?}",
        rep.sccs
    );
    assert!(rep.self_loops.is_empty());
    for c in &rep.coupling {
        if c.from == c.to {
            continue;
        }
        assert!(
            expected_dag
                .get(&c.from)
                .is_some_and(|deps| deps.contains(&c.to)),
            "illegal cross-crate edge {} -> {} ({} edges)",
            c.from,
            c.to,
            c.total
        );
    }

    // 5. Rul Tier-2 report exactness vs independent Rust oracle at 5,500-node scale!
    let mut host = RulHost::new();
    let rul_rep = build_report_rul(&mut host, &g1).unwrap();
    assert_eq!(
        rul_rep.to_json(),
        rep.to_json(),
        "Rul Tier-2 report diverged from Rust oracle at 5,500-node scale"
    );

    // 6. All 5 ARCADE recovery algorithms + smell detectors produce valid bounded metrics.
    for alg in [
        RecoveryAlgorithm::Pkg,
        RecoveryAlgorithm::Wca,
        RecoveryAlgorithm::Acdc,
        RecoveryAlgorithm::Arc,
        RecoveryAlgorithm::Limbo,
    ] {
        let arch = recover(&g1, alg, None);
        let smells = detect_smells(&arch, &g1);
        let m = compute_metrics(&arch, &g1, &smells);
        assert!(m.balanced_architecture_score.is_finite());
        assert!((0.0..=1.0).contains(&m.balanced_architecture_score));
        assert!((0.0..=1.0).contains(&m.rci));
        assert!((0.0..=1.0).contains(&m.two_way_pair_ratio));
        if alg == RecoveryAlgorithm::Pkg {
            assert_eq!(m.two_way_pair_ratio, 0.0);
            assert!(!smells.iter().any(|s| s.kind == SmellKind::DependencyCycle));
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn heavy_polyglot_adversarial_all_seven_languages_determinism_and_wasm_bundle() {
    let files: Vec<(String, String)> = vec![
        (
            "rs/engine.rs".into(),
            "/* /* pub trait Fake {} */ */\npub trait Runner { fn run(&self); }\npub struct Engine;\nimpl Runner for Engine { fn run(&self) { let _ = r#\"trait Bogus {}\"#; worker_tick(); } }\npub fn worker_tick() {}\n".into(),
        ),
        (
            "ts/service.ts".into(),
            "export interface ApiContract { ping(): void; }\nexport class BaseSvc { init(): number { return 1; } }\nexport class UserSvc extends BaseSvc {\n  serve(): number { const fake = `class FakeClass {}`; return this.init() + fake.length; }\n}\n".into(),
        ),
        (
            "py/worker.py".into(),
            "class BaseJob:\n    def prepare(self):\n        return True\n\nclass SyncJob(BaseJob):\n    def execute_sync(self):\n        doc = \"\"\"class FakePy: pass\"\"\"\n        return self.prepare() and bool(doc)\n".into(),
        ),
        (
            "go/handler.go".into(),
            "package handler\ntype Router interface { Route() }\ntype ApiHandler struct{}\nfunc (h *ApiHandler) Serve() { dispatchHelper() }\nfunc dispatchHelper() {}\n".into(),
        ),
        (
            "jvm/Service.kt".into(),
            "package demo\ninterface Executor { fun runTask() }\nclass TaskRunner : Executor {\n    override fun runTask() { helperTask() }\n}\nfun helperTask() {}\n".into(),
        ),
        (
            "cpp/core.cpp".into(),
            "class BaseCore { public: virtual void tick(); };\nclass FastCore : public BaseCore { public: void tick() { helper_cpp(); } };\nvoid helper_cpp() {}\n".into(),
        ),
        (
            "php/Service.php".into(),
            "<?php\ninterface Auditable { public function audit(); }\nclass OrderService implements Auditable {\n    public function audit() { return $this->recordAudit(); }\n    private function recordAudit() { return 1; }\n}\n".into(),
        ),
        // Adversarial malformed/edge files across extensions — must never panic!
        ("rs/malformed.rs".into(), "/* unterminated comment\npub fn never() { {{{ ".into()),
        ("ts/empty.ts".into(), "".into()),
        ("py/crlf.py".into(), "def crlf_fn():\r\n    return 1\r\n".into()),
    ];

    let dir = unique_tmp("polyglot-7langs");
    for (rel, body) in &files {
        write_file(&dir, rel, body);
    }

    let g_disk = ingest_dir_for_lang(&dir, "auto").unwrap();
    let g_mem = ingest_memory_files(&files, "auto");
    let mut rev = files.clone();
    rev.reverse();
    let g_mem_rev = ingest_memory_files(&rev, "auto");

    // Exact parity between filesystem native ingest, in-memory WASM ingest, and reversed order!
    assert_eq!(g_disk.nodes, g_mem.nodes);
    assert_eq!(g_disk.edges, g_mem.edges);
    assert_eq!(g_mem.nodes, g_mem_rev.nodes);
    assert_eq!(g_mem.edges, g_mem_rev.edges);

    // Full 5-algorithm JSON bundle matches deterministically across both paths.
    let algs = [
        RecoveryAlgorithm::Pkg,
        RecoveryAlgorithm::Wca,
        RecoveryAlgorithm::Acdc,
        RecoveryAlgorithm::Arc,
        RecoveryAlgorithm::Limbo,
    ];
    let json_disk = export_atlas_bundle(&g_disk, &algs).to_json();
    let json_mem = export_atlas_bundle(&g_mem, &algs).to_json();
    assert_eq!(json_disk, json_mem);
    assert!(json_disk.contains("\"BalancedArchitectureScore\""));
    assert!(!json_disk.contains("FakeClass"));
    assert!(!json_disk.contains("FakeInRaw"));
    assert!(!json_disk.contains("Bogus"));

    let _ = fs::remove_dir_all(&dir);
}
