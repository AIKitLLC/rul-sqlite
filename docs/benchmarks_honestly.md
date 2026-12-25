# Benchmarks, honestly

**Last refreshed 2026-12-24** against `main` @ `147635d` (**Rul v1.3.3** @ `e63c76b5`, official `rul-lang/rul`, `arrow-*/parquet 60.2.0`, `sqlparser 0.64.0`, `oxc 0.164.0`, `zstd 0.14.6`, `lz4_flex 0.14.2`). Published 1M SQLite snapshot [`benchmark.json`](benchmark.json) @ `147635d9` (`2026-12-25T01:01:15Z`, SQLite 3.55.0 / `rusqlite 0.44`, DuckDB 2.0.1, Polars 2.2.0, Node v24.24.0); **same-host `Frame delta`** (`b1e895c → 147635d`): Q1 `+1.16%`, Q2 `+0.27%`, Q5 `-0.25%` (all inside ±3%). Subsystem reports: **1M/10M/100M scale matrix** ([`bench_scale_matrix_2026-12-21.md`](bench_scale_matrix_2026-12-21.md)), F2 ANN & `1M × 768` mmap ([`bench_compare_2026-12-21_ann.md`](bench_compare_2026-12-21_ann.md)), Quality+Speed trading & persisted mmap ([`bench_trading_2026-12-21.md`](bench_trading_2026-12-21.md)), 4-engine head-to-head ([`bench_head2head_2026-12-21.md`](bench_head2head_2026-12-21.md)), `RULB1` zstd/`SplitBlockBloom`/CRC32C ([`bench_bundle_dict_364.md`](bench_bundle_dict_364.md)), Parquet Range `PAR1` coalesce ([`bench_range_reader_229.md`](bench_range_reader_229.md)), and disk-spilling HashAgg/Grace Join ([`bench_spill_420.md`](bench_spill_420.md)).

The standalone statement of this project's claim discipline: what a
number on the [Pages site](index.html) means, what it does not mean,
and how to re-run the evidence yourself. The rules below are the same
ones enforced on contributors in
[`../CONTRIBUTING.md`](../CONTRIBUTING.md) and
[`benchmark_protocol.md`](benchmark_protocol.md) — this page exists so
a reader never has to take a headline on faith.

## What a scoped claim is

Every published number carries four things: the **dataset** (shape
and size), the **machine class**, the **versions** compared, and a
**link to the bench doc or artifact** that produced it. See the
[current published samples](benchmark.json), the
[Q1–Q26 native reference](reference.json), and
[reproduction instructions](../scripts/bench_compare/README.md).
A number quoted without that scope is not a claim this project makes.

## Current published snapshot (2026-12-25 UTC, `147635d`, SQLite 3.55.0)

Dataset: in-memory, single-table `events(id, category, amount)`,
1,000,000 rows, deterministic `splitmix64` (`seed = 0xA17_5EED_0000_0001`),
medians of 15 reps (3 warmups) on GitHub Actions Linux x86\_64
(`AMD EPYC 7763 64-Core Processor`, 4 logical CPUs), comparing `rul-sqlite` (`rustc 1.100.1`),
**SQLite 3.55.0** (`rusqlite 0.44`), **DuckDB 2.0.1**, **Polars 2.2.0**,
and `rul-sqlite` **WASM (Node.js v24.24.0)** — raw samples in
[`benchmark.json`](benchmark.json) (`rev 147635d9`, `2026-12-25T01:01:15+00:00`):

| Query | `rul-sqlite` | `WASM (Node.js)` | vs SQLite 3.55.0 | vs best external competitor |
|---|---:|---:|---:|---:|
| Q1 full-scan COUNT+SUM | 0.153 ms | 0.309 ms | ~292× (44.62 ms) | ~5.7× (`DuckDB memory t4`, 0.871 ms) |
| Q2 filter agg (~1%) | 0.246 ms | 3.228 ms | ~145× (35.76 ms) | ~6.4× (`DuckDB memory t4`, 1.580 ms) |
| Q3 PK range 1,000 rows † | 0.150 µs | 5.31 µs | ~343× (51.47 µs) | overhead-dominated (see † note) |
| Q4 point lookup (15-key †) | 0.040 µs | 2.19 µs | ~17.5× (0.701 µs) | overhead-dominated (see † note) |
| Q5 GROUP BY 16 groups | 0.759 ms | 1.053 ms | ~412× (312.53 ms sorter; see best-plan note below) | ~4.5× (`DuckDB memory t4`, 3.413 ms) |

