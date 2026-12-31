# SQL Add-ons Benchmark — `rulite-stats` Moments, `TDigest` `APPROX_QUANTILE` & `EXPLAIN` (`#498`)

Date: `2026-12-30`  
Base commit: `094415b`  
Branch: `feat/w3-sql-addons`  
Ref: https://github.com/AIKitLLC/lumilink-be/issues/8033

## Scope & Architecture

Wired existing zero-external-dependency Layer 0 leaf crates `rulite-stats` and `rulite-zonemap` into `rulite-sql` (Layer 1, `0` new external dependencies, `0` `unsafe` in `crates/sql/src/` and `crates/sql/tests/`; `CountingAlloc` is confined strictly to `crates/sql/examples/sql_addons_bench.rs`):

- `crates/sql/Cargo.toml`: added `rulite-stats = { version = "0.6.0", path = "../stats" }` and `rulite-zonemap = { version = "0.6.0", path = "../zonemap" }`.
- `Cargo.lock`: strictly `+2` lines (`rulite-stats` and `rulite-zonemap` under `rulite-sql` dependencies).
- `crates/sql/src/lib.rs`:
  - **Statistical aggregates** backed exclusively by `rulite-stats::Moments` (Sterbenz-shift exact streaming central moments, numeric-only): `STDDEV` / `STDDEV_SAMP` (`ddof = 1`), `STDDEV_POP` (`ddof = 0`), `VARIANCE` / `VAR_SAMP` (`ddof = 1`), `VAR_POP` (`ddof = 0`), `SKEWNESS` (population skewness, `n >= 3`), and `KURTOSIS` (population excess kurtosis, `n >= 4`).
    - Documented SQL NULL convention for undefined moments: empty selections, `InvalidDdof` (e.g. singleton sample stddev/variance), `InsufficientSamples` (`n < 3` skewness, `n < 4` kurtosis), and `ZeroVariance` (constant column skewness/kurtosis) return `Value::Null`.
    - `NaN`, `±inf`, moment overflow, invalid accumulators, `TEXT` arguments, `DISTINCT`, `*`, window modifiers, and wrong arities fail closed (`SqlError::Type` / `Unsupported` / `Schema`).
  - **`APPROX_QUANTILE(col, q)`** backed exclusively by `rulite-zonemap::TDigest` (default compression `100`, numeric-only). Fails closed on non-finite `q`, `q < 0.0 || q > 1.0`, non-numeric/invalid literal `q`, `NaN` column data, wrong arity, `DISTINCT`, `*`, or empty input selection (`0` matching rows -> `SqlError::Type`). `GROUP BY` with `0` matching groups returns `0` rows (standard SQL). `-0.0` quantile literals canonicalize to `+0.0`.
  - **Zero-`joined`-Vec `direct_global` fast path** + per-column caching: single-table unfiltered global aggregates using only `COUNT(*)`, stats, `APPROX_QUANTILE`, or `APPROX_COUNT_DISTINCT` skip allocating the full `(0..n)` `Vec<(usize, usize)>` (saving `16 MiB` at `1M` rows) and borrow the column slice directly (`0` gather copy). Multiple stats or quantiles on the same column in a query (or `GROUP BY` group) share one `Moments` / `TDigest` build.
  - **`EXPLAIN [QUERY PLAN] <SELECT ...>`**: shares `bind_query()` (single source of truth with `exec_query()`) and returns deterministic two-column `(step, detail)` rows covering `SCAN`, `JOIN`, `FILTER` (truthfully reporting `filter_agg_multi`, `filter_agg_in`, mixed `+row_filter`, or `none (row_filter)`), `GROUP_BY`, `AGGREGATE` (exact kernel per aggregate and `direct_slice` vs `gathered`), `PROJECTION`, `DISTINCT`, `ORDER_BY`, and `LIMIT` without scanning row data. Unsupported modifiers (`ANALYZE`, `VERBOSE`, `ESTIMATE`, `FORMAT`, options, `DESC`/`DESCRIBE`, non-`SELECT` statements) and invalid inner SQL fail closed with typed errors.
  - Preserved exact `execute_script` unsupported-statement wording required by `crates/sql/tests/quality.rs:112`.
