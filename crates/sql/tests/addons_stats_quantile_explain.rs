//! Integration tests for #498 SQL add-ons:
//! - Statistical aggregates backed by `rulite-stats` (Sterbenz-shift exactness):
//!   `STDDEV`/`STDDEV_SAMP`, `STDDEV_POP`, `VARIANCE`/`VAR_SAMP`, `VAR_POP`,
//!   `SKEWNESS`, `KURTOSIS` (population excess kurtosis).
//! - Quantile aggregate backed by `rulite-zonemap::TDigest`:
//!   `APPROX_QUANTILE(col, q)` (compression `100`, fail-closed validation).
//! - Deterministic `EXPLAIN [QUERY PLAN] <SELECT ...>` plan rows.

use rulite_sql::{ExecResult, SqlDb, SqlError, Value};

#[derive(Clone, Copy)]
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn uniform_f64(&mut self, lo: f64, hi: f64) -> f64 {
        let u = ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        lo + u * (hi - lo)
    }
}

fn rows(db: &mut SqlDb, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql).unwrap() {
        ExecResult::Rows(r) => r,
        other => panic!("expected Rows for `{sql}`, got {other:?}"),
    }
}

fn num_val(v: &Value) -> f64 {
    match v {
        Value::Num(n) => *n,
        other => panic!("expected Num, got {other:?}"),
    }
}

fn naive_welford(values: &[f64]) -> (f64, f64, f64, f64) {
    let mut k = 2.0_f64;
    let mut mu = values[0];
    let mut s2 = 0.0_f64;
    let mut s3 = 0.0_f64;
    let mut s4 = 0.0_f64;
    for &x in &values[1..] {
        let d = x - mu;
        let u = d / k;
        let u2 = u * u;
        let w = (d * u) * (k - 1.0);
        s4 += w * u2 * (k * (k - 3.0) + 3.0) + (6.0 * u2 * s2 - 4.0 * u * s3);
        s3 += u * (w * (k - 2.0) - 3.0 * s2);
        s2 += w;
        mu += u;
        k += 1.0;
    }
    let n = values.len() as f64;
    let skew = ((s3 / s2) / s2.sqrt()) * n.sqrt();
    let kurt = (n * (s4 / s2)) / s2 - 3.0;
    (s2 / n, s2 / (n - 1.0), skew, kurt)
}

fn exact_ref_moments(values: &[f64]) -> (f64, f64, f64, f64) {
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    let mut m2 = 0.0;
    let mut m3 = 0.0;
    let mut m4 = 0.0;
    for &x in values {
        let d = x - mean;
        let d2 = d * d;
        m2 += d2;
        m3 += d2 * d;
        m4 += d2 * d2;
    }
    let var_pop = m2 / n;
    let var_samp = m2 / (n - 1.0);
    let skew = ((m3 / m2) / m2.sqrt()) * n.sqrt();
    let kurt = (n * (m4 / m2)) / m2 - 3.0;
    (var_pop, var_samp, skew, kurt)
}

fn exact_sorted_quantile(sorted: &[f64], q: f64) -> f64 {
    let n = sorted.len();
    assert!(n > 0);
    let rank = q * ((n - 1) as f64);
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = rank - (lo as f64);
        sorted[lo] + (sorted[hi] - sorted[lo]) * frac
    }
}

fn plan_pairs(db: &mut SqlDb, sql: &str) -> Vec<(String, String)> {
    rows(db, sql)
        .into_iter()
        .map(|r| {
            assert_eq!(r.len(), 2, "EXPLAIN row must have (step, detail): {r:?}");
            match (&r[0], &r[1]) {
                (Value::Text(s), Value::Text(d)) => (s.clone(), d.clone()),
                other => panic!("expected (Text, Text) EXPLAIN row, got {other:?}"),
            }
        })
        .collect()
}

fn find_step<'a>(plan: &'a [(String, String)], step: &str) -> &'a str {
    plan.iter()
        .find(|(s, _)| s == step)
        .map(|(_, d)| d.as_str())
        .unwrap_or_else(|| panic!("missing step `{step}` in plan {plan:?}"))
}