> **Why cross-host `bench_compare_2026-12-25.md` shows `+59%..+87%` vs `2026-12-24_run0002`:** `run0002` ran on `Intel(R) Xeon(R) 6975P-C` whereas `2026-12-25` ran on `AMD EPYC 7763` (`SQLite` also moved `26.26 → 44.62 ms`, `+70%`, and `Polars` moved `1.06 → 1.86 ms`, `+75%`). The same-host interleaved **`Frame delta`** check (`b1e895c → 147635d`, `AMD EPYC 9V74`, CI run `51697915394`) confirms **no regression**: `Q1 +1.16%`, `Q2 +0.27%`, `Q5 -0.25%` (all inside ±3%).

### Recent subsystems benchmarked honestly on `main` @ `147635d` (Apple M1 Max, release)

- **Bundle Zstd, `SplitBlockBloom` (`RULP2`) & Castagnoli `CRC32C` (`#416`, `#418` — [`bench_bundle_dict_364.md`](bench_bundle_dict_364.md)):** size-gated zstd cuts raw `.dict` bundles `589,858 → 295,888 B` (`-49.8%`) and `FSB(20/32)+U256` bundles `468,649 → 274,999 B` (`-53.4%` vs raw `.dict`; random `tx_hash` stays raw). At 100k keys, `SplitBlockBloom` holds `0.983%` FPR (`131 KiB`) vs legacy `BundleBloom`'s `11.88%` (`65 KiB` cap), though at 10k equal bytes legacy FPR is slightly lower (`0.212%` vs `0.373%`). `crc32c_bytes` runs `9.3×–17.7×` faster than `sha256_bytes` (local checks only; SHA-256 remains mandatory for remote `RULB1`).
- **Parquet Range `PAR1` coalesce & `0 unsafe` (`#414`, `#417` — [`bench_range_reader_229.md`](bench_range_reader_229.md)):** `arrow-*/parquet 60.2.0` + coalescing `(0, 4)` drops `scenario_A` `22 → 21` Range reqs and `scenario_C` `4 → 3` reqs (`-25%`) with `0` extra bytes transferred and `0 unsafe` in `range_reader.rs`.
- **External disk-spilling HashAgg & Grace Join (`#420` — [`bench_spill_420.md`](bench_spill_420.md)):** at 1M rows (`1 MiB` budget, APFS SSD), `HashAgg` RSS drops `117.53 → 59.23 MiB` (`-49.6%`) and `HashJoin` RSS drops `121.55 → 36.06 MiB` (`-70.3%`), trading **`1.69×–2.07×`** elapsed time for disk I/O.
- **`SqlDb::load_table_f64` (`#415`):** `channel_bench` (100k rows) cold SQL bridge build dropped **`159 ms → 1 ms`** (~`159×`); `GROUP BY` query latency stays execution-dominated (`1.06×` ratio).
- **`rul-sqlite-wasm-lite` (`#419`):** standalone `no_std` C-ABI module (`wasm/lite/`) measures **`2,801 B` raw / `2,188 B` gzip-9** (`8,192 / 4,096 B` ratchet) vs `381,372 B` / `128,219 B` full module (and `AlienDW-Lite` `42.1 KiB` / `16.2 KiB` gz — narrower scope: zone-map/SBBF/filter-agg/CRC32C only, no query planner).
- **Offline Lean 4 certificates (`#422`, `proofs/lean4/`):** zero runtime/Cargo dependency; static guard reports `0 sorry`/`0 sorryAx`/`0 admit`/`0 axiom`, **but Lean kernel typechecking is `[SKIP]` / UNVERIFIED locally** because `lean`/`lake`/`elan` are not installed on this host.

Compare engines **within one run** — never across hosts or dates. Two
SQLite-fairness caveats apply directly to this table:

- **SQLite 3.46.0 → 3.55.0 changed Q5 materially:** in same-host
  interleaved A/B (`scripts/bench_compare/noise_floor.py`, 5 rounds each,
  identical rul code; recorded in [`bench_compare_2026-12-18.md`](bench_compare_2026-12-18.md)),
  upgrading bundled SQLite cut SQLite's Q5 `GROUP BY` time by −43.8%
  (388.5 → 218.3 ms) while Q1–Q4 moved ≤0.8%. Older SQLite 3.46 columns
  overstated rul's Q5 lead.