- `crates/sql/tests/addons_stats_quantile_explain.rs` (new, 5 integration tests).
- `crates/sql/examples/sql_addons_bench.rs` (new benchmark harness).

## Host & Contention Disclosure

- Machine: `arm64` Apple M1 Max
- Compiler: `rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1 (3acc79c0c 2026-11-05)`
- Profile: `--release` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`), `RUSTFLAGS="-C target-cpu=native"`
- **Host load average (concurrent swarm contention):** start `{ 43.24 58.73 81.13 }`, end `{ 40.53 57.07 80.01 }`
- Benchmark schedule: AB/BA interleaved `B, A, A, B, B, A` (`3` fresh subprocesses per mode, `reps = 5` per subprocess; `swaps = 0` on all `12` `/usr/bin/time -l` runs).
- Note on methodology: `before` executes raw inline `naive_welford` / `to_vec()+sort_unstable_by` on slices (`explain` has no pre-`#498` baseline, timed as empty `black_box(0usize)`). `after` executes full `db.execute(sql)` including AST cache lookup (`stats_1e16` and `quantile_p95` warmed once; `explain` intentionally uncached, running full `sqlparser` parse + schema bind + plan formatting every call). Because of load `40–81`, hardware counters (`instructions_retired`, `cycles_elapsed`), `min`, and allocations are reported alongside `med / p95 / max`.

## AB/BA Interleaved Matrix (`med` = median of 3 runs, `min` = global min, `p95`/`max` = worst run)

| Workload | `n` | BEFORE `med / min / p95 / max` (ns) | AFTER `med / min / p95 / max` (ns) | Primary / Secondary Error (BEFORE -> AFTER) | Allocs / B (BEFORE -> AFTER) |
|---|---:|---:|---:|---:|---:|
| `stats_1e16` | `1,000` | 5,712.91 / 5,628.55 / 34,484.38 / 34,484.38 | 7,326.25 / 7,046.88 / 9,775.62 / 9,775.62 | `var_pop` `7.571e-4 -> 1.048e-15`; `skew` `1.713e-3 -> 1.130e-17` | `0 / 0 B` -> `37 / 1,387 B` |
| `stats_1e16` | `10,000` | 56,512.50 / 56,466.65 / 97,556.25 / 97,556.25 | 59,916.70 / 58,208.35 / 153,352.10 / 153,352.10 | `var_pop` `2.952e-4 -> 2.095e-15`; `skew` `5.891e-4 -> 6.969e-19` | `0 / 0 B` -> `37 / 1,387 B` |
| `stats_1e16` | `100,000` | 650,889.00 / 565,138.67 / 1,497,333.33 / 1,497,333.33 | 599,528.00 / 578,916.67 / 901,736.00 / 901,736.00 | `var_pop` `4.175e-5 -> 1.449e-14`; `skew` `1.011e-4 -> 1.330e-18` | `0 / 0 B` -> `37 / 1,387 B` |
| `stats_1e16` | `1,000,000` | 8,459,861.33 / 6,155,847.33 / 32,225,041.67 / 32,225,041.67 | 7,543,722.33 / 5,939,902.67 / 26,360,305.33 / 26,360,305.33 | `var_pop` `4.323e-6 -> 5.116e-14`; `skew` `1.432e-5 -> 5.188e-20` | `0 / 0 B` -> `37 / 1,387 B` |
| `quantile_p95` | `1,000` | 11,753.96 / 8,565.42 / 35,376.25 / 35,376.25 | 49,859.79 / 39,546.46 / 240,958.95 / 240,958.95 | norm err `0.000e0 -> 6.613e-4` | `1 / 8,000 B` -> `22 / 51,375 B` |
| `quantile_p95` | `10,000` | 162,164.55 / 105,137.50 / 4,372,095.85 / 4,372,095.85 | 708,247.90 / 650,737.50 / 3,236,237.50 / 3,236,237.50 | norm err `0.000e0 -> 1.767e-4` | `1 / 80,000 B` -> `22 / 47,535 B` |
| `quantile_p95` | `100,000` | 3,439,680.67 / 1,478,486.00 / 38,481,097.33 / 38,481,097.33 | 7,311,666.67 / 6,756,375.00 / 21,817,500.00 / 21,817,500.00 | norm err `0.000e0 -> 9.223e-4` | `1 / 800,000 B` -> `22 / 78,495 B` |
| `quantile_p95` | `1,000,000` | 51,557,027.67 / 23,494,889.00 / 100,771,639.00 / 100,771,639.00 | 81,535,569.67 / 69,060,208.33 / 226,377,250.00 / 226,377,250.00 | norm err `0.000e0 -> 7.224e-4` | `1 / 8,000,000 B` -> `22 / 44,415 B` (**`-99.44%` / `180.12x`**) |
| `explain` | `1,000` | 0.60 / 0.58 / 0.65 / 0.65 (no-op) | 35,781.04 / 12,007.60 / 59,142.96 / 59,142.96 | deterministic `(step, detail)` | `0 / 0 B` -> `210 / 45,862 B` |