#[test]
fn stats_aggregates_sterbenz_1e16_exact_vs_naive_welford() {
    let n = 2_000usize;
    let unshifted: Vec<f64> = (0..n)
        .map(|i| (2 * ((i * 7919 + 123) % 500)) as f64)
        .collect();
    let shifted_pos: Vec<f64> = unshifted.iter().map(|&v| 1e16 + v).collect();
    let shifted_neg: Vec<f64> = unshifted.iter().map(|&v| -1e16 - v).collect();

    let (ref_vp, ref_vs, ref_skew, ref_kurt) = exact_ref_moments(&unshifted);
    let (naive_vp, _, naive_skew, _) = naive_welford(&shifted_pos);
    let naive_m2_err = (naive_vp - ref_vp).abs() * (n as f64);
    assert!(
        naive_m2_err > 100_000.0,
        "expected catastrophic naive Welford M2 error on 1e16 offset, got {naive_m2_err}"
    );
    assert!(
        (naive_skew - ref_skew).abs() > 1e-3,
        "expected false skewness from naive Welford, got {}",
        naive_skew - ref_skew
    );

    let mut db = SqlDb::new();
    db.load_table_f64("s", &[("pos", &shifted_pos), ("neg", &shifted_neg)])
        .unwrap();

    let r = rows(
        &mut db,
        "SELECT STDDEV(pos), STDDEV_SAMP(pos), STDDEV_POP(pos), \
                VARIANCE(pos), VAR_SAMP(pos), VAR_POP(pos), \
                SKEWNESS(pos), KURTOSIS(pos) FROM s",
    );
    let row = &r[0];
    let sd = num_val(&row[0]);
    let sd_samp = num_val(&row[1]);
    let sd_pop = num_val(&row[2]);
    let var = num_val(&row[3]);
    let var_samp = num_val(&row[4]);
    let var_pop = num_val(&row[5]);
    let skew = num_val(&row[6]);
    let kurt = num_val(&row[7]);

    assert_eq!(
        sd.to_bits(),
        sd_samp.to_bits(),
        "STDDEV alias == STDDEV_SAMP"
    );
    assert_eq!(
        var.to_bits(),
        var_samp.to_bits(),
        "VARIANCE alias == VAR_SAMP"
    );
    assert!(
        ((var_pop - ref_vp).abs() / ref_vp) < 1e-13,
        "var_pop={var_pop} ref={ref_vp}"
    );
    assert!(
        ((var_samp - ref_vs).abs() / ref_vs) < 1e-13,
        "var_samp={var_samp} ref={ref_vs}"
    );
    assert!(((sd_pop - ref_vp.sqrt()).abs() / ref_vp.sqrt()) < 1e-13);
    assert!(((sd_samp - ref_vs.sqrt()).abs() / ref_vs.sqrt()) < 1e-13);
    assert!(
        (skew - ref_skew).abs() < 1e-12,
        "skew={skew} ref={ref_skew}"
    );
    assert!(
        (kurt - ref_kurt).abs() < 1e-12,
        "kurt={kurt} ref={ref_kurt}"
    );

    // Negative 1e16 offset flips skewness sign, preserves even moments.
    let rn = rows(
        &mut db,
        "SELECT VAR_POP(neg), VAR_SAMP(neg), SKEWNESS(neg), KURTOSIS(neg) FROM s",
    );
    assert!(((num_val(&rn[0][0]) - ref_vp).abs() / ref_vp) < 1e-13);
    assert!(((num_val(&rn[0][1]) - ref_vs).abs() / ref_vs) < 1e-13);
    assert!((num_val(&rn[0][2]) + ref_skew).abs() < 1e-12);
    assert!((num_val(&rn[0][3]) - ref_kurt).abs() < 1e-12);

    // Classic 4-element exact check at 1e16 offset: [0, 2, 4, 6] => var_pop=5, kurt=-1.36.
    db.load_table_f64(
        "tiny",
        &[("x", &[1e16, 1e16 + 2.0, 1e16 + 4.0, 1e16 + 6.0])],
    )
    .unwrap();
    let rt = rows(
        &mut db,
        "SELECT VAR_POP(x), VAR_SAMP(x), SKEWNESS(x), KURTOSIS(x) FROM tiny",
    );
    assert!((num_val(&rt[0][0]) - 5.0).abs() < 1e-12);
    assert!((num_val(&rt[0][1]) - (20.0 / 3.0)).abs() < 1e-12);
    assert!(num_val(&rt[0][2]).abs() < 1e-12);
    assert!((num_val(&rt[0][3]) - (-1.36)).abs() < 1e-12);
}