- **SQLite's best plan matters:** without an index, SQLite answers Q5
  through its general sorter (213–228 ms); with a covering index
  `(category, amount)`, SQLite 3.55.0 answers the same Q5 shape in
  **35.1 ms** ([`sqlite_groupby_bound.rs`](../crates/bench/examples/sqlite_groupby_bound.rs),
  [`sqlite_upstream_groupby_2026-12-18.md`](sqlite_upstream_groupby_2026-12-18.md)).
  Quote rul vs SQLite against the best plan whenever comparing SQLite
  workloads that can carry an index.

### Scale matrix: 1M → 10M → 100M rows (2026-12-21, #42)

Same-host isolated-subprocess measurements on **Apple M1 Max** (`10-core`: `8P + 2E`, `32 GiB` RAM, `RUSTFLAGS="-C target-cpu=native"`, exact-equality gated before timing; full tables, BEFORE→AFTER deltas, and raw samples in [`bench_scale_matrix_2026-12-21.md`](bench_scale_matrix_2026-12-21.md) / [`bench_scale_matrix_2026-12-21.json`](bench_scale_matrix_2026-12-21.json)):

| Scale | `Q1` (`rulite` vs DuckDB 2.0.1 vs SQLite 3.55.0) | `Q2` `amount > 9900` | `Q5` `GROUP BY` 16 | Peak RSS (`rulite` / DuckDB / SQLite) |
|---:|---|---|---|---|
| **1M** (15 reps) | `0.117` vs `0.686` (`5.86×`) vs `34.67 ms` (`296×`) | `0.183` vs `0.938` (`5.13×`) vs `32.58 ms` | `0.295` vs `1.848` (`6.26×`) vs `267.1 ms` | `26.4–27.0` / `119.4–123.5` / **`23.4 MiB`** |
| **10M** (7 reps) | `0.961` vs `3.259` (`3.39×`) vs `469.1 ms` (`488×`) | `0.961` vs `4.366` (`4.54×`) vs `413.6 ms` | `1.501` vs `13.06` (`8.70×`) vs `3,100 ms` | `241.3–242.4` / `324.8–329.9` / **`176.2 MiB`** |
| **100M** (3 reps) | `8.825` vs `29.40` (`3.33×`) vs `3,716 ms` (`421×`) | `8.271` vs `35.80` (`4.33×`) vs `3,474 ms` | `14.44` vs `103.5` (`7.17×`) vs `39,759 ms` | `2,314–2,393` / `1,833–2,196` / **`1,717 MiB`** |

**Honest scope & losses at scale:** (1) All three engines fit in RAM (`< 2.4 GiB / 32 GiB`) — out-of-core spill is not tested. (2) **Both SQLite (`1,717 MiB`) and DuckDB (`1,833–2,196 MiB`) beat `rulite` (`2,386 MiB`) on 100M peak RSS** due to compressed storage vs `rulite`'s uncompressed `3 × f64` + `u8`. (3) Before block-packed `AmountGt` landed in this PR, DuckDB 2.0.1 beat `rulite` on `Q2` by `1.61×` at 10M and `2.00×` at 100M; non-integer `Q2` shapes that cannot pack still fall back to `Plan::Pair`, and one-shot ad-hoc `Q2` thresholds pay `AmountGt::prepare`'s one-time `139–203 ms` inspect pass at 100M. (4) At 1M rows, `rulite` 1T beats 4T–10T on `Q1`/`Q2` due to thread-spawn overhead.

### Archived Phase 6 comparison (2026-12-10, SQLite 3.46)

Kept for historical continuity (`AMD EPYC 9D25`, ~1.5 effective vCPUs,
SQLite 3.46, DuckDB 2.0.1, Polars 2.2.0 —
[`bench_compare_2026-12-10_phase6-f2.md`](bench_compare_2026-12-10_phase6-f2.md)):

| Query | rul-sqlite | vs SQLite 3.46 | vs best competitor |
|---|---:|---:|---:|
| Q1 full-scan COUNT+SUM | 0.399 ms | ~150× | ~2.5× |
| Q2 filter agg (~1%) | 0.831 ms | ~62× | ~2.4× |
| Q5 GROUP BY 16 groups | 1.23 ms | ~347× | ~4.1× |