### `EXPLAIN` Row-Count Independence (`O(AST)`, uncached parse + bind)

| Table rows | `med_ns` | `min_ns` | `p95_ns` | `max_ns` | Allocs / B |
|---:|---:|---:|---:|---:|---:|
| `1,000` | 33,923.56 | 23,530.31 | 40,941.17 | 40,941.17 | `210 / 45,862 B` |
| `1,000,000` | 23,173.60 | 16,948.35 | 32,596.98 | 32,596.98 | `210 / 45,862 B` |

Identical allocation count and bytes across a `1,000x` table-size increase confirm zero row scans during `EXPLAIN`.

## Peak RSS, Memory Footprint & Hardware Counters (`/usr/bin/time -l`)

Full AB/BA matrix (median of 3 subprocesses per mode, `swaps = 0` on all runs):

| Metric | BEFORE `med` (runs) | AFTER `med` (runs) | Delta |
|---|---:|---:|---:|
| `max_rss_bytes` | `56,999,936 B` / `54.36 MiB` (`56,262,656` / `56,999,936` / `58,572,800`) | `50,872,320 B` / `48.52 MiB` (`48,971,776` / `50,872,320` / `52,494,336`) | **`-10.75%`** |
| `peak_footprint_bytes` | `56,115,656 B` / `53.52 MiB` (`55,394,760` / `56,115,656` / `57,688,496`) | `48,677,320 B` / `46.42 MiB` (`46,776,776` / `48,677,320` / `50,708,912`) | **`-13.26%`** |

Isolated `1,000,000`-row subprocesses (`reps = 5`, `swaps = 0` on all runs):

| Workload (`n = 1,000,000`) | Mode | `max_rss_bytes` (MiB) | `peak_footprint_bytes` (MiB) | `instructions_retired` | `cycles_elapsed` | `involuntary_ctx_sw` |
|---|---|---:|---:|---:|---:|---:|
| `stats_1e16` | BEFORE | `42,369,024` (`40.41`) | `41,451,928` (`39.53`) | `551,975,161` | `314,483,234` | `326` |
| `stats_1e16` | AFTER | `43,876,352` (`41.84`, **`+3.56%`**) | `41,681,304` (`39.75`, **`+0.55%`**) | `617,864,806` (**`+11.94%`**) | `333,444,808` (**`+6.03%`**) | `583` |
| `quantile_p95` | BEFORE | `50,331,648` (`48.00`) | `49,529,288` (`47.23`) | `3,549,467,375` | `992,188,350` | `1,757` |
| `quantile_p95` | AFTER | `43,794,432` (`41.77`, **`-12.99%`**) | `41,697,688` (`39.77`, **`-15.81%`**) | `7,093,973,553` (**`+99.86%`**) | `3,507,613,978` (**`+253.52%`**) | `4,164` |
| `explain` | BEFORE (no-op) | `42,369,024` (`40.41`) | `41,451,928` (`39.53`) | `73,709,733` | `41,660,744` | `183` |
| `explain` | AFTER | `44,646,400` (`42.58`) | `42,385,816` (`40.42`) | `1,807,221,646` | `458,544,175` | `569` |

