# rul-sqlite — Performance Audit, Component by Component (2026-12-09)

## TL;DR (tiếng Việt)

Một vòng đánh giá chi tiết từng phần, **có đo thật** (không phải ý kiến):
dựng một harness riêng (`/tmp/profile-harness`, không đụng vào benchmark
chính) tách thời gian của từng component trên đúng VM này, chạy 2 vòng +
1 vòng A/B LTO.

Kết luận chính:

1. **Điểm nghẽn lớn nhất còn lại là Q5 GROUP BY**: rul chạy 32 program =
   32 lượt quét toàn bộ (mỗi lượt ~1,16 ms) trong khi một vòng lặp
   group-by 1-pass trong glue chỉ tốn **2,3 ms** — tiềm năng nhanh hơn
   **~16–34×** cho Q5. Đây là việc nên làm đầu tiên.
2. **`inputs_for` clone nguyên cột 8 MB** (0,30–0,37 ms/cột, ~72 MB RAM
   thừa) — hiện nằm *ngoài* vòng đo nên không làm sai số liệu headline,
   nhưng nếu sau này chuyển sang phục vụ query động thì nó sẽ ăn gần hết
   lợi thế của Q1. Sửa rẻ: truyền reference thay vì clone.
3. **Mỗi lần execute, rul tự verify lại program** (1,4–1,9 µs) và dựng lại
   execution plan từ đầu. Với scan 1M dòng thì không đáng kể (<0,5%),
   nhưng với query slice 1.000 dòng (Q3-v2, tổng 2 µs) thì overhead cố
   định này là **gần như toàn bộ chi phí** — muốn nhanh hơn nữa phải vá
   fork rul (API "pre-verified"), không sửa được ở glue.
4. **MultiCore của rul thua single-core 29–39%** trên VM này (spawn
   thread theo từng lần execute, máy chỉ có ~1,5 vCPU hiệu dụng) — giữ
   nguyên khuyến nghị: không dùng trên VM này.
5. **Số 80 ns của Q4-v2 nằm sát sàn đo của timer (~50 ns)** — không nên
   trích dẫn một mình. Số đáng tin là diagnostic mới: **10.000 key ngẫu
   nhiên: index 405 ns/lookup vs SQLite prepared 13,9 µs/lookup (~34×)**.
6. Các phần startup (sinh data 19 ms, clustered sort 56 ms, insert
   SQLite ~0,5 s/bảng, đọc cột 11 ms) đều là chi phí một lần, không nằm
   trong đường query — ghi nhận nhưng **không tối ưu**.

Mọi số trong tài liệu này đều đo trên shared VM (AMD EPYC 9D25, ~1,5
vCPU hiệu dụng, 7,8 GiB RAM) — dao động giữa các vòng ±20% là bình
thường; số nào là ước lượng sẽ ghi rõ **ESTIMATE**.

---

## Method

* Harness: standalone Rust project at `/tmp/profile-harness` (path-dep on
  the pinned `upstream-rul` checkout = same rul rev `ca578a4`, rusqlite
  0.32 bundled SQLite 3.46.0), built with the same profile as the main
  binary (`opt-level 3`, thin LTO, `codegen-units 1`,
  `RUSTFLAGS="-C target-cpu=native"`). It contains verbatim copies of the
  small glue functions from `src/main.rs` (splitmix generation,
  `write_col`/`read_col`, `PkIndex`, and the `SymbolicGraphBuilder`
  program builders for SumAll / FilterAgg / GroupAgg) so the headline
  benchmark binary and methodology are **untouched**.
* Commands: `cargo build --release --offline`, then
  `./target/release/profile-harness`. Two full runs (thin LTO) plus one
  A/B run rebuilt with `lto = "fat"`. Numbers below are given as
  run1–run2 ranges where both runs measured the same item.
* Where rul's own telemetry exists it was used: `execute_tier2_*` returns
  `telemetry.verify_ns` and `telemetry.exec_ns`, which split each
  execution into verify vs execute without extra instrumentation.
* Items that could not be measured in isolation are marked
  **code-derived** (read from source) or **ESTIMATE** (reasoned, not run).

## Ranked optimization roadmap (gain × effort)

