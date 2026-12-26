//! Calibration and red-team tests for Alien/Lisp self-recursion loop depth
//! and `RuleCategory::Perf` (`HygieneRuleKind::QuadraticAccumulator`).

use rulite_codegraph::arcade::{build_report, perf_hotspot_score};
use rulite_codegraph::error_hygiene::{
    rule_catalog, scan_files_with_config, scan_source_error_hygiene, scan_source_with_config,
    HygieneRuleKind, RuleCategory, StaticCheckConfig,
};
use rulite_codegraph::ingest_alien::ingest_alien_files;
use rulite_codegraph::perf_rules::{attach_graph_context, sort_perf_findings_by_impact};
use rulite_codegraph::NodeKind;

fn perf_config() -> StaticCheckConfig {
    StaticCheckConfig {
        enabled_categories: [RuleCategory::Perf].into_iter().collect(),
    }
}

fn fn_complexity(
    g: &rulite_codegraph::CodeGraph,
    name: &str,
) -> rulite_codegraph::complexity::FnComplexity {
    let id = (0..g.node_count() as u32)
        .find(|&id| g.kind_of(id) == NodeKind::Function && g.name_of(id) == name)
        .unwrap_or_else(|| panic!("missing function `{name}`"));
    g.complexity_of(id)
}

#[test]
fn rule_catalog_registers_quadratic_accumulator_under_perf() {
    let desc = rule_catalog()
        .iter()
        .find(|r| r.id == "quadratic-accumulator")
        .expect("quadratic-accumulator must be registered in rule_catalog");
    assert_eq!(desc.category, RuleCategory::Perf);
    assert!(desc.active);
    assert_eq!(
        HygieneRuleKind::QuadraticAccumulator.as_str(),
        "quadratic-accumulator"
    );
    assert_eq!(
        HygieneRuleKind::QuadraticAccumulator.category(),
        RuleCategory::Perf
    );
}

