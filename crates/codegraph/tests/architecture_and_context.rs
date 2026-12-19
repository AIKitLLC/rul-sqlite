//! Integration tests covering `recover.rs`, `smells.rs`, `metrics.rs`,
//! `conformance.rs`, and `context.rs`.

use std::collections::BTreeSet;

use rulite_codegraph::conformance::{
    check_architecture, init_spec, preview_impact, propose_placement, remediate,
    remediations_to_json, ArchStyle, CheckStatus,
};
use rulite_codegraph::context::{
    api_surface_json, changelog_architecture_json, context_for_task_json, dependency_cone,
    diff_impact_json, explain_component_json, export_dot, export_mermaid, export_rsf,
    ConeDirection,
};
use rulite_codegraph::metrics::{analyze_architecture, compute_metrics};
use rulite_codegraph::recover::{recover, Architecture, Component, RecoveryAlgorithm};
use rulite_codegraph::smells::{detect_smells, Severity, SmellInstance, SmellKind};
use rulite_codegraph::{ingest_rust_files, CodeGraph, NodeKind};

const ALL_ALGS: [RecoveryAlgorithm; 5] = [
    RecoveryAlgorithm::Pkg,
    RecoveryAlgorithm::Wca,
    RecoveryAlgorithm::Acdc,
    RecoveryAlgorithm::Arc,
    RecoveryAlgorithm::Limbo,
];

fn find_node(g: &CodeGraph, name: &str) -> u32 {
    (0..g.node_count() as u32)
        .find(|&i| g.name_of(i) == name)
        .unwrap_or_else(|| panic!("node {name:?} not found"))
}

// ---------------------------------------------------------------------------
// recover.rs (6 tests)
// ---------------------------------------------------------------------------

#[test]
fn recover_empty_graph_returns_empty_components_for_all_algorithms() {
    let empty = ingest_rust_files(&[]);
    for alg in ALL_ALGS {
        let arch = recover(&empty, alg, None);
        assert_eq!(arch.algorithm, alg);
        assert!(arch.components.is_empty(), "{alg:?} must return empty");
        assert!(arch.membership(0).is_empty());
        assert!(arch.component_dependencies(&empty).is_empty());
    }
}

#[test]
fn recover_single_node_and_target_k_clamping() {
    let g = ingest_rust_files(&[(
        "crates/solo/src/lib.rs".into(),
        "pub fn only_fn() {}\n".into(),
    )]);
    for alg in ALL_ALGS {
        for k in [None, Some(0), Some(1), Some(100)] {
            let arch = recover(&g, alg, k);
            assert_eq!(arch.components.len(), 1, "alg={alg:?} k={k:?}");
            let total: usize = arch.components.iter().map(|c| c.nodes.len()).sum();
            assert_eq!(total, g.node_count());
        }
    }
}

#[test]
fn recover_algorithm_parse_case_insensitive_and_invalid_error() {
    assert_eq!(RecoveryAlgorithm::parse("PKG"), Ok(RecoveryAlgorithm::Pkg));
    assert_eq!(RecoveryAlgorithm::parse("Wca"), Ok(RecoveryAlgorithm::Wca));
    assert_eq!(
        RecoveryAlgorithm::parse("acdc"),
        Ok(RecoveryAlgorithm::Acdc)
    );
    assert_eq!(RecoveryAlgorithm::parse("ARC"), Ok(RecoveryAlgorithm::Arc));
    assert_eq!(
        RecoveryAlgorithm::parse("LiMbO"),
        Ok(RecoveryAlgorithm::Limbo)
    );
    assert!(RecoveryAlgorithm::parse("kmeans").is_err());
    assert!(RecoveryAlgorithm::parse("").is_err());
}

#[test]
fn recover_pkg_descends_common_wrapper_and_keeps_flat_dir_together() {
    let nested = ingest_rust_files(&[
        (
            "com/acme/auth/guard.rs".into(),
            "pub fn auth_guard() {}\n".into(),
        ),
        (
            "com/acme/billing/pay.rs".into(),
            "pub fn billing_pay() {}\n".into(),
        ),
    ]);
    let arch = recover(&nested, RecoveryAlgorithm::Pkg, None);
    let names: BTreeSet<&str> = arch.components.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names.len(), 2, "expected descended subpackages: {names:?}");
    assert!(names.iter().any(|n| n.contains("auth")));
    assert!(names.iter().any(|n| n.contains("billing")));

    let flat = ingest_rust_files(&[
        ("src/a.rs".into(), "pub fn fa() {}\n".into()),
        ("src/b.rs".into(), "pub fn fb() {}\n".into()),
    ]);
    let flat_arch = recover(&flat, RecoveryAlgorithm::Pkg, None);
    assert_eq!(flat_arch.components.len(), 1);
}