| # | Optimization | Where | Expected gain | Effort | Verdict |
|---|---|---|---|---|---|
| 1 | Single-pass glue group-by (16 bucket accumulators, one read of cat+amt) replacing 32 rul passes for Q5 | glue | Q5: ~37–78 ms → ~2.3 ms (**~16–34×** on Q5) — measured both sides | S–M | **DO NOW** |
| 2 | Stop cloning columns in `inputs_for`; pass `&[f64]` references into execution | glue | 0 today (clones are outside timed reps) but removes ~72 MB resident + ~3 ms startup; prevents +0.3–0.8 ms/query if the engine ever serves dynamic queries | S | **DO NOW** |
| 3 | Cache verified programs / add a pre-verified execute entry point in the rul fork (skip per-execute `verify_program` + plan rebuild) | rul fork | Small queries: Q3-v2 2 µs → ~0.5 µs (**ESTIMATE**, from verify+plan share); scans: <0.5% | M | DO LATER |
| 4 | Zone-map-aware COUNT (tile counts in glue, or a count fast path in the rul fork) so Q2c count+sum also skips tiles | glue / rul fork | Q2c: 639 µs → ~50–150 µs (**ESTIMATE**) | M | DO LATER |
| 5 | Narrower data lanes in glue storage (category `u8`, amount `i32` where semantics allow) | glue | Group-by glue pass 2.32 → 1.46 ms measured with `u8` category (**−37%**); scan bandwidth headroom ~2× on amount if rul ever gains i32 lanes (**ESTIMATE** for the rul side) | M | DO LATER |
| 6 | Bulk column write/read (single memcpy instead of per-element `to_le_bytes`/`from_le_bytes`) | glue IO | write −19% (3.98 → 3.24 ms), read −6–12% (11.0 → 9.7–10.4 ms) per column — startup only | S | DO LATER |
| 7 | PkIndex build: radix sort or sortedness check; fuse the two gathers | glue | Build 65 ms → ~15–50 ms (**ESTIMATE**); gathers alone are 11.3–11.6 ms measured — startup only | S–M | DO LATER |
| 8 | Gate MultiCore by problem size and real core count; never on this VM | config | Avoids the measured **+29–39%** regression at 1M rows | S | **DO NOW** (policy) |
| 9 | Persistent thread pool for MultiCore (rul fork) | rul fork | Unknown on this VM (thread-starved); possibly large on bare metal — unmeasurable here | L | DON'T DO (now) |
| 10 | Fat LTO / profile tuning | build | **Measured: none** (Q1 exec 407 µs fat vs 380–386 µs thin — noise/slightly worse) | S | DON'T DO |
| — | Optimizing dataset generation / clustered sort / SQLite insert | startup | One-time costs only (19 ms / 56 ms / ~0.5 s) — not in any query path | — | DON'T DO |
| — | mmap zero-copy column load | glue IO | Could cut most of the ~10 ms/column load (**ESTIMATE**) — startup only, adds unsafe + page-fault tail risk | M | DON'T DO (now) |

---

## Component-by-component findings

### (a) Dataset generation — `gen_dataset`, `clustered`

* **Current cost (measured):** splitmix generation of 1M rows =
  19.3–20.0 ms. `clustered()` (argsort by amount + gathers) =
  55.5–55.8 ms for one argsort + one gather; the main binary gathers
  three columns.
* **Mechanism:** scalar PRNG loop (generation) + comparison sort with
  `partial_cmp` on f64 (clustered). Both run exactly once at startup.
* **Options:** parallel generation, radix sort. **Expected gain:** tens
  of ms, once. **Effort:** S–M. **Risk:** changes the deterministic
  dataset if done carelessly — the seed/layout are part of the
  benchmark's reproducibility.
* **Verdict: DON'T DO.** Not in any query path.

### (b) Column file IO — `write_col` / `read_col`

* **Current cost (measured, per 8 MB column):** write current
  (per-element `to_le_bytes` into a Vec) 3.98–4.04 ms; write bulk
  (single memcpy of the f64 slice — valid because x86_64 is
  little-endian and the format is raw LE) 3.24–3.33 ms (**−19%**).
  Read current (per-element `from_le_bytes`) 11.0–11.1 ms; read bulk
  (`copy_nonoverlapping`) 9.7–10.4 ms (**−6–12%**).
* **Mechanism:** writes are dominated by allocation + page-cache write;
  reads are dominated by the `fs::read` itself (page faults, allocator,
  page-cache copy) — the per-element byte conversion is only ~1–1.4 ms
  of the ~11 ms read. That is why bulk conversion buys so little.
