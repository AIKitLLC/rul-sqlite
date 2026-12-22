//! Machine-enforced Vitals & Deterministic Regression Lock Gate (#357).
//!
//! Reads `docs/vitals_lock.json` directly on every `cargo test --workspace` run
//! and enforces:
//! 1. Golden deterministic checksums for `ASOF JOIN` + checked `i128` TCA
//!    (cross-checked against both interleaved & partitioned kernels).
//! 2. Golden deterministic checksums for fixed-point `OHLCV` bars, drift-free
//!    `rolling_vwap_fixed_window`, and `TickRingFrame` (plus prime-cap wraparound
//!    0-drift & atomic rollback checks).
//! 3. `VectorRingFrame` exact `f64` parity across wraparound, `cap = 1`, `k > len`,
//!    zero-norm Cosine, and `0 B` output growth.
//! 4. Persisted `RULQ1` zero-copy sidecar `heap_bytes == 0` (L2), `100%` `f64`
//!    bit-exact rerank, `recall@10 >= min_recall_at_10`, and `0 B` scratch growth.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rulite_columns::{SplitMix64, VectorColumn};
use rulite_index::{nearest_k, NearestK, RowFilter, Sq8Index};
use rulite_kernels::{
    aggregate_ohlcv_bars_into, asof_join_backward_by_key_sorted, asof_join_backward_interleaved,
    rolling_vwap_fixed_window, tca_half_tick_slippage, AsofScratch, OhlcvBar, RingError,
    RingNeighbor, TickRingFrame, VectorRingFrame, ASOF_NO_MATCH,
};
use rulite_vec::{
    splitmix_vector, Hit, Metric, MmapVecStore, Neighbor, QuantBuildMode, QuantCodec, QuantScratch,
    VecStore,
};

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(tag: &str) -> PathBuf {
    let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "rulite_vitals_lock_{tag}_{}_{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Minimal exact RFC-8259 JSON parser (0 external deps) so vitals-lock parsing
/// handles nested objects, escaped quotes, and braces inside strings cleanly.
#[derive(Debug, Clone)]
enum JsonVal {
    Obj(BTreeMap<String, JsonVal>),
    Arr(Vec<JsonVal>),
    Str(String),
    Num(String),
    Bool(bool),
    Null,
}

impl JsonVal {
    fn as_obj(&self) -> &BTreeMap<String, JsonVal> {
        match self {
            JsonVal::Obj(m) => m,
            other => panic!("expected JSON object, got {other:?}"),
        }
    }
    fn get(&self, key: &str) -> &JsonVal {
        self.as_obj()
            .get(key)
            .unwrap_or_else(|| panic!("missing JSON key {key:?}"))
    }
    fn as_arr(&self) -> &[JsonVal] {
        match self {
            JsonVal::Arr(a) => a,
            other => panic!("expected JSON array, got {other:?}"),
        }
    }
    fn as_str(&self) -> &str {
        match self {
            JsonVal::Str(s) => s,
            other => panic!("expected JSON string, got {other:?}"),
        }
    }
    fn as_bool(&self) -> bool {
        match self {
            JsonVal::Bool(b) => *b,
            other => panic!("expected JSON bool, got {other:?}"),
        }
    }
    fn as_num_str(&self) -> &str {
        match self {
            JsonVal::Num(s) => s,
            other => panic!("expected JSON number, got {other:?}"),
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }
    fn parse_str(&mut self) -> String {
        assert_eq!(self.bytes[self.pos], b'"');
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'"' {
                return out;
            }
            if b == b'\\' {
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    other => panic!("unsupported JSON escape \\{}", other as char),
                }
            } else {
                out.push(b as char);
            }
        }
        panic!("unterminated JSON string");
    }
    fn parse_val(&mut self) -> JsonVal {
        self.skip_ws();
        match self.bytes[self.pos] {
            b'{' => {
                self.pos += 1;
                let mut map = BTreeMap::new();
                self.skip_ws();
                if self.bytes[self.pos] == b'}' {
                    self.pos += 1;
                    return JsonVal::Obj(map);
                }
                loop {
                    self.skip_ws();
                    let k = self.parse_str();
                    self.skip_ws();
                    assert_eq!(self.bytes[self.pos], b':');
                    self.pos += 1;
                    let v = self.parse_val();
                    map.insert(k, v);
                    self.skip_ws();
                    match self.bytes[self.pos] {
                        b',' => self.pos += 1,
                        b'}' => {
                            self.pos += 1;
                            return JsonVal::Obj(map);
                        }
                        other => panic!("unexpected byte {} in object", other as char),
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                let mut arr = Vec::new();
                self.skip_ws();
                if self.bytes[self.pos] == b']' {
                    self.pos += 1;
                    return JsonVal::Arr(arr);
                }
                loop {
                    arr.push(self.parse_val());
                    self.skip_ws();
                    match self.bytes[self.pos] {
                        b',' => self.pos += 1,
                        b']' => {
                            self.pos += 1;
                            return JsonVal::Arr(arr);
                        }
                        other => panic!("unexpected byte {} in array", other as char),
                    }
                }
            }
            b'"' => JsonVal::Str(self.parse_str()),
            b't' => {
                assert!(self.bytes[self.pos..].starts_with(b"true"));
                self.pos += 4;
                JsonVal::Bool(true)
            }
            b'f' => {
                assert!(self.bytes[self.pos..].starts_with(b"false"));
                self.pos += 5;
                JsonVal::Bool(false)
            }
            b'n' => {
                assert!(self.bytes[self.pos..].starts_with(b"null"));
                self.pos += 4;
                JsonVal::Null
            }
            _ => {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos],
                        b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
                    )
                {
                    self.pos += 1;
                }
                JsonVal::Num(
                    std::str::from_utf8(&self.bytes[start..self.pos])
                        .unwrap()
                        .to_string(),
                )
            }
        }
    }
}