#[test]
fn recover_acdc_groups_header_body_stems_and_absorbs_orphans() {
    let g = rulite_codegraph::ingest_c_cpp::ingest_c_cpp_files(&[
        ("src/codec.h".into(), "void encode_msg();\n".into()),
        (
            "src/codec.cpp".into(),
            "#include \"codec.h\"\nvoid encode_msg() {}\n".into(),
        ),
        (
            "src/net.cpp".into(),
            "#include \"codec.h\"\nvoid send_pkt() { encode_msg(); }\n".into(),
        ),
        ("src/orphan.cpp".into(), "void stray_helper() {}\n".into()),
    ]);
    let arch = recover(&g, RecoveryAlgorithm::Acdc, None);
    assert!(!arch.components.is_empty());
    let mem = arch.membership(g.node_count());
    assert!(
        mem.iter().all(|m| m.is_some()),
        "every node must be assigned"
    );
    let hdr_file = (0..g.node_count() as u32)
        .find(|&i| g.kind_of(i) == NodeKind::File && g.path_of(i).ends_with("codec.h"))
        .unwrap();
    let cpp_file = (0..g.node_count() as u32)
        .find(|&i| g.kind_of(i) == NodeKind::File && g.path_of(i).ends_with("codec.cpp"))
        .unwrap();
    assert_eq!(mem[hdr_file as usize], mem[cpp_file as usize]);
}

#[test]
fn recover_arc_wca_limbo_handle_zero_embeddings_and_disconnected_files() {
    // Single-character names produce zero-length token sets and zero embeddings.
    let g = ingest_rust_files(&[
        ("a.rs".into(), "fn x() {}\n".into()),
        ("b.rs".into(), "fn y() {}\n".into()),
        ("c.rs".into(), "fn z() {}\n".into()),
    ]);
    for alg in [
        RecoveryAlgorithm::Arc,
        RecoveryAlgorithm::Wca,
        RecoveryAlgorithm::Limbo,
    ] {
        let arch = recover(&g, alg, Some(2));
        if alg == RecoveryAlgorithm::Arc {
            // Identical file tokens yield identical embeddings, so k-means keeps all units in centroid 0.
            assert_eq!(arch.components.len(), 1, "alg={alg:?}");
        } else {
            assert_eq!(arch.components.len(), 2, "alg={alg:?}");
        }
        let (intra, inter) = arch.edge_counts(&g);
        let covered_edges: usize = intra.iter().sum::<usize>() + inter.values().sum::<usize>();
        assert_eq!(covered_edges, g.edge_count());
        // Determinism check.
        assert_eq!(arch, recover(&g, alg, Some(2)));
    }
}

// ---------------------------------------------------------------------------
// smells.rs (5 tests)
// ---------------------------------------------------------------------------

#[test]
fn smells_empty_architecture_returns_empty() {
    let g = ingest_rust_files(&[]);
    let arch = Architecture {
        algorithm: RecoveryAlgorithm::Pkg,
        components: vec![],
    };
    assert!(detect_smells(&arch, &g).is_empty());
}

#[test]
fn smells_dependency_cycle_severity_scales_low_medium_high() {
    // 2-cycle => Low
    let g2 = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "use b::fb;\npub fn fa() { fb(); }\n".into(),
        ),
        (
            "crates/b/src/lib.rs".into(),
            "use a::fa;\npub fn fb() { fa(); }\n".into(),
        ),
    ]);
    let s2 = detect_smells(&recover(&g2, RecoveryAlgorithm::Pkg, None), &g2);
    assert!(s2
        .iter()
        .any(|s| s.kind == SmellKind::DependencyCycle && s.severity == Severity::Low));

    // 3-cycle => Medium
    let g3 = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "use b::fb;\npub fn fa() { fb(); }\n".into(),
        ),
        (
            "crates/b/src/lib.rs".into(),
            "use c::fc;\npub fn fb() { fc(); }\n".into(),
        ),
        (
            "crates/c/src/lib.rs".into(),
            "use a::fa;\npub fn fc() { fa(); }\n".into(),
        ),
    ]);
    let s3 = detect_smells(&recover(&g3, RecoveryAlgorithm::Pkg, None), &g3);
    assert!(s3
        .iter()
        .any(|s| s.kind == SmellKind::DependencyCycle && s.severity == Severity::Medium));

    // 5-cycle => High
    let g5 = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "use b::fb;\npub fn fa() { fb(); }\n".into(),
        ),
        (
            "crates/b/src/lib.rs".into(),
            "use c::fc;\npub fn fb() { fc(); }\n".into(),
        ),
        (
            "crates/c/src/lib.rs".into(),
            "use d::fd;\npub fn fc() { fd(); }\n".into(),
        ),
        (
            "crates/d/src/lib.rs".into(),
            "use e::fe;\npub fn fd() { fe(); }\n".into(),
        ),
        (
            "crates/e/src/lib.rs".into(),
            "use a::fa;\npub fn fe() { fa(); }\n".into(),
        ),
    ]);
    let s5 = detect_smells(&recover(&g5, RecoveryAlgorithm::Pkg, None), &g5);
    assert!(s5
        .iter()
        .any(|s| s.kind == SmellKind::DependencyCycle && s.severity == Severity::High));
}