* **Options:** (i) bulk copy both ways (small, safe, measured above);
  (ii) mmap the column files and pass the mapping as the column —
  zero-copy load, **ESTIMATE** saving most of the ~10 ms/column, but
  adds `unsafe`, page-fault-on-first-touch inside timed regions if not
  pre-faulted, and a file-format lifetime story.
* **Verdict: bulk copy DO LATER (S); mmap DON'T DO for now.** Both are
  startup-path only (columns are read once, before timing).

### (c) SQLite setup / insert path (comparison fairness)

* **Current cost (measured):** inserting 1M rows into one table with
  the same prepared-statement loop as `setup_sqlite` =
  519–571 ms (single transaction, journal/sync off). `setup_sqlite`
  inserts two tables on first run (~2× that, plus index maintenance).
  Column-file ingestion of the same rows is ~4 ms per column write.
* **Mechanism:** per-row `execute` through rusqlite + B-tree insertion
  per row. This is SQLite's real ingestion cost — it is *not* hidden
  from the comparison, it is simply a different workload than querying,
  and the harness reports DB-ready time separately.
* **Verdict: DON'T DO anything.** Recorded here so the asymmetry is
  documented: rul-sqlite ingests ~100× faster *because* it does far
  less (no B-tree, no row encoding, no durability). Not a query metric.

### (d) Query-frame decode + rul program build + verify

* **Current cost (measured):** `build_program` via
  `SymbolicGraphBuilder`: SumAll 340–371 ns, FilterAgg 801–851 ns —
  and in `main.rs` programs are built **once**, before timing.
  `verify_program` standalone on the 2-node SumAll program:
  631–671 ns. Inside `execute_tier2_*`, telemetry shows verify costing
  **1.4–1.9 µs per execution** (SumAll/FilterAgg, 1M rows) and
  3.4–5.6 µs for the 7-node GroupAgg program — verify is O(nodes), and
  the engine re-runs it on **every** execute call (engine.rs:
  `execute_tier2_with_zonemap` calls `verify_program` first thing), and
  also rebuilds the live-node set and the L1 tile plan per call
  (code-derived from `execute_tier2_with_zonemap` /
  `build_l1_tile_plan`).
* **Mechanism:** redundant per-execution fixed overhead. Share of
  total: Q1 (379–386 µs exec) ≈ 0.4% — irrelevant. Q3-v2 slice sum
  (total 2.1–2.2 µs for 1,000 elements, see (f)) — verify + plan
  rebuild is plausibly **the majority of the cost** (standalone verify
  alone is 0.63–0.67 µs of it).
* **Options:** cache at the rul-fork level: an
  `execute_tier2_preverified` entry point (or a `VerifiedProgram`
  wrapper) that skips re-verify and caches the tile plan keyed by
  program identity. Glue cannot do this — verify is inside rul's
  execute. **Expected gain:** small queries ~2 µs → ~0.5 µs
  (**ESTIMATE**, extrapolated from the verify share + plan-build
  code path); large scans <0.5%. **Effort:** M (fork patch + tests).
  **Risk:** changes rul's safety posture — the verifier is rul's
  proof story; skipping it must be opt-in per program hash, or the
  fork diverges from upstream semantics.
* **Verdict: DO LATER.** Only matters if small-query latency becomes a
  product metric.

### (e) `inputs_for` — whole-column cloning

* **Current cost (measured):** cloning one 8 MB column =
  304–374 µs; two columns = 729–814 µs. In `main.rs`, `inputs_for` is
  called once per query during the correctness phase and the clones
  are captured by the timing closures — **so the clone cost is NOT in
  any headline timing** (verified by reading the bench driver). What
  it does cost: ~9 cloned columns ≈ **72 MB extra resident memory**
  and ~3 ms of startup, plus cache pollution before the first run.
* **Mechanism:** `cols[ci].clone()` on `Vec<f64>` — a full memcpy plus
  allocator round-trip per column, done only to satisfy an owned
  `Vec<Vec<f64>>` shape that `refs()` immediately re-borrows.
* **Options:** build `Vec<&[f64]>` directly from the dataset (the
  execution API already takes slices). **Expected gain:** 0 on current
  headline numbers; removes the memory/startup waste; and it is
  *preventive*: if this engine is ever restructured to prepare inputs
  per query (e.g. serving dynamic queries), cloning would add
  0.3–0.8 ms per query — comparable to Q1's entire 0.38 ms execution.
  **Effort:** S. **Risk:** none (borrow checker permitting — the
  dataset outlives all queries in `main`).
