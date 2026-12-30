# Wave 2 Mutation Testing Report (`alien-pit v2.0.0` + Rust PITest Harness) — 2026-12-30

Issue: `#490` | Base commit: `3e0ae84` | Branch: `test/w2-alien-pit-digest-zonemap`

> **Honesty boundary:** `AIKitLLC/alien-pit v2.0.0` (`5286469`, pure Alien) mutates **`.aln` (Alien Lisp)** source — it does **not** mutate `.rs` source.
> 1. **`tests/alien_pit/stats_spec.aln`** is mutated directly by the real `alien-pit v2.0.0` binary (built in isolation; upstream `alien-pit` repo untouched).
> 2. **Rust leaf-crate mutation runs** (`rulite-digest`, `rulite-zonemap`) are executed by the separate Python stdlib harness [`scripts/alien_pit_rs.py`](../scripts/alien_pit_rs.py), modeled on `alien-pit v2.0.0`'s fail-closed contract and Report v3 schema.

## 1. Harness Caveat Fixes (`scripts/alien_pit_rs.py`, from Wave 1 review `#201`)

1. **Fail-closed baseline restore (`_restore_baseline`):** `finally:` now catches `(OSError, RuntimeError)`, checks `build_quiet`'s exit code and timeout flag, logs `warning:` without masking an earlier fatal error or active exception, and logs `error:` + returns exit code `1` if the mutant loop completed normally and baseline restoration failed.
2. **No host absolute paths in `baseline.path` (`_format_baseline_path`):** stores a repo-relative POSIX path when `--baseline` lies under `--repo-root`, or the basename otherwise. Verified across all 3 Wave 2 AFTER reports (`tests/alien_pit/reports/{bloom,zonemap,tdigest}_rs_before_v3.json`).
3. **Self-test coverage:** `python3 scripts/alien_pit_rs.py --self-test` verifies both helpers (`OSError`, `RuntimeError`, `rc=101`, `timeout=True`, clean `None`, inside-repo relative path, outside-repo basename) alongside the 15 mutator families, `#[cfg(test)]` / generic / comment skips, staging isolation, corrupt baseline rejection, and stale `"fresh": true` rejection.

Fail-closed CLI probes:
- Missing target (`crates/digest/src/missing_nope.rs --scan-only`): `rc=1`
- Repo escape (`../escape.rs --scan-only`): `rc=1`
- Quality gate fail (`crates/zonemap/src/zonemap.rs --lines 760 --kinds boundary --min-score 5000`, hitting equivalent `#557`): `rc=2`

## 2. Environment & Host Contention Disclosure

- Platform: macOS ARM64 (`aarch64-apple-darwin`)
- Disk free on `/`: `23–29 GiB` during Wave 2 runs (`> 10 GiB` guard enforced before every target)
- `CARGO_TARGET_DIR`: shared `rul-sqlite-rul-align/target` (never `cargo clean`ed)
- **Host contention (`uptime` load averages):**
  - `stats_spec.aln` BEFORE: `170.21 157.17 87.45`
  - `stats_spec.aln` AFTER: `105.10 141.38 86.70`
  - `crc32c.rs` BEFORE: `143.16 143.70 93.27`
  - `sha256.rs` BEFORE: `302.81 250.42 156.16`
  - `bloom.rs` BEFORE: `217.86 236.13 158.72` (finished at `99.66 171.55 158.07`)
  - `bloom.rs` AFTER: `155.59 129.12 122.13`
  - `zonemap.rs` BEFORE: `88.91 113.97 117.38`
  - `tdigest.rs` BEFORE: `79.18 103.67 112.93` (finished at `68.87 88.07 105.04`)
  - `zonemap.rs` AFTER: `54.66 79.04 100.08`
  - `tdigest.rs` AFTER: `34.11 60.98 89.32` (finished at `38.64 57.05 85.76`)