#[test]
fn empty_single_small_constant_text_and_nonfinite_semantics() {
    let mut db = SqlDb::new();
    db.execute("CREATE TABLE empty_t (x REAL, s TEXT)").unwrap();
    db.load_table_f64("one", &[("x", &[42.0])]).unwrap();
    db.load_table_f64("two", &[("x", &[10.0, 20.0])]).unwrap();
    db.load_table_f64("three", &[("x", &[1.0, 2.0, 6.0])])
        .unwrap();
    db.load_table_f64("constant", &[("x", &[7.0, 7.0, 7.0, 7.0, 7.0])])
        .unwrap();
    db.load_table_f64("has_nan", &[("x", &[1.0, f64::NAN, 3.0])])
        .unwrap();
    db.load_table_f64("has_inf", &[("x", &[1.0, f64::INFINITY, 3.0])])
        .unwrap();
    db.load_table_f64("overflow_t", &[("x", &[-1e308, 0.0, 1e308])])
        .unwrap();

    // Empty table: stats aggregates return SQL NULL; APPROX_QUANTILE fails closed.
    let re = rows(
        &mut db,
        "SELECT STDDEV(x), STDDEV_SAMP(x), STDDEV_POP(x), \
                VARIANCE(x), VAR_SAMP(x), VAR_POP(x), \
                SKEWNESS(x), KURTOSIS(x) FROM empty_t",
    );
    assert!(re[0].iter().all(|v| *v == Value::Null), "got {re:?}");
    assert!(matches!(
        db.execute("SELECT APPROX_QUANTILE(x, 0.5) FROM empty_t"),
        Err(SqlError::Type(_))
    ));

    // Single row: pop variance/stddev = 0, sample/skew/kurtosis = NULL, quantile = 42.
    let r1 = rows(
        &mut db,
        "SELECT STDDEV_POP(x), VAR_POP(x), STDDEV(x), VAR_SAMP(x), \
                SKEWNESS(x), KURTOSIS(x), \
                APPROX_QUANTILE(x, 0), APPROX_QUANTILE(x, 0.5), APPROX_QUANTILE(x, 1) FROM one",
    );
    assert_eq!(r1[0][0], Value::Num(0.0));
    assert_eq!(r1[0][1], Value::Num(0.0));
    assert_eq!(r1[0][2], Value::Null);
    assert_eq!(r1[0][3], Value::Null);
    assert_eq!(r1[0][4], Value::Null);
    assert_eq!(r1[0][5], Value::Null);
    assert_eq!(r1[0][6], Value::Num(42.0));
    assert_eq!(r1[0][7], Value::Num(42.0));
    assert_eq!(r1[0][8], Value::Num(42.0));

    // Two rows: var_pop=25, var_samp=50, skew/kurt=NULL.
    let r2 = rows(
        &mut db,
        "SELECT VAR_POP(x), VAR_SAMP(x), STDDEV_POP(x), STDDEV_SAMP(x), \
                SKEWNESS(x), KURTOSIS(x) FROM two",
    );
    assert!((num_val(&r2[0][0]) - 25.0).abs() < 1e-12);
    assert!((num_val(&r2[0][1]) - 50.0).abs() < 1e-12);
    assert!((num_val(&r2[0][2]) - 5.0).abs() < 1e-12);
    assert!((num_val(&r2[0][3]) - 50.0_f64.sqrt()).abs() < 1e-12);
    assert_eq!(r2[0][4], Value::Null);
    assert_eq!(r2[0][5], Value::Null);

    // Three rows: skewness defined, kurtosis NULL (needs n >= 4).
    let r3 = rows(&mut db, "SELECT SKEWNESS(x), KURTOSIS(x) FROM three");
    assert!(num_val(&r3[0][0]).is_finite());
    assert_eq!(r3[0][1], Value::Null);

    // Constant column: variance/stddev = 0; ZeroVariance yields NULL for skew/kurtosis.
    let rc = rows(
        &mut db,
        "SELECT STDDEV(x), STDDEV_POP(x), VARIANCE(x), VAR_POP(x), \
                SKEWNESS(x), KURTOSIS(x), APPROX_QUANTILE(x, 0.5) FROM constant",
    );
    assert_eq!(rc[0][0], Value::Num(0.0));
    assert_eq!(rc[0][1], Value::Num(0.0));
    assert_eq!(rc[0][2], Value::Num(0.0));
    assert_eq!(rc[0][3], Value::Num(0.0));
    assert_eq!(rc[0][4], Value::Null);
    assert_eq!(rc[0][5], Value::Null);
    assert_eq!(rc[0][6], Value::Num(7.0));

    // TEXT column rejected with SqlError::Type.
    for q in [
        "SELECT STDDEV(s) FROM empty_t",
        "SELECT STDDEV_POP(s) FROM empty_t",
        "SELECT VARIANCE(s) FROM empty_t",
        "SELECT VAR_POP(s) FROM empty_t",
        "SELECT SKEWNESS(s) FROM empty_t",
        "SELECT KURTOSIS(s) FROM empty_t",
        "SELECT APPROX_QUANTILE(s, 0.5) FROM empty_t",
    ] {
        assert!(
            matches!(db.execute(q), Err(SqlError::Type(_))),
            "expected Type error for `{q}`"
        );
    }

    // Non-finite inputs and overflow fail closed (never swallowed as NULL).
    for q in [
        "SELECT STDDEV(x) FROM has_nan",
        "SELECT VAR_POP(x) FROM has_inf",
        "SELECT SKEWNESS(x) FROM overflow_t",
        "SELECT KURTOSIS(x) FROM overflow_t",
        "SELECT APPROX_QUANTILE(x, 0.5) FROM has_nan",
    ] {
        assert!(
            matches!(db.execute(q), Err(SqlError::Type(_))),
            "expected fail-closed Type error for `{q}`"
        );
    }

    // DISTINCT / wildcard / window / bad arity rejected.
    for q in [
        "SELECT STDDEV(DISTINCT x) FROM two",
        "SELECT STDDEV(*) FROM two",
        "SELECT SKEWNESS(x) OVER () FROM three",
        "SELECT VAR_POP(x, x) FROM two",
        "SELECT APPROX_QUANTILE(DISTINCT x, 0.5) FROM two",
        "SELECT APPROX_QUANTILE(*, 0.5) FROM two",
        "SELECT APPROX_QUANTILE(x, 0.5) OVER () FROM two",
    ] {
        assert!(db.execute(q).is_err(), "expected error for `{q}`");
    }
}