* **Verdict: DO NOW.**

### (f) rul Tier-2 execution — scans, filters, aggregates

* **Current cost (measured, telemetry `exec_ns`):**
  * Q1 SumAll over 1M f64: 379–386 µs → **20.8–21.1 GB/s** effective
    single-core read bandwidth for one 8 MB column.
  * Q2 FilterSum (sum only): 151–180 µs — the fast predicated kernel
    (`SelectZero(CmpGt(col, thr), col)`) skips work per tile.
  * One GroupAgg pass (2 columns, mask+select+reduce): 1.156–1.168 ms
    exec — the most expensive per-pass shape (two 8 MB streams +
    intermediate select).
  * 1,000-element SumAll (the Q3-v2 slice): 2.1–2.2 µs **total**
    including verify — i.e. fixed overhead, not data, dominates
    (see (d)).
* **Mechanism:** at 1M rows the scan is memory-bandwidth / cache
  bound on ~1.5 effective vCPUs; 21 GB/s single-core is already
  strong (a naive scalar Rust sum of the same column measures
  1.075–1.083 ms ≈ 7.4 GB/s — rul's SIMD lanes are ~2.8× that).
  Remaining headroom at this scale is therefore small unless the
  *bytes read* shrink (see (k)) or passes are eliminated (see (i)).
* **Options:** (i) fewer passes (group-by, (i)); (ii) narrower data
  ((k)); (iii) prefetch/alignment tuning — **ESTIMATE** <5%, the
  engine already tiles at 1,024 elements for L1.
* **Verdict: the kernel itself is not the bottleneck. DON'T tune it;
  reduce the work fed to it.**

### (g) Zone map — build and effect

* **Current cost (measured):** `ArenaZoneMap::build` over 1M values =
  1.07–1.13 ms (one streaming min/max pass, 977 tiles). Effect on the
  SUM-only diagnostic, clustered layout: 157–181 µs → 3.9–4.0 µs
  (**~45×**). On random layout: no effect (v1 finding, reconfirmed in
  v1 docs; mechanism is tile skipping, so unsorted data has no
  skippable tiles).
* **Mechanism / limitation (code-derived):** the zone map is consulted
  only for the single-column fast predicated kernel on **arena 0**
  (`execute_l1_tile_plan` requires `fast.arena_id == 0` and the
  `SelectZero(CmpGt(col, thr), expr(col))` shape). Consequences
  measured in v1 and still true: the Q2 **COUNT** program cannot use
  it (its SelectZero input is the constant 1.0, not the filtered
  column), so Q2c count+sum only improves 826 → 639 µs while the
  SUM-only diagnostic improves ~45×.
* **Options:** glue-side tile-count index (precompute per-tile counts
  above threshold at build time — but the threshold is a query
  parameter, so this needs per-tile histograms, e.g. 100-bucket
  equi-width per tile: 977 tiles × 100 × 8 B ≈ 0.8 MB, **ESTIMATE**),
  or a count-shaped fast path in the rul fork.
  **Expected gain:** Q2c count+sum 639 µs → ~50–150 µs (**ESTIMATE**).
  **Effort:** M. **Risk:** histogram counts are approximate unless
  buckets align with the threshold — exactness requires a fallback
  scan of boundary tiles; complexity is real.
* **Verdict: DO LATER.** The build is cheap and the SUM path is
  already exploited; the COUNT gap is the only remaining prize here.

### (h) v2 PkIndex — build breakdown and lookup

* **Current cost (measured):** total build in the main binary
  ~65 ms (v2 run). Breakdown in the harness: argsort of the id column
  = 5.0–5.4 ms — artificially cheap because this dataset's ids are
  already sorted 0..n−1 and Rust's `sort_by` (pdqsort) detects the
  sorted run; the two payload gathers = 11.3–11.6 ms. For a *shuffled*
  key column the sort dominates instead: the `clustered()` argsort
  over random amounts (55.5–55.8 ms total including one gather of
  ~5.8 ms) implies a full comparison sort of ~50 ms (**ESTIMATE** by
  subtraction).
* **Mechanism:** gathers are random-access permutes (cache-unfriendly
  but sequential-write); the comparison sort is O(n log n) with
  `partial_cmp` on f64.
* **Lookup cost:** see the mixed-key diagnostic in the deep-dive
  section below — 394–416 ns/lookup amortized over 10,000 random
  keys (vs the 80 ns repeated-single-key headline, which is a
  warm-cache artifact — see (m)).
* **Options:** (i) sortedness check O(n) before sorting (this dataset:
  turns 5 ms into a ~1 ms scan, **ESTIMATE** from the zone-map build
  scan rate); (ii) radix sort for integer-valued keys (general case,
  **ESTIMATE** 2–4× on the sort); (iii) fuse gathers (single pass
  writing both payload arrays — saves one pass over the permutation,
  ~3–6 ms, **ESTIMATE**). All startup-only.
* **Verdict: DO LATER.** Correct and fast where it matters (lookup);
  build cost is one-time and already reported honestly.

### (i) Group-by orchestration — 32 programs / 32 passes ⚠️ biggest waste

* **Current cost (measured):** one GroupAgg program execution =
  1.156–1.168 ms exec + 3.4–5.6 µs verify (telemetry). Q5 runs 32 of
  them (16 groups × {sum, count}) → ~37 ms by harness arithmetic;
  the v2 headline run measured 77.9 ms total for Q5-rul (shared-VM
  variance + count programs; either way, tens of ms). Each pass
  re-reads both columns (16 MB) and materializes a SelectZero
  intermediate over the full 1M rows to extract one group's slice.
* **The alternative (measured):** a single-pass glue group-by —
  one loop over (category, amount) with 16 (count, sum) accumulator
  pairs — computes **all 16 groups, count+sum, in 2.31–2.32 ms**
  (thin LTO; 2.58 ms in the fat-LTO build). With the category column
  as `u8` instead of f64: **1.46 ms (−37%)**.
* **Mechanism:** 32× redundant streaming of the same 16 MB + 32×
  SelectZero intermediates vs one pass with register-resident
  accumulators. This is an orchestration cost imposed by rul's
  one-scalar-output-per-program model (a real rul limitation,
  documented in the README) — not a kernel inefficiency.
* **Expected gain:** Q5 rul path ~37–78 ms → ~2.3 ms (**~16–34×**).
  Q5 would go from the weakest rul margin over SQLite (~13×) to
  ~270–440× (**ESTIMATE** from the measured glue time vs SQLite's
  626–1,020 ms range). **Effort:** S–M (the glue loop is ~10 lines;
  the work is re-plumbing Q5 to use it and keeping the rul path as a
  correctness cross-check). **Risk:** the result is then computed by
  glue, not rul — the README must say so, exactly as it already does
  for the v2 index. Exactness is preserved (integer-valued data,
  f64-exact sums; verified by the existing exact-equality gate).
* **Verdict: DO NOW — the #1 optimization in this audit.**

### (j) MultiCore schedule path — why it loses

* **Current cost (measured):** Q1 SumAll exec_ns at 1M rows:
  single-core 379–386 µs vs MultiCore 487–536 µs (**+29–39%**).
  Headline v2 run agrees (Q1 MC 813 µs vs 376 µs in a noisier
  window). At 1,000 elements the two are identical (2.1–2.2 µs).
* **Mechanism (code-derived from rul engine):** the MultiCore branch
  engages only when `domain_len >= L1_TILE_LEN * 16` = 16,384
  elements (hence no difference at 1,000). Above that,
  `eval_general_tiles_multicore` / `run_fast_predicated_multicore`
  call `std::thread::scope` and **spawn up to 8 fresh threads on
  every single execution**, partition tiles statically, and join.
  On this VM (~1.5 effective vCPUs, throttled shared cores) the
  spawn + partition + join overhead and cross-core partial-sum
  traffic exceed any parallel gain at 8 MB scale. There is no
  persistent thread pool in rul's engine.
* **Options:** (i) policy gate: use MultiCore only when
  `domain_len` is large **and** `available_parallelism` is real —
  DO NOW as configuration; (ii) persistent pool in the rul fork —
  L effort, unmeasurable benefit on this VM, DON'T DO now.
* **Verdict: keep single-core on this VM (DO NOW, policy); pool
  DON'T DO.**

### (k) Memory layout / data types

* **Facts:** all columns are f64 (8 B/value): id (values 0..999,999 —
  needs 20 bits), category (0..15 — 4 bits), amount (1..10,000 —
  14 bits). Three columns = 24 MB per 1M rows where ~9 MB would do
  (id i32 4 MB + amount i32 4 MB + category u8 1 MB). Vec<f64>
  allocations are 8-byte aligned; rul's own docs describe 64-byte
  aligned arenas, but our input slices come from plain Vecs
  (code-derived; penalty **ESTIMATE** < a few % at these tile sizes).
* **Measured sizing:** a plain Rust sum over the amount column as
  f64 = 1.075–1.083 ms (7.4 GB/s, scalar — FP addition cannot be
  freely re-associated, so LLVM does not vectorize it) vs the same
  data as i32 summed into i64 = 86–87 µs. **Caution:** most of that
  12× is integer auto-vectorization, *not* data width — rul already
  vectorizes f64 (its Q1 exec is 379 µs ≈ 21 GB/s). The honest
  width-only claim: halving the amount column to i32 halves bytes
  read, so a bandwidth-bound scan's floor drops from ~380 µs to
  ~190 µs **IF** an engine had i32 lanes (**ESTIMATE, ~2× ceiling**).
  rul's columnar engine is f64-only (verified in v1), so this gain
  is only realizable in glue today — where it *was* realized and
  measured for group-by: category as u8 cut the glue pass from
  2.32 ms to 1.46 ms (−37%).
* **Options:** store category as u8 and amount as i32 in the glue
  layer (converting to f64 slices only where rul programs need
  them — conversion cost ~ one pass, which negates the gain for
  one-shot rul queries; it pays off for glue-native paths like
  group-by and the index); 64-byte-aligned column allocation
  (custom allocator or padded Vec) — **ESTIMATE** small.
* **Verdict: DO LATER, glue-side only** (u8 category is a measured
  win for the group-by path in (i); an i32 amount column only pays
  if more glue-native compute lands).

### (l) Compiler / build profile

* **Current:** `opt-level 3`, thin LTO, `codegen-units 1`,
  `target-cpu=native` (via RUSTFLAGS).
* **Measured A/B:** rebuilding the harness with `lto = "fat"`:
  Q1 exec 407 µs (vs 380–386 µs thin), group pass 1.240 ms (vs
  1.156–1.168), glue group-by 2.58 ms (vs 2.31–2.32), mixed-key
  index 394 ns (vs 405–416). **No gain — fat LTO is within noise or
  slightly worse on every item.**
* **Not measured:** `panic = "abort"` (affects binary size / unwind
  tables, not these loops — **ESTIMATE** ~0%), PGO (could plausibly
  give single-digit % on branchy glue code, **ESTIMATE**, M effort
  to wire up representatively).
* **Verdict: DON'T change the profile.** `target-cpu=native` is
  already the big lever and it is on.

### (m) Benchmark harness itself

* **Timer floor (measured):** an empty closure through the same
  `median_time(201)` = **50 ns**; a bare `Instant::now()` call =
  48–52 ns. Consequences:
  * **Q4-v2's headline 80 ns is only ~1.6× the timer floor** — its
    relative measurement error is large, and it also repeats one
    fixed key (731,947) so the binary search's ~20 probe cache lines
    stay hot. It should never be quoted without the mixed-key
    diagnostic (below), which amortizes timing over 10,000 distinct
    random keys: **394–416 ns/lookup**.
  * Q3-v2's 2 µs is ~40× the floor — trustworthy as an order of
    magnitude, still dominated by fixed engine overhead (see (d)).
* **Warmup/median design:** 3 warmup reps + median of 21 (51/201 for
  the µs-scale queries, 11 for Q5) is reasonable; the shared VM's
  run-to-run variance (±20%, and SQLite's Q5 moved 626 → 1,020 ms
  between the v1 and v2 days) is a bigger error source than the
  timer. Ratios within one run are the reliable unit — the audit
  follows the same rule.
* **`black_box` usage:** present on the v2 index timings and Q5
  SQLite/rul rows, absent (`let _ =`) on most scan rows. For the
  scan rows the results feed `assert`-checked values earlier and the
  closures borrow live data, so dead-code elimination is unlikely,
  but adding `black_box` uniformly would remove the doubt for
  ~zero cost. **Effort:** S. **Risk:** none.
* **Verdict: DO NOW (cosmetic but cheap): uniform `black_box`;
  always pair the Q4 headline with the mixed-key diagnostic.** The
  methodology itself (exact-equality gate, medians, query-plan
  proof) is sound and was not changed by this audit.

---

## Deep-dive diagnostics (NEW — not headline replacements)

### Mixed-key point lookups (10,000 random keys)

Same key set for both engines, per-lookup average amortized over the
whole batch (timer floor negligible at this scale):

| engine | total for 10,000 lookups | per lookup |
|---|---:|---:|
| rul-sqlite v2 PkIndex (binary search) | 3.94–4.16 ms | **394–416 ns** |
| SQLite prepared statement (`prepare_cached`, B-tree) | 133.2–139.1 ms | **13.3–13.9 µs** |

→ The honest, cold-key advantage of the v2 index is **~34×**, not
the ~150× suggested by the repeated-single-key headline (80 ns).
Both numbers are now on record; the 34× is the one to quote.

### Mixed-start range sums (100 ranges × 1,000 rows, random starts)

Index bounds + rul slice ReduceSum: 568–616 µs total =
**5.7–6.2 µs/range**, vs SQLite's B-tree range headline of 69 µs
(repeated fixed range) — ~11× on random starts, vs ~34× on the
fixed range. The gap between fixed and random starts is the
per-execution verify+plan overhead in (d) plus cold probe lines —
another reason item #3 in the roadmap (pre-verified execute) is
worth doing if small-query latency becomes a product metric.

### SQLite query-plan proof (unchanged from v2)

`events_pk` lookups show `SEARCH … USING INTEGER PRIMARY KEY`;
`events_clustered` shows `SCAN` — the index/scan labels in all
tables refer to real plans, re-verified by the harness in the
main binary's output.

---

## What this audit did NOT change

* No headline methodology, workload, dataset, or previously
  reported number was altered. `src/main.rs` is untouched by this
  audit; the only new artifacts are this document and the
  (external, `/tmp`) profiling harness.
* SQLite remains the far more general system; every optimization
  above is inside rul-sqlite's narrow, measured niche (RAM-resident,
  numeric, single-table workloads), as the README's verdict states.

