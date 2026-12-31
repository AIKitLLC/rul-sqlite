# Mutation Testing Report (`alien-pit v2.0.0` + Rust PITest Harness) — 2026-12-29

Issue: `#477` | Base commit: `043d599` | Branch: `test/s3-alien-pit-477`

> **Honesty boundary (important):** `AIKitLLC/alien-pit v2.0.0` (`5286469`, pure Alien) mutates **`.aln` (Alien Lisp)** source — it does **not** mutate `.rs` source. Never describe `alien-pit`'s CLI as mutating Rust directly. This integration cleanly delivers both:
> 1. **Real `alien-pit v2.0.0` `.aln` leaf-spec suite** (`tests/alien_pit/*.aln`, executed by the actual `alien-pit 2.0.0` binary built inside an isolated `/tmp/alien-pit-work` directory without modifying the upstream `alien-pit` repo).
> 2. **Fail-closed Rust leaf-crate PITest harness** (`scripts/alien_pit_rs.py`, separate Python stdlib harness modeled on `alien-pit v2.0.0`'s exit-code contract, 15 mutator families, isolated staging, baseline gate, and Report v3 JSON schema), exercised on `crates/frames` (`rulite-frames`).

## Environment & Host Contention Disclosure

- Platform: macOS ARM64 (`aarch64-apple-darwin`)
- Alien compiler: `$HOME/.cache/alien-src/build/alien` (`alien-pit 2.0.0` binary size `1,079,128 B`, `/tmp/alien-pit-work` = `1.7 MiB` excluding temporary spec compile scratch)
- Rust target dir reused (never `cargo clean`ed): shared `rul-sqlite-rul-align/target`
- Disk free on `/`: `11–14 GiB` throughout
- **Host contention (`uptime` load averages):**
  - During `.aln` spec runs: `196–252` (wall times include heavy CPU preemption across parallel lanes)
  - During Rust PITest BEFORE (`frames_rs_before_v3.json`): `333.85 258.82 200.78`
  - During Rust PITest AFTER (`frames_rs_after_v3.json`): `225.86 257.80 228.67`
  - Post-run verification: `292.46 315.51 283.09`
  - Wall-clock runtimes below reflect this heavy contention; mutation scores (`score_bps`), counts, unviable rates, and memory footprints are deterministic / load-independent.

## 1. Real `alien-pit v2.0.0` Pure-Alien `.aln` Leaf Specs (`tests/alien_pit/`)

Both spec modules pass standalone `alien --check-only --caps none --strict-types --file <spec>` with **0 imports**:

- `tests/alien_pit/zonemap_spec.aln` + `test_zonemap_spec.aln`: IEEE-754 finite test (`x - x == x - x`), `-0.0` detection (`1.0 / x < 0.0`) & normalization, `(+inf, -inf)` NaN/empty sentinel, `zm-observe` NaN poisoning, `zm-merge`, `zm-skips-{gt,ge,lt,le,eq,range}`, `zm-covers-{gt,lt}`.
- `tests/alien_pit/bloom_spec.aln` + `test_bloom_spec.aln`: `RULP3` `SplitBlockBloom` invariants mirroring `crates/store/src/bundle_range.rs` (`SBBF_SALT[0..8]`, exact `u32` wrapping multiply in 61-bit fixnums, `for_items` power-of-2 sizing capped at `1,048,576`, block index selection, 5-bit lane shift & single-bit mask, insert/check/idempotency).

### BEFORE vs AFTER (`alien-pit run --kinds standard --timeout 5 --schema v3`)

| Spec Module | Phase | Total | Killed | Timeout | Survived | Unviable | Equiv / Pruned | `score_bps` | Wall (ms) | Exit | Artifact |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `zonemap_spec.aln` | BEFORE | 70 | 67 | 0 | 3 | 0 | 0 / 0 | `9571` (`95.71%`) | 99,328 | `0` (vs `8000`) | — |
| `zonemap_spec.aln` | **AFTER** | 70 | **70** | 0 | **0** | 0 | 0 / 0 | **`10000` (`100.00%`)** | 105,863 | `0` (vs `9500`) | [`reports/zonemap_spec_v3.json`](../tests/alien_pit/reports/zonemap_spec_v3.json) (`5,907 B`) |
| `bloom_spec.aln` | BEFORE | 51 | 41 | 1 | 9 | 0 | 0 / 0 | `8235` (`82.35%`) | 85,459 | `0` (vs `8000`) | — |
| `bloom_spec.aln` | **AFTER** | 51 | **42** | 1 | **8** | 0 | 0 / 0 | **`8431` (`84.31%`)** | 57,973 | `0` (vs `8000`) | [`reports/bloom_spec_v3.json`](../tests/alien_pit/reports/bloom_spec_v3.json) (`10,174 B`) |

- **Real `.aln` survivors killed (`4` total):**
  - `zonemap_spec.aln` `#24` (`zm-observe` L77 `(f64> cx hi) -> t`): added assertion that observing `-3.0` keeps `max == 7.0`.
  - `zonemap_spec.aln` `#32` (`zm-merge` L84 `(f64< a.min b.min) -> nil`) and `#35` (`zm-merge` L85 `(f64> a.max b.max) -> t`): added reversed-order `zm-merge z-neg z` checks.
  - `bloom_spec.aln` `#47` (`sbbf-word-select-in-bounds?` L103 `fx>= idx 0 -> fx> idx 0`): added `hash_hi = 0` check (`idx == 0`).
- **Remaining `8` `bloom_spec.aln` survivors (all mathematically equivalent, left unsuppressed for transparency):**
  - `#20` (`sbbf-next-pow2-loop` L59 `fx>= -> fx>`): at `p == MAX_SBBF_BLOCKS`, line 60 returns `p` if `x <= p` or next iteration hits `2*p > p`.
  - `#26`, `#27` (`sbbf-next-pow2` L64 `(fx<= x 1) -> nil` / `fx<= -> fx<`): `sbbf-next-pow2-loop 1 x` returns `1` immediately whenever `x <= 1`.
  - `#30`, `#31` (`sbbf-for-items-blocks` L70 `(fx<= expected-items 0) -> nil` / `fx<= -> fx<`): `bits <= 0` yields `min-blocks <= 0`, and `sbbf-next-pow2` clamps `<= 1` to `1`.
  - `#46`, `#49` (`sbbf-word-select-in-bounds?` L103 `and -> or` / `fx< -> fx<=`): `((u32 * num_blocks) >> 32)` mathematically lies in `[0, num_blocks)` for every valid power-of-2 `num_blocks`, and invalid `num_blocks` short-circuits on line 101.
  - `#51` (`sbbf-block-insert-idempotent?` L109 `and -> or`): bitwise OR insertion is unconditionally idempotent and sets the checked bit.
- **Fail-closed CLI exit codes verified on `alien-pit 2.0.0`:**
  - Missing target (`--target missing_nope.aln`): `rc=1`
  - Gate failure (`--lines 103 --kinds boundary --min-score 9900` before killing `#47`): `rc=2`
- **Observation from real `alien-pit v2.0.0`:** on `f64<` / `f64>`, `pit_core.aln` emits `<=` / `>=` (not `f64<=` / `f64>=`), though all 70 `zonemap_spec.aln` mutants still compiled and were killed cleanly (`unviable=0`).

## 2. Fail-Closed Rust Leaf-Crate Harness (`scripts/alien_pit_rs.py`)

`scripts/alien_pit_rs.py` mirrors `alien-pit v2.0.0`'s contract with zero external Python dependencies:

- **Live-repo isolation:** stages a symlinked workspace copy under `tempfile.TemporaryDirectory()` where **only** the single target `.rs` file is physically copied; verifies before/after SHA-256 of the live file is byte-identical.
- **Stale-Cargo-artifact protection (real bug caught during integration):** our fail-closed baseline gate initially caught Cargo reusing a mutated `rulite_frames` binary when `shutil.copy2` preserved an older source `mtime`. Fixed by writing fresh real-clock mtimes (`_write_and_freshen`), asserting Cargo JSON reports `"fresh": false` for the target package on every mutant (`_package_rebuilt`, failing closed with `rc=1` otherwise), and rebuilding the unmodified baseline in `finally:` before cleaning the temp stage.
- **Fail-closed exit codes:** `0` = pass, `1` = error/symlink/escape/corrupt baseline/stale artifact/baseline failure, `2` = gate failure (`score_bps < --min-score`, `survived > --max-survivors`, `unviable_rate_bps > --max-unviable-rate-bps`, `--baseline` regression `> --max-drop-bps`, or `all_unviable == true`).
- **15-family mutators:** `boundary`, `cond_neg`, `arith`, `bitwise`, `bool_const`, `branch`, `eq_neg`, `const_num`, `return_val`, `incr_decr`, `negate_arith`, `arg_swap`, `str_const`, `float_const`, `cond_drop` (skipping comments, attributes, `#[cfg(test)] mod ...`, `use`/`extern`/`const`/`static`, generic `<T>`, and match arm patterns).
- **Schema parity:** all 4 saved JSON reports (`zonemap_spec_v3.json`, `bloom_spec_v3.json`, `frames_rs_before_v3.json`, `frames_rs_after_v3.json`) validate against `alien-pit`'s `docs/schema/report-v3.schema.json` (`additionalProperties: false` on top-level, `by_kind`, and `survived_mutants`). `attestation.tool_version` explicitly identifies `alien_pit_rs/1.0.0 (rust-pitest; not alien-pit .aln CLI)`.

### `crates/frames/src/lib.rs` BEFORE vs AFTER (`--kinds all --max 100 --seed 477`)

`crates/frames/src/lib.rs` yields `427` total mutant sites across `13` active families (`0` binary `+`/`-`/`*`/`/`/`%` ops exist in `lib.rs`, and `0` non-macro string literals).

| Run | Total | Killed | Timeout | Survived | Unviable | `score_bps` | Wall (real) | Max Child RSS | Python Peak Footprint | Exit | Artifact |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| BEFORE | 100 | 88 | 0 | 10 | 2 (`2.00%`) | `8979` (`89.79%`) | `473.98 s` (`468,565 ms` harness) | `154,943,488 B` (`147.8 MiB`) | `21,283,320 B` (`20.3 MiB`) | `0` (vs `0`) | [`reports/frames_rs_before_v3.json`](../tests/alien_pit/reports/frames_rs_before_v3.json) (`12,285 B`) |
| **AFTER** | 100 | **96** | 0 | **2** | 2 (`2.00%`) | **`9795` (`97.95%`)** | `654.54 s` (`647,617 ms` harness) | `153,796,608 B` (`146.7 MiB`) | `21,381,624 B` (`20.4 MiB`) | `0` (vs `9500`, `baseline.passed=true`) | [`reports/frames_rs_after_v3.json`](../tests/alien_pit/reports/frames_rs_after_v3.json) (`7,615 B`) |
| **Delta** | `0` | **`+8`** | `0` | **`-8`** | `0` | **`+816 bps` (`+8.16 pp`)** | `+180.56 s` (load variance) | `-1.1 MiB` | `+0.1 MiB` | PASS | — |

- **8 real wire-canonicalization survivors killed** by new [`crates/frames/tests/alien_pit_survivors.rs`](../crates/frames/tests/alien_pit_survivors.rs) (`crates/frames/src/lib.rs` untouched; 5 tests assert bit-exact `.to_bits()` canonical zeroed unused fields across `SumAll`, `MinMaxAll`, `AvgAll`, `CountDistinct`, `PointLookup`, `TextPoint`, `TextGroupBy`, `ApproxCountDistinct`, `ApproxQuantile`):
  - `#49` `encode_impl` L390 (`SumAll`): `filter_col: 0 -> 1`
  - `#50` `encode_impl` L392 (`SumAll`): `threshold: 0.0 -> 1.0`
  - `#51` `encode_impl` L393 (`SumAll`): `aux: 0.0 -> 1.0`
  - `#54` `encode_impl` L447 (`MinMaxAll`): `threshold: 0.0 -> 1.0`
  - `#70` `encode_impl` L505 (`CountDistinct`): `aux: 0.0 -> 1.0`
  - `#88` `encode_impl` L595 (`TextPoint`): `aux: 0.0 -> 1.0`
  - `#91` `encode_impl` L603 (`ApproxCountDistinct`): `aux: 0.0 -> 1.0`
  - `#92` `encode_impl` L608 (`ApproxQuantile`): `filter_col: 0 -> 1`
- **2 remaining AFTER survivors (both mathematically equivalent):**
  - `#316` `dedup_cols_with_amount` L855: `Vec::with_capacity(hint.saturating_add(1).min(257))` -> `saturating_add(2)` (pure allocation-capacity hint).
  - `#338` `dedup_cols_with_amount` L868: `seen[COL_AMOUNT >> 6]` -> `seen[COL_AMOUNT >> 7]` (identical index `0` because `COL_AMOUNT == 2`).
- **2 unviable mutants (`2.00%`, type/shift checks):** `#337` (`>> -> <<` at L868) and `#397` (`| -> &` at L971).
- **Fail-closed CLI exit codes verified on `scripts/alien_pit_rs.py`:**
  - `--self-test`: `PASS` (`15` families verified, `36` sample sites, `#[cfg(test)]`/generic/comment skips, symlink/escape rejection, staging isolation, corrupt baseline, stale `"fresh": true` rejection)
  - Missing target (`crates/frames/src/nope.rs`): `rc=1`
  - Repo escape (`../escape.rs`): `rc=1`
  - Quality gate fail (`--lines 855 --kinds incr_decr --min-score 5000`, hitting equivalent `#316`): `rc=2`

## Verification Checklist

- Upstream `alien-pit` checkout: `0` modified/untracked files (`5286469`, `v2.0.0`).
- `crates/frames/src/lib.rs`: `0` lines changed.
- `cargo test --offline --locked -p rulite-frames --test alien_pit_survivors`: `5/5 PASS` (`0.00s`).
- `cargo clippy --offline --locked -p rulite-frames --test alien_pit_survivors -- -D warnings`: `PASS` (`0` warnings).
- `cargo fmt -- --check crates/frames/tests/alien_pit_survivors.rs`: `PASS`.
- `python3 scripts/check --guards-only`: verified cleanly before commit.
- Note on unowned crates / CI: no edits to `Cargo.toml`, `Cargo.lock`, `scripts/check`, `crates/{store,columns,digest,zonemap,rul-adapter}`.