#[test]
fn approx_quantile_endpoints_accuracy_and_invalid_q_fail_closed() {
    let n = 20_000usize;
    let mut rng = Rng(0x2026_1230_0498_0001);
    let uniform: Vec<f64> = (0..n).map(|_| rng.uniform_f64(-500.0, 500.0)).collect();
    let skewed: Vec<f64> = (0..n)
        .map(|_| {
            let u = rng.uniform_f64(0.0, 1.0);
            u * u * u * 1000.0
        })
        .collect();

    let mut u_sorted = uniform.clone();
    u_sorted.sort_by(f64::total_cmp);
    let mut s_sorted = skewed.clone();
    s_sorted.sort_by(f64::total_cmp);

    let mut db = SqlDb::new();
    db.load_table_f64("d", &[("u", &uniform), ("s", &skewed)])
        .unwrap();

    let qs = [0.0, 0.01, 0.1, 0.25, 0.5, 0.75, 0.9, 0.95, 0.99, 1.0];
    let exprs: Vec<String> = qs
        .iter()
        .map(|q| format!("APPROX_QUANTILE(u, {q})"))
        .collect();
    let r = rows(&mut db, &format!("SELECT {} FROM d", exprs.join(", ")));
    let mut prev = f64::NEG_INFINITY;
    for (idx, &q) in qs.iter().enumerate() {
        let got = num_val(&r[0][idx]);
        let exact = exact_sorted_quantile(&u_sorted, q);
        if q == 0.0 || q == 1.0 {
            assert_eq!(got, exact, "endpoint q={q} must be exact");
        } else {
            let span = u_sorted[n - 1] - u_sorted[0];
            let err = (got - exact).abs() / span;
            assert!(
                err < 0.005,
                "uniform q={q}: got={got} exact={exact} norm_err={err:.5}"
            );
        }
        assert!(got >= prev, "quantiles must be monotone: {prev} > {got}");
        prev = got;
    }

    // Skewed distribution tail check + negative-zero q canonicalization.
    let rs = rows(
        &mut db,
        "SELECT APPROX_QUANTILE(s, -0.0), APPROX_QUANTILE(s, 0.5), \
                APPROX_QUANTILE(s, 0.95), APPROX_QUANTILE(s, 0.99), APPROX_QUANTILE(s, 1.0) FROM d",
    );
    assert_eq!(num_val(&rs[0][0]), s_sorted[0]);
    assert_eq!(num_val(&rs[0][4]), s_sorted[n - 1]);
    let s_span = s_sorted[n - 1] - s_sorted[0];
    for (col_idx, q) in [(1usize, 0.5), (2, 0.95), (3, 0.99)] {
        let got = num_val(&rs[0][col_idx]);
        let exact = exact_sorted_quantile(&s_sorted, q);
        assert!(
            (got - exact).abs() / s_span < 0.005,
            "skewed q={q}: got={got} exact={exact}"
        );
    }

    // Invalid q literals and wrong arities fail closed.
    for (sql, expect_kind) in [
        ("SELECT APPROX_QUANTILE(u, -0.0001) FROM d", "type"),
        ("SELECT APPROX_QUANTILE(u, -1) FROM d", "type"),
        ("SELECT APPROX_QUANTILE(u, 1.0001) FROM d", "type"),
        ("SELECT APPROX_QUANTILE(u, 100) FROM d", "type"),
        ("SELECT APPROX_QUANTILE(u, 1e500) FROM d", "parse"),
        ("SELECT APPROX_QUANTILE(u, '0.5') FROM d", "type"),
        ("SELECT APPROX_QUANTILE(u, NULL) FROM d", "unsupported"),
        ("SELECT APPROX_QUANTILE(u, NaN) FROM d", "unsupported"),
        ("SELECT APPROX_QUANTILE(u, s) FROM d", "unsupported"),
        (
            "SELECT APPROX_QUANTILE(u, 0.25 + 0.25) FROM d",
            "unsupported",
        ),
        ("SELECT APPROX_QUANTILE(u) FROM d", "schema"),
        ("SELECT APPROX_QUANTILE(u, 0.5, 100) FROM d", "schema"),
        // Empty filtered selection must fail closed.
        (
            "SELECT APPROX_QUANTILE(u, 0.5) FROM d WHERE u > 999999",
            "type",
        ),
    ] {
        let err = db
            .execute(sql)
            .expect_err(&format!("expected err for {sql}"));
        let ok = match expect_kind {
            "type" => matches!(err, SqlError::Type(_)),
            "parse" => matches!(err, SqlError::Parse(_)),
            "schema" => matches!(err, SqlError::Schema(_)),
            "unsupported" => matches!(err, SqlError::Unsupported(_)),
            _ => unreachable!(),
        };
        assert!(ok, "wrong error variant for `{sql}`: got {err:?}");
    }
}