## Appendix — raw harness output (run 2, thin LTO)

```
# rul-sqlite component profile (n=1000000, this VM, medians)
harness_floor empty closure median_time(201): 50 ns
harness_floor Instant::now() call: 48 ns
gen_dataset 1M rows (splitmix, no clustered): 19.314 ms
clustered(): argsort 1M by amount + 1 gather: 55.797 ms
write_col current (per-element):  3.982 ms
write_col bulk (one memcpy):      3.244 ms
read_col current (per-element):   11.107 ms
read_col bulk (memcpy):           10.429 ms
clone one 8MB column:   304.0 µs
clone two 8MB columns:  728.8 µs
build_program SumAll:   371 ns
build_program FilterAgg: 851 ns
verify_program standalone (SumAll, 2 nodes): 671 ns
Q1 SumAll execute_tier2: verify_ns 1.4 µs | exec_ns 385.5 µs | 20.75 GB/s
Q2 FilterSum execute_tier2: verify_ns 1.5 µs | exec_ns 150.8 µs
Q1 SumAll MultiCore exec_ns median (1M): 535.5 µs
SumAll 1000 elems single-core total: 2.2 µs
SumAll 1000 elems MultiCore total:  2.2 µs
ArenaZoneMap::build 1M: 1.125 ms
Q2c-diag SUM clustered, no zonemap: 157.2 µs
Q2c-diag SUM clustered, zonemap:    4.0 µs
PkIndex build: argsort 5.352 ms | 2 gathers 11.328 ms
Q5 one group pass: verify_ns 4.4 µs | exec_ns 1.156 ms -> x32 ~= 37.142 ms
Q5 glue single-pass group-by (count+sum, 16 groups): 2.323 ms
plain Rust sum scan: f64 (8MB) 1.075 ms (7.4 GB/s) | i32 (4MB) 86.4 µs (46.3 GB/s)
Q5 glue group-by with u8 category column: 1.455 ms
SQLite insert 1M rows (1 table, prepared, single tx): 519.107 ms
DIAG mixed-key point x10000: v2 index 405 ns/lookup | SQLite prepared 13.9 µs/lookup
DIAG mixed-start range-sum x100: 6.2 µs/range
```

(Run 1 agreed within ±20% on every line; the fat-LTO A/B run is
quoted in section (l). Harness source: `/tmp/profile-harness/src/main.rs`,
rebuildable with `cargo build --release --offline` in that directory.)