#[test]
fn smells_concern_overload_respects_isolation_and_cohesion_thresholds() {
    // Isolated large component (ext == 0) must NOT trigger ConcernOverload.
    let mut big_isolated = String::new();
    for i in 0..25 {
        big_isolated.push_str(&format!("pub fn iso_{i:02}() {{}}\n"));
    }
    let g_iso = ingest_rust_files(&[
        ("crates/big/src/lib.rs".into(), big_isolated.clone()),
        ("crates/s1/src/lib.rs".into(), "pub fn p1() {}\n".into()),
        ("crates/s2/src/lib.rs".into(), "pub fn p2() {}\n".into()),
    ]);
    let iso_smells = detect_smells(&recover(&g_iso, RecoveryAlgorithm::Pkg, None), &g_iso);
    assert!(!iso_smells
        .iter()
        .any(|s| s.kind == SmellKind::ConcernOverload));

    // Large component with heavy external fan-out so 2*mu / (2*mu + ext) < 0.15 => High ConcernOverload.
    let mut files: Vec<(String, String)> = Vec::new();
    let mut uses = String::new();
    let mut big_coupled = String::new();
    for s in 0..14 {
        let cname = format!("s{s:02}");
        let fname = format!("dep_{s:02}");
        files.push((
            format!("crates/{cname}/src/lib.rs"),
            format!("pub fn {fname}() {{}}\n"),
        ));
        uses.push_str(&format!("use {cname}::{fname};\n"));
    }
    big_coupled.push_str(&uses);
    for i in 0..22 {
        let mut calls = String::new();
        for s in 0..14 {
            calls.push_str(&format!("    dep_{s:02}();\n"));
        }
        big_coupled.push_str(&format!("pub fn fan_{i:02}() {{\n{calls}}}\n"));
    }
    files.push(("crates/big/src/lib.rs".into(), big_coupled));
    let g_ov = ingest_rust_files(&files);
    let ov_smells = detect_smells(&recover(&g_ov, RecoveryAlgorithm::Pkg, None), &g_ov);
    assert!(
        ov_smells
            .iter()
            .any(|s| s.kind == SmellKind::ConcernOverload && s.severity == Severity::High),
        "edges={} smells={ov_smells:?}",
        g_ov.edges.len()
    );
}

#[test]
fn smells_link_overload_requires_four_components_and_ratio_tiers() {
    // k = 3: LinkOverload must never fire.
    let g3 = ingest_rust_files(&[
        (
            "crates/hub/src/lib.rs".into(),
            "pub fn hub_fn() {}\n".into(),
        ),
        (
            "crates/c1/src/lib.rs".into(),
            "use hub::hub_fn;\npub fn f1() { hub_fn(); }\n".into(),
        ),
        (
            "crates/c2/src/lib.rs".into(),
            "use hub::hub_fn;\npub fn f2() { hub_fn(); }\n".into(),
        ),
    ]);
    let s3 = detect_smells(&recover(&g3, RecoveryAlgorithm::Pkg, None), &g3);
    assert!(!s3.iter().any(|s| s.kind == SmellKind::LinkOverload));

    // k = 4 with 2/3 incoming (67% >= 50%, < 75%) => Medium LinkOverload.
    let g4_med = ingest_rust_files(&[
        (
            "crates/hub/src/lib.rs".into(),
            "pub fn hub_fn() {}\n".into(),
        ),
        (
            "crates/c1/src/lib.rs".into(),
            "use hub::hub_fn;\npub fn f1() { hub_fn(); }\n".into(),
        ),
        (
            "crates/c2/src/lib.rs".into(),
            "use hub::hub_fn;\npub fn f2() { hub_fn(); }\n".into(),
        ),
        ("crates/c3/src/lib.rs".into(), "pub fn f3() {}\n".into()),
    ]);
    let s4_med = detect_smells(&recover(&g4_med, RecoveryAlgorithm::Pkg, None), &g4_med);
    assert!(s4_med.iter().any(|s| s.kind == SmellKind::LinkOverload
        && s.severity == Severity::Medium
        && s.affected_components == vec!["hub"]));

    // k = 4 with 3/3 incoming (100% >= 75%) => High LinkOverload.
    let g4_high = ingest_rust_files(&[
        (
            "crates/hub/src/lib.rs".into(),
            "pub fn hub_fn() {}\n".into(),
        ),
        (
            "crates/c1/src/lib.rs".into(),
            "use hub::hub_fn;\npub fn f1() { hub_fn(); }\n".into(),
        ),
        (
            "crates/c2/src/lib.rs".into(),
            "use hub::hub_fn;\npub fn f2() { hub_fn(); }\n".into(),
        ),
        (
            "crates/c3/src/lib.rs".into(),
            "use hub::hub_fn;\npub fn f3() { hub_fn(); }\n".into(),
        ),
    ]);
    let s4_high = detect_smells(&recover(&g4_high, RecoveryAlgorithm::Pkg, None), &g4_high);
    assert!(s4_high.iter().any(|s| s.kind == SmellKind::LinkOverload
        && s.severity == Severity::High
        && s.affected_components == vec!["hub"]));
}