#[test]
fn group_by_where_and_join_combinations() {
    let mut db = SqlDb::new();
    // g=1: single row (10)
    // g=2: constant 4 rows (5, 5, 5, 5)
    // g=3: 1e16 offset 4 rows (1e16, 1e16+2, 1e16+4, 1e16+6)
    // g=4: filtered out by WHERE keep >= 1
    let g = [1.0, 2.0, 2.0, 2.0, 2.0, 3.0, 3.0, 3.0, 3.0, 4.0];
    let keep = [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0];
    let x = [
        10.0,
        5.0,
        5.0,
        5.0,
        5.0,
        1e16,
        1e16 + 2.0,
        1e16 + 4.0,
        1e16 + 6.0,
        99.0,
    ];
    db.load_table_f64("m", &[("g", &g), ("keep", &keep), ("x", &x)])
        .unwrap();

    let grouped = rows(
        &mut db,
        "SELECT g, COUNT(*), STDDEV_POP(x), STDDEV_SAMP(x), VAR_POP(x), \
                SKEWNESS(x), KURTOSIS(x), APPROX_QUANTILE(x, 0.0), APPROX_QUANTILE(x, 1.0) \
         FROM m WHERE keep >= 1 GROUP BY g ORDER BY g",
    );
    assert_eq!(grouped.len(), 3);

    // g=1 singleton
    assert_eq!(grouped[0][0], Value::Num(1.0));
    assert_eq!(grouped[0][1], Value::Num(1.0));
    assert_eq!(grouped[0][2], Value::Num(0.0));
    assert_eq!(grouped[0][3], Value::Null);
    assert_eq!(grouped[0][4], Value::Num(0.0));
    assert_eq!(grouped[0][5], Value::Null);
    assert_eq!(grouped[0][6], Value::Null);
    assert_eq!(grouped[0][7], Value::Num(10.0));
    assert_eq!(grouped[0][8], Value::Num(10.0));

    // g=2 constant
    assert_eq!(grouped[1][0], Value::Num(2.0));
    assert_eq!(grouped[1][1], Value::Num(4.0));
    assert_eq!(grouped[1][2], Value::Num(0.0));
    assert_eq!(grouped[1][3], Value::Num(0.0));
    assert_eq!(grouped[1][4], Value::Num(0.0));
    assert_eq!(grouped[1][5], Value::Null);
    assert_eq!(grouped[1][6], Value::Null);
    assert_eq!(grouped[1][7], Value::Num(5.0));
    assert_eq!(grouped[1][8], Value::Num(5.0));

    // g=3 Sterbenz-shifted 1e16 offset
    assert_eq!(grouped[2][0], Value::Num(3.0));
    assert_eq!(grouped[2][1], Value::Num(4.0));
    assert!((num_val(&grouped[2][2]) - 5.0_f64.sqrt()).abs() < 1e-12);
    assert!((num_val(&grouped[2][3]) - (20.0_f64 / 3.0).sqrt()).abs() < 1e-12);
    assert!((num_val(&grouped[2][4]) - 5.0).abs() < 1e-12);
    assert!(num_val(&grouped[2][5]).abs() < 1e-12);
    assert!((num_val(&grouped[2][6]) - (-1.36)).abs() < 1e-12);
    assert_eq!(num_val(&grouped[2][7]), 1e16);
    assert_eq!(num_val(&grouped[2][8]), 1e16 + 6.0);

    // GROUP BY matching 0 rows returns empty row set (standard SQL).
    let none = rows(
        &mut db,
        "SELECT g, APPROX_QUANTILE(x, 0.5) FROM m WHERE keep = 9 GROUP BY g",
    );
    assert!(none.is_empty());

    // JOIN + stats + quantile
    db.load_table_f64("dim", &[("k", &[2.0, 3.0]), ("w", &[10.0, 20.0])])
        .unwrap();
    let j = rows(
        &mut db,
        "SELECT STDDEV_POP(dim.w), VAR_POP(dim.w), APPROX_QUANTILE(m.x, 0.0) \
         FROM m JOIN dim ON m.g = dim.k",
    );
    // 4 rows with w=10, 4 rows with w=20 => mean=15, var_pop=25, stddev_pop=5, min x=5
    assert!((num_val(&j[0][0]) - 5.0).abs() < 1e-12);
    assert!((num_val(&j[0][1]) - 25.0).abs() < 1e-12);
    assert_eq!(num_val(&j[0][2]), 5.0);
}