fn load_vitals_lock() -> JsonVal {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let lock_path = manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("docs")
        .join("vitals_lock.json");
    let text = std::fs::read_to_string(&lock_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", lock_path.display()));
    let mut p = JsonParser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    let root = p.parse_val();
    assert!(
        root.get("zero_ext_dep_crates")
            .get("kernels")
            .as_arr()
            .is_empty(),
        "vitals_lock kernels must have zero runtime dependencies"
    );
    assert!(
        !root.get("required_bench_docs").as_arr().is_empty(),
        "vitals_lock required_bench_docs must not be empty"
    );
    root
}

fn fnv1a_u32_slice(vals: &[u32]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &v in vals {
        for b in v.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

fn fnv1a_i128_update(mut h: u64, v: i128) -> u64 {
    for b in v.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[test]
fn vitals_lock_asof_and_tca_golden_checksums() {
    let lock = load_vitals_lock();
    let sec = lock.get("golden_invariants").get("asof_canary");
    let n_trades: usize = sec.get("trades").as_num_str().parse().unwrap();
    let n_quotes: usize = sec.get("quotes").as_num_str().parse().unwrap();
    let n_sym: usize = sec.get("symbols").as_num_str().parse().unwrap();
    let tol_ns: i64 = sec.get("tol_ns").as_num_str().parse().unwrap();

    let mut state = 0x51A7_1234_9876_CAFEu64;
    let mut next_u64 = || -> u64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state
    };

    let mut r_sym = Vec::with_capacity(n_quotes);
    let mut r_ts = Vec::with_capacity(n_quotes);
    let mut q_bid = Vec::with_capacity(n_quotes);
    let mut q_ask = Vec::with_capacity(n_quotes);
    let mut qt = 1_700_000_000_000_000_000i64;
    for _ in 0..n_quotes {
        qt += (next_u64() % 1_000) as i64;
        r_sym.push((next_u64() % n_sym as u64) as u32);
        r_ts.push(qt);
        let bid = 100_000 + (next_u64() % 500) as i64;
        q_bid.push(bid);
        q_ask.push(bid + 2 + (next_u64() % 3) as i64);
    }

    let mut l_sym = Vec::with_capacity(n_trades);
    let mut l_ts = Vec::with_capacity(n_trades);
    let mut t_px = Vec::with_capacity(n_trades);
    let mut t_qty = Vec::with_capacity(n_trades);
    let mut t_side = Vec::with_capacity(n_trades);
    let mut lt = 1_700_000_000_000_000_000i64 - 500;
    for _ in 0..n_trades {
        lt += (next_u64() % 5_000) as i64;
        l_sym.push((next_u64() % n_sym as u64) as u32);
        l_ts.push(lt);
        t_px.push(100_250 + (next_u64() % 20) as i64 - 10);
        t_qty.push(10 + (next_u64() % 90) as i64);
        t_side.push(if next_u64() & 1 == 0 { 1 } else { -1 });
    }

    let mut scratch = AsofScratch::with_symbols(n_sym);
    let cap0 = scratch.capacity();
    let mut out = vec![0u32; n_trades];
    asof_join_backward_interleaved(
        &l_sym,
        &l_ts,
        &r_sym,
        &r_ts,
        n_sym,
        Some(tol_ns),
        &mut scratch,
        &mut out,
    )
    .unwrap();
    assert_eq!(scratch.capacity(), cap0, "ASOF scratch must not grow");

    // Exhaustive zero-lookahead + tolerance invariant check
    for i in 0..n_trades {
        if out[i] != ASOF_NO_MATCH {
            let j = out[i] as usize;
            assert!(r_ts[j] <= l_ts[i], "zero look-ahead violated");
            assert_eq!(r_sym[j], l_sym[i]);
            assert!(i128::from(l_ts[i]) - i128::from(r_ts[j]) <= i128::from(tol_ns));
        }
    }

    // Cross-check partitioned kernel parity
    let mut r_ord: Vec<usize> = (0..n_quotes).collect();
    r_ord.sort_by_key(|&j| (r_sym[j], r_ts[j], j));
    let r_sym_p: Vec<u64> = r_ord.iter().map(|&j| u64::from(r_sym[j])).collect();
    let r_ts_p: Vec<i64> = r_ord.iter().map(|&j| r_ts[j]).collect();
    let mut l_ord: Vec<usize> = (0..n_trades).collect();
    l_ord.sort_by_key(|&i| (l_sym[i], l_ts[i], i));
    let l_sym_p: Vec<u64> = l_ord.iter().map(|&i| u64::from(l_sym[i])).collect();
    let l_ts_p: Vec<i64> = l_ord.iter().map(|&i| l_ts[i]).collect();
    let mut out_p = vec![0u32; n_trades];
    asof_join_backward_by_key_sorted(
        &l_sym_p,
        &l_ts_p,
        &r_sym_p,
        &r_ts_p,
        Some(tol_ns),
        &mut out_p,
    )
    .unwrap();
    for (pos, &orig_l) in l_ord.iter().enumerate() {
        if out[orig_l] == ASOF_NO_MATCH {
            assert_eq!(out_p[pos], ASOF_NO_MATCH);
        } else {
            assert_eq!(r_ord[out_p[pos] as usize], out[orig_l] as usize);
        }
    }

    let tca = tca_half_tick_slippage(&out, &t_px, &t_qty, &t_side, &q_bid, &q_ask).unwrap();
    let fnv_hex = format!("{:#018x}", fnv1a_u32_slice(&out));
    assert_eq!(
        tca.matched,
        sec.get("matched").as_num_str().parse::<u64>().unwrap()
    );
    assert_eq!(
        tca.unmatched,
        sec.get("unmatched").as_num_str().parse::<u64>().unwrap()
    );
    assert_eq!(
        tca.signed_half_tick_slippage_sum,
        sec.get("slip_sum").as_num_str().parse::<i128>().unwrap()
    );
    assert_eq!(
        tca.total_notional_ticks,
        sec.get("notional").as_num_str().parse::<i128>().unwrap()
    );
    assert_eq!(fnv_hex, sec.get("fnv1a_hex").as_str());
}

#[test]
fn vitals_lock_ohlcv_rolling_and_ring_golden_checksums_and_adversarial_checks() {
    let lock = load_vitals_lock();
    let sec = lock.get("golden_invariants").get("ohlcv_rolling_canary");
    let n_ticks: usize = sec.get("ticks").as_num_str().parse().unwrap();
    let bar_width_ns: i64 = sec.get("bar_width_ns").as_num_str().parse().unwrap();
    let window_ns: i64 = sec.get("window_ns").as_num_str().parse().unwrap();

    let mut state = 0x0F1C_5678_1234_BEEFu64;
    let mut next_u64 = || -> u64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state
    };
    let mut ts = Vec::with_capacity(n_ticks);
    let mut px = Vec::with_capacity(n_ticks);
    let mut qty = Vec::with_capacity(n_ticks);
    let mut side = Vec::with_capacity(n_ticks);
    let mut t = 1_700_000_000_000_000_000i64;
    for _ in 0..n_ticks {
        t += (next_u64() % 2_000) as i64;
        ts.push(t);
        px.push(100_000 + (next_u64() % 1_000) as i64 - 500);
        qty.push(1 + (next_u64() % 200) as i64);
        side.push(if (next_u64() >> 32) & 1 == 0 { 1 } else { -1 });
    }

    // 1. OHLCV bars conservation & golden digest
    let mut bars: Vec<OhlcvBar> = Vec::with_capacity(64);
    let cap_bars = bars.capacity();
    aggregate_ohlcv_bars_into(&ts, &px, &qty, &side, bar_width_ns, &mut bars).unwrap();
    assert_eq!(
        bars.capacity(),
        cap_bars,
        "OHLCV bar vec must not reallocate"
    );

    let mut bars_fnv = 0xcbf2_9ce4_8422_2325u64;
    let mut sum_vol = 0i128;
    let mut sum_vn = 0i128;
    let mut sum_ofi = 0i128;
    let mut sum_cnt = 0u64;
    for b in &bars {
        assert!(b.low_ticks <= b.open_ticks && b.open_ticks <= b.high_ticks);
        assert!(b.low_ticks <= b.close_ticks && b.close_ticks <= b.high_ticks);
        assert_eq!(b.buy_volume + b.sell_volume, b.volume);
        bars_fnv = fnv1a_i128_update(bars_fnv, i128::from(b.bucket_start_ns));
        bars_fnv = fnv1a_i128_update(bars_fnv, i128::from(b.open_ticks));
        bars_fnv = fnv1a_i128_update(bars_fnv, i128::from(b.high_ticks));
        bars_fnv = fnv1a_i128_update(bars_fnv, i128::from(b.low_ticks));
        bars_fnv = fnv1a_i128_update(bars_fnv, i128::from(b.close_ticks));
        bars_fnv = fnv1a_i128_update(bars_fnv, b.volume);
        bars_fnv = fnv1a_i128_update(bars_fnv, b.vwap_num);
        bars_fnv = fnv1a_i128_update(bars_fnv, b.order_flow_imbalance());
        sum_vol += b.volume;
        sum_vn += b.vwap_num;
        sum_ofi += b.order_flow_imbalance();
        sum_cnt += b.trade_count;
    }
    let raw_vol: i128 = qty.iter().map(|&q| i128::from(q)).sum();
    let raw_vn: i128 = px
        .iter()
        .zip(&qty)
        .map(|(&p, &q)| i128::from(p) * i128::from(q))
        .sum();
    let raw_ofi: i128 = side
        .iter()
        .zip(&qty)
        .map(|(&s, &q)| i128::from(s) * i128::from(q))
        .sum();
    assert_eq!(sum_vol, raw_vol, "OHLCV volume conservation law");
    assert_eq!(sum_vn, raw_vn, "OHLCV VWAP numerator conservation law");
    assert_eq!(sum_ofi, raw_ofi, "OHLCV OFI conservation law");
    assert_eq!(sum_cnt, n_ticks as u64);

    assert_eq!(
        bars.len(),
        sec.get("bars").as_num_str().parse::<usize>().unwrap()
    );
    assert_eq!(
        sum_vol,
        sec.get("total_vol").as_num_str().parse::<i128>().unwrap()
    );
    assert_eq!(
        sum_vn,
        sec.get("total_vn").as_num_str().parse::<i128>().unwrap()
    );
    assert_eq!(
        format!("{bars_fnv:#018x}"),
        sec.get("bars_fnv1a_hex").as_str()
    );

    // 2. Rolling VWAP golden digest
    let mut out_vn = vec![0i128; n_ticks];
    let mut out_vol = vec![0i128; n_ticks];
    let mut out_ofi = vec![0i128; n_ticks];
    rolling_vwap_fixed_window(
        &ts,
        &px,
        &qty,
        &side,
        window_ns,
        &mut out_vn,
        &mut out_vol,
        &mut out_ofi,
    )
    .unwrap();
    let mut roll_fnv = 0xcbf2_9ce4_8422_2325u64;
    for i in 0..n_ticks {
        roll_fnv = fnv1a_i128_update(roll_fnv, out_vn[i]);
        roll_fnv = fnv1a_i128_update(roll_fnv, out_vol[i]);
        roll_fnv = fnv1a_i128_update(roll_fnv, out_ofi[i]);
    }
    assert_eq!(
        format!("{roll_fnv:#018x}"),
        sec.get("rolling_fnv1a_hex").as_str()
    );
    assert_eq!(
        out_vol[n_ticks - 1],
        sec.get("last_vol").as_num_str().parse::<i128>().unwrap()
    );
    assert_eq!(
        out_vn[n_ticks - 1],
        sec.get("last_vn").as_num_str().parse::<i128>().unwrap()
    );
    assert_eq!(
        out_ofi[n_ticks - 1],
        sec.get("last_ofi").as_num_str().parse::<i128>().unwrap()
    );

    // 3. TickRingFrame golden check + prime-capacity (37) multi-wraparound 0-drift + atomic rollback
    let mut ring4096 = TickRingFrame::new(4_096).unwrap();
    let mut ring37 = TickRingFrame::new(37).unwrap();
    let cap37 = ring37.capacity_bytes();
    for i in 0..n_ticks {
        ring4096.push(ts[i], px[i], qty[i], side[i]).unwrap();
        ring37.push(ts[i], px[i], qty[i], side[i]).unwrap();
        let (rv, rb, rs, rvn) = ring37.recompute_exact();
        assert_eq!(
            (
                ring37.volume(),
                ring37.buy_volume(),
                ring37.sell_volume(),
                ring37.vwap_num()
            ),
            (rv, rb, rs, rvn),
            "prime-cap ring drift at tick {i}"
        );
    }
    assert_eq!(ring37.capacity_bytes(), cap37);
    assert_eq!(
        ring4096.order_flow_imbalance(),
        sec.get("ring4096_ofi")
            .as_num_str()
            .parse::<i128>()
            .unwrap()
    );
    assert_eq!(ring4096.volume(), sum_vol);
    assert_eq!(ring4096.vwap_num(), sum_vn);

    // Atomic overflow rollback check on TickRingFrame
    let mut ovf_ring = TickRingFrame::new(3).unwrap();
    ovf_ring.push(1, i64::MAX, i64::MAX, 1).unwrap();
    ovf_ring.push(2, i64::MAX, i64::MAX, 1).unwrap();
    let before = (ovf_ring.len(), ovf_ring.volume(), ovf_ring.vwap_num());
    assert_eq!(
        ovf_ring.push(3, i64::MAX, i64::MAX, 1),
        Err(RingError::ArithmeticOverflow)
    );
    assert_eq!(
        (ovf_ring.len(), ovf_ring.volume(), ovf_ring.vwap_num()),
        before,
        "failed push must leave ring untouched"
    );

    // 4. VectorRingFrame adversarial edge cases (cap=1, k>len, k=0, zero-norm Cosine)
    let mut vr1 = VectorRingFrame::new(1, 4).unwrap();
    vr1.push(10, 100, &[0.0, 0.0, 0.0, 0.0]).unwrap();
    vr1.push(20, 200, &[1.0, 2.0, 3.0, 4.0]).unwrap();
    let mut out_v: Vec<RingNeighbor> = Vec::with_capacity(4);
    let vcap0 = out_v.capacity();
    vr1.nearest_k_exact_into(&[0.0, 0.0, 0.0, 0.0], 4, true, &mut out_v)
        .unwrap();
    assert_eq!(out_v.len(), 1);
    assert_eq!(out_v[0].id, 20);
    assert_eq!(out_v[0].distance.to_bits(), 1.0f64.to_bits());
    vr1.nearest_k_exact_into(&[1.0, 2.0, 3.0, 4.0], 0, false, &mut out_v)
        .unwrap();
    assert!(out_v.is_empty());
    assert_eq!(out_v.capacity(), vcap0);
}

#[test]
fn vitals_lock_quant_hot_recall_zero_alloc_and_rulq1_zero_heap() {
    let lock = load_vitals_lock();
    let sec = lock.get("golden_invariants").get("quant_hot_canary");
    let min_recall: f64 = sec.get("min_recall_at_10").as_num_str().parse().unwrap();
    let require_bit_exact: bool = sec.get("require_bit_exact_f64").as_bool();
    assert!(
        require_bit_exact,
        "vitals_lock.json must keep require_bit_exact_f64 = true"
    );
    let max_growth: usize = sec
        .get("max_scratch_cap_growth_bytes")
        .as_num_str()
        .parse()
        .unwrap();
    let l2_heap_cap: usize = sec
        .get("l2_rulq1_sidecar_heap_bytes")
        .as_num_str()
        .parse()
        .unwrap();

    // 1. Clustered 4,096 x 64 recall@10 + 0-alloc + bit-exact f64 gate
    let (n, dim) = (4_096usize, 64usize);
    let mut rng = SplitMix64(0x901D_CAFE_1234);
    let mut next_f32 = || -> f32 { (rng.next_u64() >> 40) as f32 / 16_777_216.0 * 2.0 - 1.0 };
    let centers: Vec<f32> = (0..32 * dim).map(|_| next_f32()).collect();
    let mut flat = Vec::with_capacity(n * dim);
    for i in 0..n {
        let c = (i % 32) * dim;
        for d in 0..dim {
            let g = (next_f32() + next_f32() + next_f32()) * 0.2;
            flat.push(centers[c + d] + g);
        }
    }
    let col = VectorColumn::from_flat(dim, flat).unwrap();
    let sq8 = Sq8Index::build(&col, Metric::L2Squared).unwrap();

    let mut scratch = QuantScratch::with_capacity(dim, 32);
    let cap0 = scratch.capacity_bytes();
    let mut out: Vec<Neighbor> = Vec::with_capacity(10);
    let out_cap0 = out.capacity();
    let mut hits = 0usize;
    let n_q = 20usize;
    for qi in 0..n_q {
        let c = ((qi * 5) % 32) * dim;
        let q: Vec<f32> = (0..dim)
            .map(|d| centers[c + d] + (next_f32() + next_f32() + next_f32()) * 0.2)
            .collect();
        let exact = nearest_k(
            &col,
            &NearestK {
                vector_col: 0,
                query: q.clone(),
                k: 10,
                metric: Metric::L2Squared,
                filter: None,
            },
        )
        .unwrap();
        let truth: HashSet<u32> = exact.iter().map(|nb| nb.row).collect();
        sq8.search_hot_with_scratch(
            &col,
            &q,
            10,
            Metric::L2Squared,
            32,
            RowFilter::All,
            &mut scratch,
            &mut out,
        )
        .unwrap();
        for nb in &out {
            if truth.contains(&nb.row) {
                hits += 1;
            }
            let r = col.row(nb.row as usize);
            let want: f64 = r
                .iter()
                .zip(&q)
                .map(|(&a, &b)| {
                    let diff = a as f64 - b as f64;
                    diff * diff
                })
                .sum();
            assert_eq!(nb.distance.to_bits(), want.to_bits());
        }
    }
    let recall = hits as f64 / (n_q * 10) as f64;
    let growth = (scratch.capacity_bytes() - cap0)
        + (out.capacity() - out_cap0) * std::mem::size_of::<Neighbor>();
    assert!(
        recall >= min_recall,
        "recall@10 {recall:.4} dropped below locked floor {min_recall}"
    );
    assert!(
        growth <= max_growth,
        "scratch growth {growth}B exceeded locked cap {max_growth}B"
    );

    // 2. Persisted RULQ1 L2 zero-heap lock + zero-alloc pre-filtered hot search gate
    let filtered_min_recall: f64 = sec
        .get("filtered_hot_min_recall_at_10")
        .as_num_str()
        .parse()
        .unwrap();
    let dir = fresh_dir("rulq1_heap");
    {
        let mut store = VecStore::open(&dir).unwrap();
        let c = store
            .create_collection("v", dim, Metric::L2Squared, &["seg"])
            .unwrap();
        for i in 0..1_024usize {
            let v = splitmix_vector(0x42_0000 + i as u64, dim);
            c.insert((i + 1) as u64, &v, &[(i % 4) as f64]).unwrap();
        }
        c.flush().unwrap();
    }
    {
        let ms = MmapVecStore::open(&dir).unwrap();
        let mc = ms.collection("v").unwrap();
        mc.persist_ann(QuantBuildMode::Sq8Only).unwrap();
    }
    {
        use rulite_frames::Pred;
        use rulite_vec::MetaFilter;

        let ms = MmapVecStore::open(&dir).unwrap();
        let mc = ms.collection("v").unwrap();
        let load = mc
            .load_persisted_ann(QuantBuildMode::Sq8Only)
            .unwrap()
            .unwrap();
        assert!(load.loaded_from_disk && load.is_mapped);
        assert!(
            load.heap_bytes <= l2_heap_cap,
            "L2 RULQ1 sidecar heap {}B exceeded lock {}B",
            load.heap_bytes,
            l2_heap_cap
        );
        mc.verify_ann_checksums().unwrap();
        let mut s = QuantScratch::with_capacity_and_rows(dim, 48, 1_024);
        let mut rows_buf: Vec<u32> = Vec::with_capacity(1_024);
        let mut nbs: Vec<Neighbor> = Vec::with_capacity(10);
        let mut h: Vec<Hit> = Vec::with_capacity(10);
        let cap0 = s.capacity_bytes();
        let rows_cap0 = rows_buf.capacity();
        let flt = [MetaFilter {
            column: "seg".into(),
            pred: Pred::Eq,
            threshold: 2.0,
        }];
        let mut flt_hits = 0usize;
        let flt_nq = 10usize;
        for qi in 0..flt_nq {
            let q = splitmix_vector(0x99_0001 + qi as u64, dim);
            let exact = mc.search(&q, 10, Some(&flt)).unwrap();
            let truth: HashSet<u64> = exact.iter().map(|x| x.id).collect();
            mc.search_hot_filtered_with_scratch(
                &q,
                10,
                QuantCodec::Sq8,
                48,
                Some(&flt),
                &mut rows_buf,
                &mut s,
                &mut nbs,
                &mut h,
            )
            .unwrap();
            assert_eq!(h.len(), 10);
            for hit in &h {
                if truth.contains(&hit.id) {
                    flt_hits += 1;
                }
                if let Some(ex) = exact.iter().find(|e| e.id == hit.id) {
                    assert_eq!(hit.distance.to_bits(), ex.distance.to_bits());
                }
            }
        }
        let flt_recall = flt_hits as f64 / (flt_nq * 10) as f64;
        assert!(
            flt_recall >= filtered_min_recall,
            "filtered hot recall@10 {flt_recall:.4} < locked {filtered_min_recall}"
        );
        let flt_growth = (s.capacity_bytes() - cap0)
            + (rows_buf.capacity() - rows_cap0) * std::mem::size_of::<u32>();
        assert!(
            flt_growth <= max_growth,
            "filtered hot scratch/rows growth {flt_growth}B > locked {max_growth}B"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