#[test]
fn smells_scattered_functionality_requires_coupling_and_unused_interface_dedups() {
    // Uncoupled components sharing domain token "telemetry" must NOT trigger SPF.
    let g_uncoupled = ingest_rust_files(&[
        (
            "crates/c1/src/lib.rs".into(),
            "pub fn telemetry_a() {}\n".into(),
        ),
        (
            "crates/c2/src/lib.rs".into(),
            "pub fn telemetry_b() {}\n".into(),
        ),
        (
            "crates/c3/src/lib.rs".into(),
            "pub fn telemetry_c() {}\n".into(),
        ),
        (
            "crates/c4/src/lib.rs".into(),
            "pub fn telemetry_d() {}\n".into(),
        ),
    ]);
    let su = detect_smells(
        &recover(&g_uncoupled, RecoveryAlgorithm::Pkg, None),
        &g_uncoupled,
    );
    assert!(!su
        .iter()
        .any(|s| s.kind == SmellKind::ScatteredFunctionality));

    // Coupled + >=3 distinct unused traits in same component (duplicate trait names deduplicated).
    let g_coupled = ingest_rust_files(&[
        (
            "crates/c1/src/lib.rs".into(),
            "pub trait AlphaT {}\npub trait BetaT {}\npub trait GammaT {}\npub fn telemetry_a() {}\n".into(),
        ),
        (
            "crates/c1/src/dup.rs".into(),
            "pub trait AlphaT {}\n".into(),
        ),
        (
            "crates/c2/src/lib.rs".into(),
            "use c1::telemetry_a;\npub fn telemetry_b() { telemetry_a(); }\n".into(),
        ),
        ("crates/c3/src/lib.rs".into(), "pub fn telemetry_c() {}\n".into()),
        ("crates/c4/src/lib.rs".into(), "pub fn telemetry_d() {}\n".into()),
    ]);
    let sc = detect_smells(
        &recover(&g_coupled, RecoveryAlgorithm::Pkg, None),
        &g_coupled,
    );
    assert!(sc
        .iter()
        .any(|s| s.kind == SmellKind::ScatteredFunctionality));
    let unused = sc
        .iter()
        .find(|s| s.kind == SmellKind::UnusedInterface)
        .expect("expected UnusedInterface smell");
    assert!(
        unused.description.contains("defines 3 traits/interfaces"),
        "got: {}",
        unused.description
    );
    // Verify canonical sort order.
    let mut sorted = sc.clone();
    sorted.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.affected_components.cmp(&b.affected_components))
            .then_with(|| a.description.cmp(&b.description))
    });
    assert_eq!(sc, sorted);
}

// ---------------------------------------------------------------------------
// metrics.rs (4 tests)
// ---------------------------------------------------------------------------

#[test]
fn metrics_empty_architecture_zero_ratios_no_nan_and_driver_counts() {
    let g = ingest_rust_files(&[]);
    let arch = Architecture {
        algorithm: RecoveryAlgorithm::Pkg,
        components: vec![],
    };
    let m = compute_metrics(&arch, &g, &[]);
    assert_eq!(m.rci, 0.0);
    assert_eq!(m.turbo_mq, 0.0);
    assert_eq!(m.turbo_mq_normalized, 0.0);
    assert_eq!(m.basic_mq, 0.0);
    assert_eq!(m.intra_connectivity, 0.0);
    assert_eq!(m.inter_connectivity, 0.0);
    assert_eq!(m.two_way_pair_ratio, 0.0);
    assert!(m.balanced_architecture_score.is_finite());
    assert_eq!(m.principle_signals.len(), 9);
    assert_eq!(m.risks.len(), 3);
    assert_eq!(m.strengths.len(), 3);
}