#[test]
fn self_recursion_sets_loop_depth_without_double_counting_or_shadowing_fps() {
    let src = r#"
;; Plain tail recursion with 2 sibling recursive branches: depth MUST be 1, not 2.
(def branch-rec (xs acc)
  (cond
    ((null xs) (reverse acc))
    ((eq (car xs) 'a) (branch-rec (cdr xs) (cons 1 acc)))
    (t (branch-rec (cdr xs) (cons 2 acc)))))

;; Direct self-recursion inside an explicit loop: depth MUST be 2 (enclosing 1 + 1).
(def loop-plus-rec (xs)
  (for (x xs)
    (loop-plus-rec (cdr x))))

;; Def- / defun / defun-local all track self-recursion.
(def- priv-rec (n) (if (fx<= n 0) 0 (priv-rec (fx- n 1))))
(defun cl-rec (n) (if (fx<= n 0) 0 (cl-rec (fx- n 1))))
(defun-local cl-priv-rec (n) (if (fx<= n 0) 0 (cl-priv-rec (fx- n 1))))

;; Macros are excluded from self-recursion loop depth.
(defmacro mac-rec (n) (if (fx<= n 0) 0 (mac-rec (fx- n 1))))

;; Shadowed by parameter: MUST NOT count as self-recursion.
(def shadow-param (shadow-param)
  (shadow-param 1))

;; Shadowed by let binding: body call is shadowed (loop_depth 0).
(def shadow-let (x)
  (let ((shadow-let (lambda (y) y)))
    (shadow-let x)))

;; Parallel `let` init sees OUTER scope -> DOES count as self-recursion (loop_depth 1),
;; while body call is shadowed.
(def shadow-par-let-init (n)
  (let ((shadow-par-let-init (if (fx<= n 0) 0 (shadow-par-let-init (fx- n 1)))))
    (shadow-par-let-init 0)))

;; Shadowed by lambda parameter: MUST NOT count as self-recursion.
(def shadow-lambda (x)
  ((lambda (shadow-lambda) (shadow-lambda x)) (lambda (y) y)))

;; Non-recursive function: loop_depth 0.
(def non-rec (a b) (append a b))
"#;

    let g = ingest_alien_files(&[("src/rec.aln".to_string(), src.to_string())]);
    assert_eq!(fn_complexity(&g, "branch-rec").max_loop_depth, 1);
    assert_eq!(fn_complexity(&g, "loop-plus-rec").max_loop_depth, 2);
    assert_eq!(fn_complexity(&g, "priv-rec").max_loop_depth, 1);
    assert_eq!(fn_complexity(&g, "cl-rec").max_loop_depth, 1);
    assert_eq!(fn_complexity(&g, "cl-priv-rec").max_loop_depth, 1);
    assert_eq!(fn_complexity(&g, "mac-rec").max_loop_depth, 0);
    assert_eq!(fn_complexity(&g, "shadow-param").max_loop_depth, 0);
    assert_eq!(fn_complexity(&g, "shadow-let").max_loop_depth, 0);
    assert_eq!(fn_complexity(&g, "shadow-par-let-init").max_loop_depth, 1);
    assert_eq!(fn_complexity(&g, "shadow-lambda").max_loop_depth, 0);
    assert_eq!(fn_complexity(&g, "non-rec").max_loop_depth, 0);

    // Ensure `perf_hotspot_score` matches the `8 * max_loop_depth^2` formula.
    let rep = build_report(&g);
    for h in &rep.perf_hotspots {
        assert_eq!(
            h.score,
            perf_hotspot_score(h.fan_in, h.cyclomatic, h.cognitive, h.max_loop_depth)
        );
    }
    let br_hs = rep
        .perf_hotspots
        .iter()
        .find(|h| h.name == "branch-rec")
        .expect("branch-rec should appear in perf_hotspots");
    assert_eq!(br_hs.max_loop_depth, 1);
    assert_eq!(
        br_hs.score,
        (br_hs.fan_in as u64 + 1) * (u64::from(br_hs.cyclomatic) + u64::from(br_hs.cognitive) + 8)
    );
}

#[test]
fn detects_core11_bound_hints_helpers_and_ranks_by_fan_in() {
    let ra = r#"
(def xa-air-ra-bridge-hcase-refs-insts (insts i n bmap bpvids vmap succs-acc ec-acc)
  (if (fx>= i n)
    (cons succs-acc ec-acc)
    (let ((refs (list nil nil)))
      (xa-air-ra-bridge-hcase-refs-insts
        insts (fx+ i 1) n bmap bpvids vmap
        (xa-append-fast succs-acc (car refs))
        (xa-append-fast ec-acc (cdr refs))))))
(def c1 (insts n) (xa-air-ra-bridge-hcase-refs-insts insts 0 n nil nil nil nil nil))
(def c2 (insts n) (xa-air-ra-bridge-hcase-refs-insts insts 0 n nil nil nil nil nil))
(def c3 (insts n) (xa-air-ra-bridge-hcase-refs-insts insts 0 n nil nil nil nil nil))
"#;
    let bounded = r#"
(def scan-capped (b nb next-id app-acc)
  (if (fx>= b nb)
    app-acc
    (let* ((nt (if (fx< next-id 60) (list b) nil))
           (ent (if (and (fx>= b 0) (fx< next-id 60)) (list b) nil))
           (callee (if (pairp ent) (nth 0 ent) nil)))
      (cond
        ((not (null nt))
         (scan-capped (fx+ b 1) nb (fx+ next-id 1) (xa-append-fast app-acc nt)))
        ((not (null callee))
         (scan-capped (fx+ b 1) nb (fx+ next-id 1) (xa-append-fast app-acc callee)))
        (t
         (scan-capped (fx+ b 1) nb next-id app-acc))))))
"#;
    let cold = r#"
(def placements-of (ps n acc)
  (cond ((null ps) (reverse acc))
        ((equal (car ps) n) (placements-of (cdr ps) n (cons (car ps) acc)))
        (t (placements-of (cdr ps) n acc))))
(def declared-placed (rs ps acc)
  (if (null rs)
    acc
    (let ((hits (placements-of ps (car rs) nil)))
      (declared-placed (cdr rs) ps (if (null hits) acc (append acc (list (car rs))))))))
"#;
    let str_and_mem = r#"
(def strip-pfx (s acc)
  (let ((i (string-find s "struct:" 0)))
    (if (< i 0) (cat acc s) (strip-pfx (sub s (+ i 7) (len s)) (cat acc (sub s 0 i))))))
(def append-uniq (xs ys)
  (cond ((null ys) xs)
        ((null (member (car ys) xs)) (append-uniq (append xs (list (car ys))) (cdr ys)))
        (t (append-uniq xs (cdr ys)))))
(def wrap-cat (items acc)
  (if (null items) acc (wrap-cat (cdr items) (cat "(op " acc " " (car items) ")"))))
"#;
    let files = vec![
        ("src/air/xa_air_ra.aln".to_string(), ra.to_string()),
        ("src/air/opt/capped.aln".to_string(), bounded.to_string()),
        ("lib/audio_rt/layout.aln".to_string(), cold.to_string()),
        ("tools/lean/fold.aln".to_string(), str_and_mem.to_string()),
    ];

    let g = ingest_alien_files(&files);
    let mut rep = scan_files_with_config(&files, &perf_config());
    attach_graph_context(&mut rep, &g);
    sort_perf_findings_by_impact(&mut rep);

    // CORE-11: both xa-append-fast sites detected and ranked #1/#2 (fan_in = 3, unbounded).
    let c11: Vec<_> = rep
        .findings
        .iter()
        .enumerate()
        .filter(|(_, f)| f.enclosing_fn.as_deref() == Some("xa-air-ra-bridge-hcase-refs-insts"))
        .collect();
    assert_eq!(c11.len(), 2, "expected 2 CORE-11 hits, got {c11:?}");
    assert_eq!(c11[0].0, 0);
    assert_eq!(c11[1].0, 1);
    assert_eq!(c11[0].1.line, 8);
    assert_eq!(c11[1].1.line, 9);
    assert_eq!(c11[0].1.fan_in, Some(3));
    assert!(c11[0].1.bound_hint.is_none());

    // Bounded guard hint propagated both directly (`nt`) and across 1-hop (`ent` -> `callee`).
    let capped_hits: Vec<_> = rep
        .findings
        .iter()
        .filter(|f| f.enclosing_fn.as_deref() == Some("scan-capped"))
        .collect();
    assert_eq!(
        capped_hits.len(),
        2,
        "expected 2 bounded hits, got {capped_hits:?}"
    );
    assert!(capped_hits
        .iter()
        .all(|f| f.bound_hint.as_deref() == Some("bounded-hint: guarded by (fx< next-id 60)")));

    // Intra-file linear helper `placements-of` + snoc `append`.
    let dp_hits: Vec<_> = rep
        .findings
        .iter()
        .filter(|f| f.enclosing_fn.as_deref() == Some("declared-placed"))
        .collect();
    assert!(
        dp_hits.iter().any(|f| f.snippet.contains("placements-of")),
        "missing helper hit: {dp_hits:?}"
    );
    assert!(
        dp_hits.iter().any(|f| f.snippet.contains("append")),
        "missing append hit: {dp_hits:?}"
    );

    // `cat` (including non-first arg), `sub` suffix slice, and `member` + snoc `append`.
    let sp_hits: Vec<_> = rep
        .findings
        .iter()
        .filter(|f| f.enclosing_fn.as_deref() == Some("strip-pfx"))
        .collect();
    assert_eq!(sp_hits.len(), 2, "got {sp_hits:?}");
    let au_hits: Vec<_> = rep
        .findings
        .iter()
        .filter(|f| f.enclosing_fn.as_deref() == Some("append-uniq"))
        .collect();
    assert_eq!(au_hits.len(), 2, "got {au_hits:?}");
    let wc_hits: Vec<_> = rep
        .findings
        .iter()
        .filter(|f| f.enclosing_fn.as_deref() == Some("wrap-cat"))
        .collect();
    assert_eq!(wc_hits.len(), 1, "got {wc_hits:?}");
}

#[test]
fn negative_controls_emit_zero_false_positives() {
    let clean = r#"
;; 1. Already-fixed cons + single reverse at base case.
(def push-blk-samples (bufs vals acc)
  (if (null bufs)
    (reverse acc)
    (push-blk-samples (cdr bufs) (cdr vals) (cons (cons (car vals) (car bufs)) acc))))

;; 2. strbuf accumulation + fixed 2-byte cons pair (lakehouse.aln pattern).
(def bytes-to-hex (bs i n acc)
  (if (fx>= i n)
    (bytes-concat (reverse acc))
    (let* ((b (byte bs i))
           (hc (fxshr b 4))
           (lc (fxand b 15)))
      (bytes-to-hex bs (fx+ i 1) n (cons (cat (bytes-byte hc) (bytes-byte lc)) acc)))))

(def sb-loop (xs sb)
  (if (null xs)
    (strbuf-finish! sb)
    (sb-loop (cdr xs) (strbuf-push-byte! (strbuf-push-slice! sb (car xs) 0 1) 10))))

;; 3. xa-rev-prepend + single reverse.
(def rev-acc-loop (xs acc)
  (if (null xs) (reverse acc) (rev-acc-loop (cdr xs) (xa-rev-prepend (car xs) acc))))

;; 4. HAMT / map seen checks (tp4_awq_engine / xa_air_rt).
(def collect-rrs-go (bs seen rev)
  (if (null bs)
    (reverse rev)
    (let ((rr (car bs)))
      (if (has seen rr)
        (collect-rrs-go (cdr bs) seen rev)
        (collect-rrs-go (cdr bs) (put seen rr t) (cons rr rev))))))

;; 5. Self-recursive linear-scan helper must NOT flag itself.
(def xa-air-rt-in-list-p (x xs)
  (cond ((null xs) nil)
        ((equal x (car xs)) t)
        (t (xa-air-rt-in-list-p x (cdr xs)))))

;; 6. Constant quoted list membership check.
(def check-op (xs)
  (if (null xs) nil
    (let ((ok (member (car xs) '(add sub mul))))
      (check-op (cdr xs)))))

;; 7. Non-recursive one-shot append / cat.
(def one-shot (a b) (cat (append a b) "done"))

;; 8. Quoted literals, comments, and string literals inside a recursive fn.
(def decoy (xs acc)
  ;; (append acc xs)
  ;; (cat acc xs)
  (if (null xs)
    (let ((s "(append acc xs)")
          (q '(append acc xs)))
      (cons s q))
    (decoy (cdr xs) (cons (car xs) acc))))

;; 9. Base-case-only append/cat must NOT fire.
(def base-only (xs acc)
  (if (null xs)
    (append acc (list (cat acc "end")))
    (base-only (cdr xs) (cons (car xs) acc))))
"#;
    let rep = scan_source_with_config("src/clean.aln", clean, &perf_config());
    assert!(
        rep.findings.is_empty(),
        "expected 0 FPs on negative controls, got: {:?}",
        rep.findings
    );

    // `scan_source_error_hygiene` remains strictly ErrorHygiene-only (0 findings on .aln).
    assert!(scan_source_error_hygiene("src/clean.aln", "(append a b)")
        .findings
        .is_empty());

    // Disabling Perf suppresses QuadraticAccumulator completely.
    let hygiene_only = StaticCheckConfig {
        enabled_categories: [RuleCategory::ErrorHygiene].into_iter().collect(),
    };
    let bad = "(def f (xs acc) (if (null xs) acc (f (cdr xs) (append acc (car xs)))))";
    assert!(scan_source_with_config("src/bad.aln", bad, &hygiene_only)
        .findings
        .is_empty());
    assert_eq!(
        scan_source_with_config("src/bad.aln", bad, &perf_config())
            .findings
            .len(),
        1
    );
}

#[test]
fn deep_nesting_and_file_order_are_panic_free_and_deterministic() {
    let mut deep = String::new();
    for _ in 0..400 {
        deep.push('(');
    }
    deep.push_str("append acc x");
    for _ in 0..400 {
        deep.push(')');
    }
    let _ = scan_source_with_config("src/deep.aln", &deep, &perf_config());

    let f1 = (
        "b.aln".to_string(),
        "(def g (xs acc) (if (null xs) acc (g (cdr xs) (append acc (car xs)))))".to_string(),
    );
    let f2 = (
        "a.aln".to_string(),
        "(def f (xs acc) (if (null xs) acc (f (cdr xs) (cat acc (car xs)))))".to_string(),
    );
    let mut r1 = scan_files_with_config(&[f1.clone(), f2.clone()], &perf_config());
    let mut r2 = scan_files_with_config(&[f2, f1], &perf_config());
    sort_perf_findings_by_impact(&mut r1);
    sort_perf_findings_by_impact(&mut r2);
    assert_eq!(r1, r2);
    assert_eq!(r1.findings.len(), 2);
}

#[test]
#[ignore = "requires local read-only alienlang/alien ac850432b1 snapshot at /private/tmp/alien-ro-ac850432b1"]
fn real_alien_ac850432b1_calibration() {
    let root = std::path::Path::new("/private/tmp/alien-ro-ac850432b1");
    let mut files = Vec::new();
    for sub in ["src", "lib", "tools", "ext"] {
        let dir = root.join(sub);
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = std::fs::read_dir(&d) {
                let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
                entries.sort_by_key(|e| e.file_name());
                for e in entries {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.extension().and_then(|x| x.to_str()) == Some("aln") {
                        let rel = p
                            .strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/");
                        if let Ok(s) = std::fs::read_to_string(&p) {
                            files.push((rel, s));
                        }
                    }
                }
            }
        }
    }
    let g = ingest_alien_files(&files);
    let mut rep = scan_files_with_config(&files, &perf_config());
    attach_graph_context(&mut rep, &g);
    sort_perf_findings_by_impact(&mut rep);

    let has = |path: &str, f: &str| {
        rep.findings
            .iter()
            .any(|x| x.path == path && x.enclosing_fn.as_deref() == Some(f))
    };
    assert!(has(
        "src/air/xa_air_ra.aln",
        "xa-air-ra-bridge-hcase-refs-insts"
    ));
    assert!(has(
        "src/xa_comp_mod_obj.aln",
        "xa-obj-sanitize-modname-loop"
    ));
    assert!(has(
        "src/comp/xa_comp_newtype.aln",
        "xa-nt-strip-struct-pfx"
    ));
    assert!(has("src/xa_air_opt_vec_alias.aln", "xa-air-opt-cp-rw-blks"));
    assert!(has("lib/audio_rt/cert_emit.aln", "append-uniq"));
    assert!(has("lib/audio_rt/layout.aln", "declared-placed"));
    assert!(has(
        "tools/lean/boxed/xa_lean_values.aln",
        "xal-emit-map-lit"
    ));
    assert!(!has("lib/audio_rt/sched.aln", "push-blk-samples"));
    assert!(!has("src/air/rt/xa_air_rt.aln", "xa-air-rt-scan-mut-loop"));
    assert!(!has(
        "lib/ml/models_mods/tp4_awq_engine.aln",
        "collect-rrs-go"
    ));
}