### Honest Trade-Off Summary

- **`stats_1e16`**: eliminates `1e16` catastrophic cancellation by **8–15 orders of magnitude** (`var_pop` `4.323e-6 -> 5.116e-14`, `skew` `1.432e-5 -> 5.188e-20` at `1M`), allocates a constant `37 / 1,387 B` independent of `n` (zero `joined` Vec, zero gather copy), and costs `+11.94%` instructions / `+6.03%` cycles / `+0.55%` footprint vs raw unshifted Welford.
- **`quantile_p95`**: cuts heap allocation at `1M` rows by **`-99.44%` (`8,000,000 B -> 44,415 B`, `180.12x`)**, peak RSS by **`-12.99%` (`-6.23 MiB`)**, and peak footprint by **`-15.81%` (`-7.47 MiB`)** with normalized error `<= 9.223e-4` (`0.072%` at `1M`) and exact `0.0`/`1.0` endpoints. Trade-off: `TDigest(c=100)` compaction uses `+99.86%` instructions / `+253.52%` cycles vs `to_vec()+sort_unstable_by` on in-RAM uniform `1M` floats because it prioritizes bounded `O(1)` streaming memory over single-shot sort throughput. Quiet-host rerun recommended before locking strict wall-clock thresholds.
- **`EXPLAIN`**: `O(AST)` (`210 / 45,862 B` identical at `1k` and `1M` rows), deterministic, zero row scans, fail-closed on unsupported syntax.

## Binary Size (`size -m`)

`sql_addons_bench` (`--release`, `RUSTFLAGS="-C target-cpu=native"`, includes `CountingAlloc`, `rulite-sql`, `rulite-stats`, `rulite-zonemap`, `sqlparser`, and both benchmark modes):

| Artifact | File size | `__TEXT` segment | `__TEXT.__text` | `__TEXT.__const` |
|---|---:|---:|---:|---:|
| `sql_addons_bench` | `5,183,984 B` | `4,112,384 B` | `3,403,268 B` | `143,744 B` |

## Verification

- `cargo fmt -p rulite-sql -- --check`: **PASS**
- `cargo clippy -p rulite-sql --all-targets -- -D warnings`: **PASS** (0 warnings)
- `cargo test -p rulite-sql --release`: **41 passed, 0 failed, 0 ignored** (`lib` `6/6`, `addons_stats_quantile_explain` `5/5`, `approx_sql` `1/1`, `non_tpc_analytical` `2/2`, `quality` `5/5`, `slt_runner` `4/4`, `sql_adversarial` `11/11`, `sql_render_parity` `2/2`, `sqlite_parity` `5/5`, doc-tests `0`)
- `RUSTFLAGS="-C target-cpu=native" cargo build -p rulite-sql --example sql_addons_bench --release`: **PASS**
- `python3 ./xtask check-dag`: **PASS** (`checked 18 crates and 71 dependencies, rejected three invalid edges`)
- `python3 scripts/check --guards-only`: **PASS** (`boundaries, hygiene, claim-links, vitals-lock`)

## Re-run Commands

```bash
export RUSTFLAGS="-C target-cpu=native"

cargo fmt -p rulite-sql -- --check
cargo clippy -p rulite-sql --all-targets -- -D warnings
cargo test -p rulite-sql --release
cargo build -p rulite-sql --example sql_addons_bench --release
python3 ./xtask check-dag
python3 scripts/check --guards-only
```