#[test]
fn metrics_single_component_and_bidirectional_two_way_ratio() {
    let g_single = ingest_rust_files(&[(
        "crates/only/src/lib.rs".into(),
        "pub fn a() { b(); }\npub fn b() {}\n".into(),
    )]);
    let arch_single = recover(&g_single, RecoveryAlgorithm::Pkg, None);
    let m_single = compute_metrics(&arch_single, &g_single, &[]);
    assert_eq!(m_single.inter_edges, 0);
    assert!(m_single.intra_edges > 0);
    assert!((m_single.rci - 1.0).abs() < 1e-4);

    let g_bi = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "use b::fb;\npub fn fa() { fb(); }\n".into(),
        ),
        (
            "crates/b/src/lib.rs".into(),
            "use a::fa;\npub fn fb() { fa(); }\n".into(),
        ),
    ]);
    let arch_bi = recover(&g_bi, RecoveryAlgorithm::Pkg, None);
    let smells_bi = detect_smells(&arch_bi, &g_bi);
    let m_bi = compute_metrics(&arch_bi, &g_bi, &smells_bi);
    assert_eq!(m_bi.bidirectional_pairs, 1);
    assert_eq!(m_bi.total_connected_pairs, 1);
    assert!((m_bi.two_way_pair_ratio - 1.0).abs() < 1e-4);
}

#[test]
fn metrics_heavy_smell_burden_clamps_discipline_to_zero() {
    let g = ingest_rust_files(&[
        ("crates/a/src/lib.rs".into(), "pub fn fa() {}\n".into()),
        ("crates/b/src/lib.rs".into(), "pub fn fb() {}\n".into()),
    ]);
    let arch = Architecture {
        algorithm: RecoveryAlgorithm::Pkg,
        components: vec![
            Component {
                name: "a".into(),
                nodes: vec![0],
            },
            Component {
                name: "b".into(),
                nodes: vec![1],
            },
        ],
    };
    let heavy_smells = vec![
        SmellInstance {
            kind: SmellKind::DependencyCycle,
            severity: Severity::High,
            affected_components: vec!["a".into(), "b".into()],
            description: "cycle 1".into(),
            suggestion: "break".into(),
        },
        SmellInstance {
            kind: SmellKind::ConcernOverload,
            severity: Severity::High,
            affected_components: vec!["a".into(), "b".into()],
            description: "overload".into(),
            suggestion: "split".into(),
        },
    ];
    let m = compute_metrics(&arch, &g, &heavy_smells);
    assert_eq!(m.smell_discipline, 0.0);
    assert_eq!(m.principle_signals["AcyclicDependencies"], 0.0);
    assert_eq!(m.principle_signals["ResponsibilityFocus"], 0.0);
}

#[test]
fn metrics_analyze_architecture_all_algorithms_and_driver_ordering() {
    let g = ingest_rust_files(&[
        (
            "crates/core/src/lib.rs".into(),
            "pub fn core_a() {}\n".into(),
        ),
        (
            "crates/svc/src/lib.rs".into(),
            "use core::core_a;\npub fn svc_b() { core_a(); }\n".into(),
        ),
        (
            "crates/app/src/lib.rs".into(),
            "use svc::svc_b;\npub fn app_c() { svc_b(); }\n".into(),
        ),
    ]);
    for alg in ALL_ALGS {
        let full = analyze_architecture(&g, alg, Some(2));
        if matches!(alg, RecoveryAlgorithm::Pkg | RecoveryAlgorithm::Acdc) {
            assert!(!full.architecture.components.is_empty(), "alg={alg:?}");
        } else {
            assert_eq!(full.architecture.components.len(), 2, "alg={alg:?}");
        }
        let j = full.to_json();
        assert!(j.contains("BalancedArchitectureScore"));
        for w in full.metrics.risks.windows(2) {
            assert!(w[0].value <= w[1].value);
        }
        for w in full.metrics.strengths.windows(2) {
            assert!(w[0].value >= w[1].value);
        }
        for d in full
            .metrics
            .risks
            .iter()
            .chain(full.metrics.strengths.iter())
        {
            assert!((d.gap_to_ideal - (1.0 - d.value)).abs() < 1e-3);
        }
    }
}

// ---------------------------------------------------------------------------
// conformance.rs (5 tests)
// ---------------------------------------------------------------------------