#[test]
fn explain_determinism_plan_accuracy_and_fail_closed() {
    let mut db = SqlDb::new();
    db.execute_script(
        "CREATE TABLE events (id INTEGER, cat TEXT, amount REAL);
         CREATE TABLE dims (code TEXT, label TEXT);
         INSERT INTO events VALUES (1, 'a', 10), (2, 'b', 20), (3, 'a', 30);
         INSERT INTO dims VALUES ('a', 'alpha'), ('b', 'beta');
         CREATE TABLE empty_t (v REAL);",
    )
    .unwrap();

    // 1. Determinism + SQLite EXPLAIN QUERY PLAN parity.
    let q =
        "EXPLAIN SELECT cat, SUM(amount) AS total, STDDEV(amount), APPROX_QUANTILE(amount, 0.95) \
             FROM events WHERE amount >= 10 GROUP BY cat ORDER BY total DESC LIMIT 2 OFFSET 0";
    let p1 = plan_pairs(&mut db, q);
    let p2 = plan_pairs(&mut db, q);
    assert_eq!(p1, p2, "EXPLAIN must be deterministic");
    let qp = plan_pairs(&mut db, &q.replace("EXPLAIN ", "EXPLAIN QUERY PLAN "));
    assert_eq!(p1, qp, "EXPLAIN QUERY PLAN matches EXPLAIN");
    assert!(find_step(&p1, "SCAN").contains("table=events"));
    assert!(find_step(&p1, "FILTER").contains("pushdown=none (row_filter)"));
    assert!(find_step(&p1, "GROUP_BY").contains("hash keys=[events.cat]"));
    assert!(find_step(&p1, "AGGREGATE").contains("rulite_stats::Moments(sterbenz,gathered)"));
    assert!(find_step(&p1, "AGGREGATE").contains("rulite_zonemap::TDigest(c=100,gathered)"));
    assert!(find_step(&p1, "PROJECTION").contains("SUM(events.amount) AS total"));
    assert!(find_step(&p1, "ORDER_BY").contains("total DESC"));
    assert!(find_step(&p1, "LIMIT").contains("limit=2 offset=0"));

    // 2. Pushdown detection: classic numeric filter_agg_multi vs mixed vs TEXT IN.
    let pf_multi = plan_pairs(
        &mut db,
        "EXPLAIN SELECT SUM(amount), AVG(amount) FROM events WHERE amount >= 10 AND amount <= 30",
    );
    assert!(find_step(&pf_multi, "FILTER").contains("pushdown=filter_agg_multi "));

    let pf_mixed = plan_pairs(
        &mut db,
        "EXPLAIN SELECT SUM(amount), STDDEV(amount) FROM events WHERE amount >= 10",
    );
    assert!(find_step(&pf_mixed, "FILTER").contains("pushdown=filter_agg_multi+row_filter"));

    let pf_in = plan_pairs(
        &mut db,
        "EXPLAIN SELECT SUM(amount) FROM events WHERE cat IN ('a', 'b')",
    );
    assert!(find_step(&pf_in, "FILTER").contains("pushdown=filter_agg_in "));

    // 3. Direct-slice global stats/quantile plan on unfiltered single table.
    let pf_direct = plan_pairs(
        &mut db,
        "EXPLAIN SELECT STDDEV_POP(amount), APPROX_QUANTILE(amount, 0.5) FROM events",
    );
    assert!(
        find_step(&pf_direct, "AGGREGATE").contains("rulite_stats::Moments(sterbenz,direct_slice)")
    );
    assert!(
        find_step(&pf_direct, "AGGREGATE").contains("rulite_zonemap::TDigest(c=100,direct_slice)")
    );

    // 4. JOIN (TEXT dict remap) + DISTINCT.
    let pj = plan_pairs(
        &mut db,
        "EXPLAIN SELECT DISTINCT events.id, dims.label FROM events JOIN dims ON events.cat = dims.code",
    );
    assert!(find_step(&pj, "JOIN").contains("inner hash_join_pairs"));
    assert!(find_step(&pj, "JOIN").contains("key_type=TEXT-dict-remap"));
    assert!(find_step(&pj, "DISTINCT").contains("hash_dedup"));

    // 5. EXPLAIN on empty table with APPROX_QUANTILE inspects schema/plan without failing on 0 rows.
    let pe = plan_pairs(
        &mut db,
        "EXPLAIN SELECT APPROX_QUANTILE(v, 0.5) FROM empty_t",
    );
    assert!(find_step(&pe, "SCAN").contains("rows=0"));

    // 6. EXPLAIN script mode matches execute().
    let script_res = db
        .execute_script("EXPLAIN SELECT id FROM events LIMIT 1;")
        .unwrap();
    assert_eq!(script_res.len(), 1);
    assert!(matches!(script_res[0], ExecResult::Rows(_)));

    // 7. Fail-closed unsupported syntax and invalid inner queries.
    for sql in [
        "EXPLAIN ANALYZE SELECT id FROM events",
        "EXPLAIN VERBOSE SELECT id FROM events",
        "EXPLAIN ESTIMATE SELECT id FROM events",
        "EXPLAIN FORMAT JSON SELECT id FROM events",
        "DESCRIBE SELECT id FROM events",
        "DESC events",
        "EXPLAIN INSERT INTO events VALUES (4, 'c', 40)",
        "EXPLAIN DELETE FROM events",
        "EXPLAIN CREATE TABLE x (a INTEGER)",
        "EXPLAIN SELECT id FROM events WHERE id = 1 OR id = 2",
        "EXPLAIN SELECT id, COUNT(*) FROM events",
    ] {
        assert!(
            matches!(db.execute(sql), Err(SqlError::Unsupported(_))),
            "expected Unsupported for `{sql}`"
        );
    }
    assert!(matches!(
        db.execute("EXPLAIN SELECT missing FROM events"),
        Err(SqlError::Schema(_))
    ));
    assert!(matches!(
        db.execute("EXPLAIN SELECT APPROX_QUANTILE(amount, 2.0) FROM events"),
        Err(SqlError::Type(_))
    ));
    assert!(matches!(
        db.execute("EXPLAIN SELECT id FROM events ORDER BY 9"),
        Err(SqlError::Schema(_))
    ));
}