- Wall times reflect shared-host load contention; an initial `zonemap.rs` attempt with `--timeout 15` while `#486`–`#489` contended for the shared `CARGO_TARGET_DIR` lock was canceled and rerun cleanly after `#486`–`#489` released the lock using `--max 40 --timeout 45 --build-timeout 180` (`0` timeouts across all final reports except `crc32c.rs`'s 2 genuine infinite-loop mutants `#46` and `#48`).

## 3. Real `alien-pit v2.0.0` Pure-Alien Leaf Spec (`tests/alien_pit/stats_spec.aln`)

Passes `alien --check-only --caps none --strict-types --file tests/alien_pit/stats_spec.aln` with **0 imports**.
Mirrors Sterbenz-shift `shift_origin` (`(1 ± 2^-8)*x0` using exact binary fractions `0.99609375` and `1.00390625`), `NaN` rejection (fail-closed `ok = nil` / `NaN`), `-0.0` unshifted preservation, `1e16` offset exactness, and online Welford `M2` update with band activation and unshifted fallback.

| Spec Module | Phase | Total | Killed | Timeout | Survived | Unviable | `score_bps` | Wall (ms) | Exit | Artifact |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `stats_spec.aln` | BEFORE | 84 | 82 | 0 | 2 | 0 | `9761` (`97.61%`) | 51,363 | `0` (vs `0`) | — |
| `stats_spec.aln` | **AFTER** | 84 | **84** | 0 | **0** | 0 | **`10000` (`100.00%`)** | 73,199 | `0` (vs `10000`, `max-survivors=0`) | [`reports/stats_spec_v3.json`](../tests/alien_pit/reports/stats_spec_v3.json) (`5,125 B`) |

- **2 real non-equivalent survivors killed:**
  - `#69` `st-welford-mean` L103 (`(welford-shifted st) -> t`): added unshifted singleton `10.0` mean check (`10.0 + 10.0 = 20.0 != 10.0`).
  - `#81` `st-welford-var-sample` L113 (`fx< -> fx<=`, rejecting `count == 2`): added `count == 2` sample variance check (`8.0 / 1.0 = 8.0`).
- **Schema check:** `stats_spec_v3.json` passes strict `report-v3.schema.json` validation (`tool_version=2.0.0`, `0` host-path leaks).

## 4. Rust PITest Harness (`scripts/alien_pit_rs.py`, `--kinds all --seed 490`)

Every Rust Report v3 JSON below passes strict `report-v3.schema.json` validation, has verified `attestation.sha256` (`sha_ok=True`), has identical `by_kind` sample distributions between BEFORE and AFTER pairs, and contains `0` `/Users/` or `/private/tmp/` paths.

### Summary Table

| Target | Phase | Sample | Total | Killed | Timeout | Survived | Unviable | `score_bps` | Delta | Wall (real / harness) | Max Child RSS | Python Peak Footprint | Exit | Artifact |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `crates/digest/src/crc32c.rs` | BEFORE | `73/73` | 73 | 59 | 2 | 4 | 8 (`10.95%`) | `9384` (`93.84%`) | — | `283.78 s` (`283,157 ms`) | `155,107,328 B` (`147.9 MiB`) | `19,612,128 B` (`18.7 MiB`) | `0` | [`reports/crc32c_rs_before_v3.json`](../tests/alien_pit/reports/crc32c_rs_before_v3.json) (`6,386 B`) |
| `crates/digest/src/sha256.rs` | BEFORE | `23/23` | 23 | 19 | 0 | 3 | 1 (`4.34%`) | `8636` (`86.36%`) | — | `72.50 s` (`72,029 ms`) | `143,851,520 B` (`137.2 MiB`) | `19,759,608 B` (`18.8 MiB`) | `0` | [`reports/sha256_rs_before_v3.json`](../tests/alien_pit/reports/sha256_rs_before_v3.json) (`5,331 B`) |
| `crates/digest/src/bloom.rs` | BEFORE | `100/249` | 100 | 81 | 0 | 19 | 0 (`0.00%`) | `8100` (`81.00%`) | — | `397.14 s` (`395,386 ms`) | `142,983,168 B` (`136.4 MiB`) | `20,103,672 B` (`19.2 MiB`) | `0` | [`reports/bloom_rs_before_v3.json`](../tests/alien_pit/reports/bloom_rs_before_v3.json) (`17,799 B`) |
| `crates/digest/src/bloom.rs` | **AFTER** | `100/249` | 100 | **96** | 0 | **4** | 0 (`0.00%`) | **`9600` (`96.00%`)** | **`+1500 bps` (`-15` surv)** | `159.03 s` (`158,612 ms`) | `158,433,280 B` (`151.1 MiB`) | `20,316,640 B` (`19.4 MiB`) | `0` (vs `9500`) | [`reports/bloom_rs_after_v3.json`](../tests/alien_pit/reports/bloom_rs_after_v3.json) (`8,816 B`) |
| `crates/zonemap/src/zonemap.rs` | BEFORE | `40/569` | 40 | 35 | 0 | 5 | 0 (`0.00%`) | `8750` (`87.50%`) | — | `122.97 s` (`122,137 ms`) | `153,075,712 B` (`146.0 MiB`) | `20,546,016 B` (`19.6 MiB`) | `0` | [`reports/zonemap_rs_before_v3.json`](../tests/alien_pit/reports/zonemap_rs_before_v3.json) (`9,755 B`) |
| `crates/zonemap/src/zonemap.rs` | **AFTER** | `40/569` | 40 | **39** | 0 | **1** | 0 (`0.00%`) | **`9750` (`97.50%`)** | **`+1000 bps` (`-4` surv)** | `75.05 s` (`74,792 ms`) | `169,967,616 B` (`162.1 MiB`) | `20,922,896 B` (`20.0 MiB`) | `0` (vs `9500`) | [`reports/zonemap_rs_after_v3.json`](../tests/alien_pit/reports/zonemap_rs_after_v3.json) (`7,383 B`) |
| `crates/zonemap/src/tdigest.rs` | BEFORE | `40/631` | 40 | 22 | 0 | 18 | 0 (`0.00%`) | `5500` (`55.00%`) | — | `146.86 s` (`146,459 ms`) | `161,595,392 B` (`154.1 MiB`) | `21,070,328 B` (`20.1 MiB`) | `0` | [`reports/tdigest_rs_before_v3.json`](../tests/alien_pit/reports/tdigest_rs_before_v3.json) (`19,010 B`) |
| `crates/zonemap/src/tdigest.rs` | **AFTER** | `40/631` | 40 | **26** | 0 | **14** | 0 (`0.00%`) | **`6500` (`65.00%`)** | **`+1000 bps` (`-4` surv)** | `57.93 s` (`57,599 ms`) | `159,907,840 B` (`152.5 MiB`) | `21,643,792 B` (`20.6 MiB`) | `0` (vs `6500`) | [`reports/tdigest_rs_after_v3.json`](../tests/alien_pit/reports/tdigest_rs_after_v3.json) (`16,718 B`) |

- Baseline ratchet verification (`--max-drop-bps 0`):
  - `bloom_rs_after_v3.json`: `baseline.path = "tests/alien_pit/reports/bloom_rs_before_v3.json"`, `delta_bps = +1500`, `delta_survived = -15`, `passed = true`.
  - `zonemap_rs_after_v3.json`: `baseline.path = "tests/alien_pit/reports/zonemap_rs_before_v3.json"`, `delta_bps = +1000`, `delta_survived = -4`, `passed = true`.
  - `tdigest_rs_after_v3.json`: `baseline.path = "tests/alien_pit/reports/tdigest_rs_before_v3.json"`, `delta_bps = +1000`, `delta_survived = -4`, `passed = true`.
- Total real non-equivalent survivors killed across Wave 2: **`2` (`stats_spec.aln`) + `15` (`bloom.rs`) + `4` (`zonemap.rs`) + `4` (`tdigest.rs`) = `25` killed**, **`100.00%` effective kill rate** on every non-equivalent mutant in every sampled suite.

### `rulite-digest` Survivor Analysis

- **`crc32c.rs` (`4` survivors — all mathematically equivalent):**
  - `#40` (`>= 256 -> >` L138): at `len == 256`, the 4-way stripe path and slice-by-8 fallback compute identical CRC32C.
  - `#43` (`data.len() / 4 -> / 5` L139): `stripe_bytes = 1 << floor(log2(len / 5))` remains a multiple of 8 and `<= len / 4`, computing identical GF(2)-folded CRC32C with smaller stripes.
  - `#45` (`.min(31) -> .min(32)` L139): only differs when `len >= 16 GiB`.
  - `#57` (`tz == 6 -> false` L164): byte-sliced `crc32c_shift_64` and `gf2_mat_vec(&CRC32C_SHIFT_POW2[6], ...)` evaluate the same linear operator.
  - (`#46` and `#48` timed out at `15s` as genuine infinite-loop mutations inside `while data.len() >= 256`.)
- **`sha256.rs` (`3` survivors — all mathematically equivalent):**
  - `#1` (`buf: [0u8; 64] -> [1u8; 64]` L39): every byte of `buf` read by `compress_block` is strictly overwritten in `update`/`finalize`.
  - `#5` (`self.buf_len > 0 -> true` L93) and `#7` (`> -> >=` L93): when `buf_len == 0`, copying into `buf` and compressing produces identical state to the direct full-block loop.
- **`bloom.rs` (`19` BEFORE -> `4` AFTER; `15` killed by [`crates/digest/tests/alien_pit_survivors.rs`](../crates/digest/tests/alien_pit_survivors.rs)):**
  - **15 real survivors killed:**
    - `splitmix64`: `#2`, `#5`, `#9`, `#10` (existing unit test checked `hash_bytes == splitmix64(fnv1a_64)` tautologically with no canonical golden vectors).
    - `sbbf_hash_bytes`: `#42`, `#49`, `#54`, `#55`, `#59`, `#60`, `#65`, `#67`, `#86`, `#87`, `#109` (independent golden vectors across lengths `0`, `1`, `2`, `3`, `4`, `7`, `8`, `16`, `17`, `32`, `33`, `64`).
  - **4 mathematically equivalent survivors remaining:**
    - `#75` (`&head[..8] -> &head[..9]` L99), `#92` (`&c[8..16] -> &c[8..17]` L112), `#102` (`&tail[..8] -> &tail[..9]` L120): `read_u64_le` reads only `bytes[0..8]`, and the backing slices all have length `>= 16`.
    - `#204` (`may_contain_hash` L251 `return false -> true`): unreachable defensive branch because `for_items`/`from_raw` guarantee `1 <= blocks.len() <= MAX_SBBF_BLOCKS` power of two, and `((hash >> 32) * n) >> 32 < n`.

### `rulite-zonemap` Survivor Analysis

All `8` real non-equivalent survivors killed by [`crates/zonemap/tests/alien_pit_survivors.rs`](../crates/zonemap/tests/alien_pit_survivors.rs) (`4/4` tests, `0.00s`):

- **`zonemap.rs` (`5` BEFORE -> `1` AFTER; `4` killed):**
  - `#447` (`merge` L588 `nan_count.saturating_add -> saturating_sub`): merge two NaN-containing blocks and assert `nan_count == 3`.
  - `#470` (`has_neg_zero` L639 `& -> |`): assert `!has_neg_zero()` on `[0.0, 1.0, -1.0]` and `empty()`.
  - `#475` (`has_pos_inf` L645 `!= 0 -> != 1`): assert `!has_pos_inf()` on `[0.0, 1.0, -inf]` and `empty()`.
  - `#529` (`skips_le` L738 `return true -> false`): assert `empty()` and all-NULL blocks skip `v <= +inf` and `v <= NaN`.
  - **1 mathematically equivalent survivor remaining:** `#557` (`skips_eq` L760 `target > 0.0 -> >= 0.0` inside non-NaN non-finite branch where `target` is strictly `±inf`).
- **`tdigest.rs` (`18` BEFORE -> `14` AFTER; `4` killed):**
  - `#60` (`interval_fraction` L124 `* 0.5 -> / 0.5`): overflow-safe span `[-0.75 * f64::MAX, +0.75 * f64::MAX]`; interior strict monotonicity across `-0.50, -0.25, 0.0, 0.25, 0.50 * f64::MAX` catches endpoint clamping under mutated `x / 0.5` (initial `-0.25, 0.0, +0.25` check missed the mutation because `-0.25` and `+0.25` clamped to `0.0` and `1.0`).
  - `#78` (`log_series` L133 `term / i -> term * i`): merging `0..55` and `55..110` at `c = 10` (`r = 11.0`, single `compress_into` pass) pinned against all 8 independent reference centroids (`centroid[3]` shifts from `(38.0, -45.0)` to `(38.5, -46.0)` when mutated).
  - `#302` (`td_mass` L382 `prev_mass = if approx { mass } else { after } -> after`): exact midpoint query `cdf(58.25) == 0.5340909090909091` (vs `0.6363636363636364` when mutated).
  - `#447` (`add_slice` L640 `total >= MAX_TOTAL_COUNT -> true`): `add_slice` was previously untested in `parity_120k.rs`.
  - **14 mathematically equivalent / unreachable survivors remaining:**
    - `#214`, `#216`, `#245` (`fit_to_cap` fallback): unreachable under K2 envelope (`<= O(c/2) << cap = 16 + 8*c` for all positive weight distributions with `total <= MAX_TOTAL_COUNT`).
    - `#234` (`compress_into` L317 `else { 0.0 } -> 1.0`): unreachable because reaching L317 requires `!all_exact` or `aux.len() > cap`, which implies `total > cap > c`, hence `r = total / c > 8 > 1.0`.
    - `#253` (`td_at_rank` L342 `weight < 0.0 -> < 1.0`): reachable weights are integers `>= 1.0` (exact) or `<= -2.0` (approx), never in `[0.0, 1.0)`.
    - `#269` (`td_at_rank` L350 `rank < first -> <=`): at `rank == first`, `interpolate(prev, x, 1.0) == x`.
    - `#342` (`from_f64` L452 `x < 0.0 -> <=`) and `#426` (`add` L615 `x < 0.0 -> <=`): guarded by `(x - x) != 0.0` and `!NaN`, so `x` is strictly `±inf`.
    - `#382` (`append_finite_unchecked` L561 `x < self.min -> <=`) and `#529` (`merge_from` L731 `other.max > self.max -> >=`): overwriting with an equal canonicalized value is a no-op.
    - `#475` (`add_slice` L652 `total += 1 -> += 2`), `#484`, `#485` (`merge` L670 `total > MAX_TOTAL_COUNT`): private fields and `MAX_TOTAL_COUNT = 2^53 - 1` make overflow unreachable in bounded memory/time.
    - `#572` (`quantile` L780 `r == last -> false`): skipping the `q == 1.0` fast path falls through to `td_at_rank(..., last, last, min, max)`, which still returns `self.max`.

## 5. Verification Checklist

- `python3 scripts/alien_pit_rs.py --self-test`: `PASS` (15 families + caveat regressions)
- `alien --check-only --caps none --strict-types --file tests/alien_pit/stats_spec.aln`: `PASS`
- `cargo test --offline --locked -p rulite-digest --test alien_pit_survivors`: `2/2 PASS` (`0.00s`)
- `cargo test --offline --locked -p rulite-zonemap --test alien_pit_survivors`: `4/4 PASS` (`0.00s`)
- `cargo fmt -- --check crates/digest/tests/alien_pit_survivors.rs crates/zonemap/tests/alien_pit_survivors.rs`: `PASS`
- `cargo clippy --offline --locked -p rulite-digest --all-targets -- -D warnings`: `PASS` (`0` warnings)
- `cargo clippy --offline --locked -p rulite-zonemap --all-targets -- -D warnings`: `PASS` (`0` warnings)
- Strict `report-v3.schema.json` validation: `9/9 PASS` (`stats_spec_v3.json` + 8 Rust reports)
- SHA-256 attestation verification: `8/8 PASS`
- `python3 scripts/check --guards-only`: `PASS` (`boundaries, hygiene, claim-links, vitals-lock`)
- Leak scan (`/Users/`, `/private/tmp/`): `0` leaks across reports, specs, tests, and docs
- Strictly owned files only (`crates/*/src/**`, `Cargo.toml`, `Cargo.lock`, `xtask`, `scripts/check` untouched).