#[test]
fn conformance_arch_style_parse_and_all_style_init_specs() {
    assert_eq!(ArchStyle::parse("LAYERED"), Ok(ArchStyle::Layered));
    assert_eq!(ArchStyle::parse("Hexagonal"), Ok(ArchStyle::Hexagonal));
    assert_eq!(ArchStyle::parse("clean"), Ok(ArchStyle::Clean));
    assert_eq!(ArchStyle::parse("MVC"), Ok(ArchStyle::Mvc));
    assert!(ArchStyle::parse("microkernel").is_err());

    let g = ingest_rust_files(&[
        ("crates/domain/src/lib.rs".into(), "pub fn d() {}\n".into()),
        (
            "crates/entities/src/lib.rs".into(),
            "pub fn e() {}\n".into(),
        ),
        ("crates/model/src/lib.rs".into(), "pub fn m() {}\n".into()),
        (
            "crates/adapters/src/lib.rs".into(),
            "pub fn ad() {}\n".into(),
        ),
        (
            "crates/frameworks/src/lib.rs".into(),
            "pub fn fw() {}\n".into(),
        ),
        ("crates/view/src/lib.rs".into(), "pub fn vw() {}\n".into()),
    ]);
    let arch = recover(&g, RecoveryAlgorithm::Pkg, None);

    let hex = init_spec(&arch, &g, ArchStyle::Hexagonal);
    assert!(hex
        .forbidden_deps
        .contains(&("domain".into(), "adapters".into())));
    let clean = init_spec(&arch, &g, ArchStyle::Clean);
    assert!(clean
        .forbidden_deps
        .contains(&("entities".into(), "frameworks".into())));
    let mvc = init_spec(&arch, &g, ArchStyle::Mvc);
    assert!(mvc
        .forbidden_deps
        .contains(&("model".into(), "view".into())));
}

#[test]
fn conformance_preview_impact_self_unknown_transitive_cycle_and_max_cycles() {
    let g = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "use b::fb;\npub fn fa() { fb(); }\n".into(),
        ),
        (
            "crates/b/src/lib.rs".into(),
            "use c::fc;\npub fn fb() { fc(); }\n".into(),
        ),
        ("crates/c/src/lib.rs".into(), "pub fn fc() {}\n".into()),
    ]);
    let arch = recover(&g, RecoveryAlgorithm::Pkg, None);
    let mut spec = init_spec(&arch, &g, ArchStyle::Layered);

    let self_edge = preview_impact(&spec, &arch, &g, "a", "a");
    assert!(self_edge.allowed);
    assert!(!self_edge.creates_cycle);

    let unknown = preview_impact(&spec, &arch, &g, "a", "nonexistent");
    assert!(!unknown.allowed);

    // Transitive cycle: a -> b -> c already exists, so c -> a closes a 3-node cycle.
    let cyc = preview_impact(&spec, &arch, &g, "c", "a");
    assert!(!cyc.allowed);
    assert!(cyc.creates_cycle);
    assert!(cyc.cycle_path.contains(&"a".to_string()));
    assert!(cyc.cycle_path.contains(&"b".to_string()));
    assert!(cyc.cycle_path.contains(&"c".to_string()));

    // Allowing cycles permits the edge when not forbidden.
    spec.max_cycles = 1;
    let relaxed = preview_impact(&spec, &arch, &g, "c", "a");
    assert!(relaxed.creates_cycle);
    assert!(relaxed.allowed);
}

#[test]
fn conformance_propose_placement_empty_unknown_and_violation_penalty() {
    let empty_g = ingest_rust_files(&[]);
    let empty_arch = Architecture {
        algorithm: RecoveryAlgorithm::Pkg,
        components: vec![],
    };
    let empty_spec = init_spec(&empty_arch, &empty_g, ArchStyle::Layered);
    let ep = propose_placement(&empty_spec, &empty_arch, &empty_g, &[]);
    assert_eq!(ep.recommended_component, "root");

    let g = ingest_rust_files(&[
        (
            "crates/core/src/lib.rs".into(),
            "pub fn core_fn() {}\n".into(),
        ),
        (
            "crates/app/src/lib.rs".into(),
            "use core::core_fn;\npub fn app_fn() { core_fn(); }\n".into(),
        ),
    ]);
    let arch = recover(&g, RecoveryAlgorithm::Pkg, None);
    let mut spec = init_spec(&arch, &g, ArchStyle::Layered);
    spec.forbidden_deps.insert(("core".into(), "app".into()));

    // Unknown dependencies are safely ignored without panicking.
    let p_unk = propose_placement(&spec, &arch, &g, &["does_not_exist".into()]);
    assert!(!p_unk.recommended_component.is_empty());

    // Targeting "app" should recommend "app" rather than "core" (which is forbidden from depending on app).
    let p_app = propose_placement(&spec, &arch, &g, &["app_fn".into()]);
    assert_eq!(p_app.recommended_component, "app");
}