## Why Q3/Q4 are marked †

Q3 (PK range, 1,000 rows: `110 ns` vs SQLite `29.37 µs` in
[`benchmark.json`](benchmark.json)) and Q4 (point lookup: `30 ns` vs
SQLite `520 ns` across the 15-key lookup sequence in `benchmark.json`,
or `0.011 µs` vs `3.000 µs` across 10,000 random keys in
[`bench_compare_2026-12-18.md`](bench_compare_2026-12-18.md)) are
**overhead-dominated rows**: the DuckDB/Polars figures are ~entirely
per-statement fixed cost (SQL parse/plan or Python-API dispatch), and
the rul-sqlite/SQLite Q4 figures are mixed-key diagnostic averages.
They show the frame API's fixed-cost advantage in a many-small-queries
regime; they are **not kernel-speed comparisons** and must not be
quoted as such. The project's own history shows why the rule exists:
an earlier headline quoted Q4 as "80 ns ≈150×" from a single repeated
warm key — that figure is retired; the mixed-key diagnostic is the
publishable form.

## Losses are printed next to wins

A claim set that only shows wins is marketing; this project's rule is
that the caveats and losses ship beside the numbers:

- **Mixed OLTP writes (`examples/sqlite-oltp`, #61):** SQLite plainly
  wins row-by-row inserts, point updates, and mixed OLTP write loops
  where L4's snapshot-rebuild `UPDATE`/`DELETE` pays full-table rewrite
  cost ([`../examples/sqlite-oltp`](../examples/sqlite-oltp)).
- **Pre-index v1 table:** the Pages site still carries the v1 table
  where SQLite beat the scan path by ~29× (Q3) and ~107× (Q4) before
  the index layer existed.
- **Scope & file format:** `rul` itself has no index, persistence,
  transactions, or SQL; `rulite` L4 uses its own directory/epoch format
  and **cannot open native SQLite `.db` files** (explicitly out of
  scope, #4 / #319; #229 is a proposed bulk importer spec only). See
  [`feature_matrix_sqlite_2026-12-09.md`](feature_matrix_sqlite_2026-12-09.md).
- **Verify-once & plan cache (#8 & #50 closed):** on Rul v1.3.3 GA (`e63c76b5`),
  cached programs verify once (`VerifiedHandle` /
  `rul::engine::VerifiedProgram`, `verify_ns == 0` across `PlanCache`,
  `Engine`, `AmountGt`, `RulHost`, BM25, `rulite-vec`, and WASM), and
  the ≤1 µs bar is met for the built-in verified `SumAll` handle
  (972 ns paired median, 156 ns handle-only on the post-merge Linux run
  that closed #8) — there is still **no general sub-microsecond SQL,
  storage, or WASM guarantee**.
- **Vector ANN (#9 / #34 / #35 / #102 / #111):** exact `NearestK` / `Collection::search` / `MmapCollection::search` remain the default and oracle. Opt-in Direct-SIMD `Sq8Index` / `Sq4Index` + `HnswIndex` behind the adaptive planner (`probe_data_shape` + `plan_vector_search`) clear `#9`'s `≥0.95 @ ≥5×` bar on rotated-interleaved `1M × 128` uniform (`8.33×` L2 / `12.24×` Cosine @ `recall@10 = 1.000`) and disk-resident `1M × 768` mmap (`16.38×` L2 / `13.17×` Cosine @ `recall@10 = 1.000` with `744.1 MiB` dirty heap vs `2,978 MiB` materialized) on Apple M1 Max with `-C target-cpu=native` — full tables & caveats in [`bench_compare_2026-12-21_ann.md`](bench_compare_2026-12-21_ann.md). Same-machine 4-engine head-to-head vs `sqlite-vec 0.1.9`, `LanceDB 0.42.1` (flat + IVF_PQ default/tuned), and `DuckDB 2.0.1 VSS` (HNSW default/ef200) on `100k × 128` uniform & clustered (including where each competitor wins on Arrow ingest, on-disk size, HNSW build speed, and SQL/SQLite ecosystems) lives in [`bench_head2head_2026-12-21.md`](bench_head2head_2026-12-21.md), alongside the standalone examples:
  [`../examples/sqlite-vec-compare`](../examples/sqlite-vec-compare) (#39),
  [`../examples/duckdb-vss-compare`](../examples/duckdb-vss-compare) (#40),
  [`../examples/lancedb-compare`](../examples/lancedb-compare) (#53),
  and [`../examples/libsql-compare`](../examples/libsql-compare) (#54).
- **Resource & multi-axis accounting:** query latency is paired with
  isolated **RSS, CPU time, active disk footprint, and snapshot load
  break-even** in [`checks/rss`](checks/rss), [`checks/cold`](checks/cold),
  [`mcp_codegraph_proof_2026-12-18.md`](mcp_codegraph_proof_2026-12-18.md),
  and the parallel codegraph gate
  [`../scripts/bench_codegraph_gate.py`](../scripts/bench_codegraph_gate.py) (#303).

## The shared-VM & noise-floor caveat

CI and shared-VM hosts exhibit substantial run-to-run jitter: on a
single host with identical code, `rul-sqlite`'s run-to-run spread
measured ±35% (Q1), up to ±71% (Q2), and ±18% (Q4) while medians
stayed stable ([`bench_compare_2026-12-18.md`](bench_compare_2026-12-18.md)).
Therefore:

- Comparisons are only valid **within one run** (same process/host
  state), never across hosts or dates.
- The frame-path regression gate (>3%) is enforced via **interleaved
  same-host A/B** (`scripts/bench_compare/noise_floor.py` and the
  paired `frame-delta` CI check), not from single-run point diffs.
- Bench docs record discarded runs and why (e.g. a throttled window, a
  missing `RUSTFLAGS=-C target-cpu=native` build) rather than silently
  re-rolling.

## Correctness before speed

No timing is accepted from a run whose results were not first proven
**exactly equal** to the reference:

- The native harness asserts exact equality vs SQLite (Q1–Q26 in
  [`reference.json`](reference.json)) and panics on mismatch;
  `scripts/bench_compare/` checks every engine against the generator
  reference before timing.
- L3 SQL correctness is checked against real SQLite by the 228-statement
  parity suite, the Non-TPC 8-shape analytical suite (#317), the L3
  error-message matrix (#319), and the sqllogictest-format runner with
  53 SQLite-checked seed statements (#36 — **no upstream sqllogictest
  corpus numbers are claimed**; see [`test_suites_2026-12-09.md`](test_suites_2026-12-09.md)).
- Approximate features (F4 sketches) are firewalled by name and type
  from every exact path and publish their measured error bounds instead
  of exact figures.

## Re-run the evidence

Fast package-scoped path (see [`../CONTRIBUTING.md`](../CONTRIBUTING.md), #318):

```bash
export PATH="$HOME/.cargo/bin:$PATH"
export RUSTFLAGS="-C target-cpu=native"   # required; without it kernels measure ~2× slower
cargo build --release -p rulite-bench
RULITE_N=10000 ./target/release/rul-sqlite   # fast smoke + exact-equality gates
./target/release/rul-sqlite                  # full 1M-row gates vs SQLite, then benches
```

Full competitor, interleaved A/B, and codegraph multi-axis gates:

```bash
python3 scripts/bench_compare/snapshot.py --verify    # verify benchmark.json & Pages snapshot
python3 scripts/bench_compare/noise_floor.py          # same-host interleaved A/B noise check
python3 scripts/bench_compare/run_bench_compare.py    # legacy full competitor comparison
python3 scripts/bench_codegraph_gate.py --rounds 3    # speed, CPU, RSS, disk, recall & determinism
```

Upstream `rul`'s own figures (e.g. its 51.53 GB/s "logical bandwidth")
are **rul's self-reported numbers**, cited as such wherever they
appear — this project verified the *mechanism* on differently-shaped
workloads, not `rul`'s absolute numbers. The Tier-1 harness
re-measurement (2026-12-11, [`bench_t1_harness_2026-12-11.md`](bench_t1_harness_2026-12-11.md))
rebuilt the claim's own workload shape: the "logical" figure is a
function of the zone-map skip rate (≈25–26 GB/s at ≈51% skip,
≈119–125 GB/s at 90% skip, 1.3–2.8 GB/s effective unskipped, all on
this project's shared VM), so it must never be quoted without its
skip rate, data shape and machine attached.