#[test]
fn conformance_check_architecture_pass_warn_fail_statuses() {
    let g = ingest_rust_files(&[
        (
            "crates/core/src/lib.rs".into(),
            "pub fn core_fn() {}\n".into(),
        ),
        (
            "crates/app/src/lib.rs".into(),
            "use core::core_fn;\npub fn app_fn() { core_fn(); }\n".into(),
        ),
    ]);
    let arch = recover(&g, RecoveryAlgorithm::Pkg, None);

    let mut pass_spec = init_spec(&arch, &g, ArchStyle::Layered);
    pass_spec.min_balanced_score = 0.0;
    let pass_res = check_architecture(&pass_spec, &arch, &g);
    assert_eq!(pass_res.status, CheckStatus::Pass);
    assert!(pass_res.violations.is_empty());

    let mut warn_spec = pass_spec.clone();
    warn_spec.min_balanced_score = 0.9999;
    let warn_res = check_architecture(&warn_spec, &arch, &g);
    assert_eq!(warn_res.status, CheckStatus::Warn);
    assert!(!warn_res.violations.is_empty());

    let mut fail_spec = pass_spec;
    fail_spec
        .forbidden_deps
        .insert(("app".into(), "core".into()));
    let fail_res = check_architecture(&fail_spec, &arch, &g);
    assert_eq!(fail_res.status, CheckStatus::Fail);
}

#[test]
fn conformance_remediate_and_all_json_serializers() {
    let g = ingest_rust_files(&[
        (
            "crates/a/src/lib.rs".into(),
            "use b::fb;\npub fn fa() { fb(); }\n".into(),
        ),
        (
            "crates/b/src/lib.rs".into(),
            "use a::fa;\npub fn fb() { fa(); }\n".into(),
        ),
    ]);
    let arch = recover(&g, RecoveryAlgorithm::Pkg, None);
    let mut spec = init_spec(&arch, &g, ArchStyle::Layered);
    spec.min_balanced_score = 0.99;

    let items = remediate(&spec, &arch, &g);
    assert!(!items.is_empty());
    let rem_j = remediations_to_json(&items);
    assert!(rem_j.contains("\"priority\":1"));

    assert!(spec.to_json().contains("\"style\":\"layered\""));
    assert!(check_architecture(&spec, &arch, &g)
        .to_json()
        .contains("\"status\":\"FAIL\""));
    assert!(preview_impact(&spec, &arch, &g, "a", "b")
        .to_json()
        .contains("\"allowed\":"));
    assert!(propose_placement(&spec, &arch, &g, &["fa".into()])
        .to_json()
        .contains("\"recommended_component\":"));
}

// ---------------------------------------------------------------------------
// context.rs (4 tests)
// ---------------------------------------------------------------------------

#[test]
fn context_cone_direction_parse_downstream_both_and_depth_zero() {
    assert_eq!(ConeDirection::parse("in"), Ok(ConeDirection::Upstream));
    assert_eq!(ConeDirection::parse("CALLERS"), Ok(ConeDirection::Upstream));
    assert_eq!(ConeDirection::parse("out"), Ok(ConeDirection::Downstream));
    assert_eq!(
        ConeDirection::parse("callees"),
        Ok(ConeDirection::Downstream)
    );
    assert_eq!(ConeDirection::parse("both"), Ok(ConeDirection::Both));
    assert!(ConeDirection::parse("sideways").is_err());

    let g = ingest_rust_files(&[(
        "crates/a/src/lib.rs".into(),
        "pub fn top() {\n    mid();\n}\npub fn mid() {\n    leaf();\n}\npub fn leaf() {\n    top();\n}\n".into(),
    )]);
    let mid = find_node(&g, "mid");
    let leaf = find_node(&g, "leaf");
    let top = find_node(&g, "top");

    let d0 = dependency_cone(&g, &[mid, mid, 9999], ConeDirection::Both, 0);
    assert_eq!(d0.len(), 1);
    assert_eq!((d0[0].id, d0[0].depth), (mid, 0));

    let down = dependency_cone(&g, &[mid], ConeDirection::Downstream, 1);
    assert!(down.iter().any(|n| n.id == leaf && n.depth == 1));
    assert!(!down.iter().any(|n| n.id == top));

    let both = dependency_cone(&g, &[mid], ConeDirection::Both, 10);
    assert!(both.iter().any(|n| n.id == top));
    assert!(both.iter().any(|n| n.id == leaf));
    for w in both.windows(2) {
        assert!((w[0].depth, w[0].id) <= (w[1].depth, w[1].id));
    }
}

#[test]
fn context_diff_impact_suffix_match_empty_and_missing_path() {
    let g = ingest_rust_files(&[
        (
            "crates/core/src/lib.rs".into(),
            "pub fn core_op() {}\n".into(),
        ),
        (
            "crates/mid/src/lib.rs".into(),
            "use core::core_op;\npub fn mid_op() {\n    core_op();\n}\n".into(),
        ),
        (
            "crates/top/src/lib.rs".into(),
            "use mid::mid_op;\npub fn top_op() {\n    mid_op();\n}\n".into(),
        ),
    ]);
    let arch = recover(&g, RecoveryAlgorithm::Pkg, None);

    let empty_j = diff_impact_json(&arch, &g, &[]);
    assert!(
        empty_j.contains("\"affected_components\":[]"),
        "got: {empty_j}"
    );

    let miss_j = diff_impact_json(&arch, &g, &["does/not/exist.rs".into()]);
    assert!(
        miss_j.contains("\"affected_components\":[]"),
        "got: {miss_j}"
    );

    let hit_j = diff_impact_json(&arch, &g, &["core/src/lib.rs".into()]);
    assert!(hit_j.contains("core"));
    assert!(hit_j.contains("mid"));
    assert!(hit_j.contains("top"));
}

#[test]
fn context_for_task_and_api_surface_empty_and_component_filters() {
    let empty_g = ingest_rust_files(&[]);
    let empty_arch = recover(&empty_g, RecoveryAlgorithm::Pkg, None);
    let task_empty = context_for_task_json(&empty_g, "auth token", 0);
    assert!(!task_empty.is_empty());

    let api_empty = api_surface_json(&empty_arch, &empty_g, None);
    assert!(api_empty.contains("\"total_symbols\":0"));

    let g = ingest_rust_files(&[
        (
            "crates/auth/src/lib.rs".into(),
            "pub fn verify_jwt() {}\n".into(),
        ),
        (
            "crates/bill/src/lib.rs".into(),
            "pub fn create_invoice() {}\n".into(),
        ),
    ]);
    let arch = recover(&g, RecoveryAlgorithm::Pkg, None);
    let t1 = context_for_task_json(&g, "verify jwt", 5);
    let t2 = context_for_task_json(&g, "verify jwt", 5);
    assert_eq!(t1, t2);
    assert!(t1.contains("auth/src/lib.rs"));

    let api_auth = api_surface_json(&arch, &g, Some("auth"));
    assert!(api_auth.contains("verify_jwt"));
    assert!(!api_auth.contains("create_invoice"));

    let api_missing = api_surface_json(&arch, &g, Some("nope"));
    assert!(api_missing.contains("\"total_symbols\":0"));
}

#[test]
fn context_explain_error_changelog_rename_and_mermaid_sanitization() {
    let base_g = ingest_rust_files(&[
        (
            "crates/old/src/lib.rs".into(),
            "pub fn alpha() {}\npub fn beta() {}\n".into(),
        ),
        ("crates/keep/src/lib.rs".into(), "pub fn stay() {}\n".into()),
    ]);
    let base_arch = Architecture {
        algorithm: RecoveryAlgorithm::Pkg,
        components: vec![
            Component {
                name: "old-name".into(),
                nodes: vec![find_node(&base_g, "alpha"), find_node(&base_g, "beta")],
            },
            Component {
                name: "keep/mod".into(),
                nodes: vec![find_node(&base_g, "stay")],
            },
        ],
    };
    assert!(explain_component_json(&base_arch, &base_g, "missing").is_err());
    let exp = explain_component_json(&base_arch, &base_g, "old-name").unwrap();
    assert!(exp.contains("\"cluster_factor\":0.0000"));

    // Rename "old-name" -> "new-name" with 100% overlapping entities (Jaccard = 1.0).
    let head_arch = Architecture {
        algorithm: RecoveryAlgorithm::Pkg,
        components: vec![
            Component {
                name: "new-name".into(),
                nodes: base_arch.components[0].nodes.clone(),
            },
            Component {
                name: "keep/mod".into(),
                nodes: base_arch.components[1].nodes.clone(),
            },
        ],
    };
    let cl = changelog_architecture_json(&base_arch, &base_g, &head_arch, &base_g);
    assert!(cl.contains("\"from\":\"old-name\",\"to\":\"new-name\",\"jaccard\":1.0000"));

    let mmd = export_mermaid(&head_arch, &base_g);
    assert!(mmd.contains("new_name[\"new-name"));
    assert!(mmd.contains("keep_mod[\"keep/mod"));
    assert!(export_dot(&head_arch, &base_g).contains("digraph architecture"));
    assert!(export_rsf(&head_arch, &base_g).contains("contain "));
}
