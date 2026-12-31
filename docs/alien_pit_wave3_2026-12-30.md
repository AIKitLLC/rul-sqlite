# Wave 3 Hygiene & Mutation Testing Report (`alien-pit v2.0.0` + Rust PITest Harness) — 2026-12-30

Issue: `#501` | Ref: `https://github.com/AIKitLLC/lumilink-be/issues/8033` | Base commit: `094415b` | Branch: `test/w3-hygiene-and-alien-pit`

> **Honesty boundary:** `AIKitLLC/alien-pit v2.0.0` (pure Alien) mutates **`.aln` (Alien Lisp)** source — it does **not** mutate `.rs` source.
> 1. **`tests/alien_pit/sexp_spec.aln`** is mutated directly by the real `alien-pit v2.0.0` binary (built in isolated scratch; upstream `alien-pit` repo untouched, clean `git status`).
> 2. **Rust leaf-crate mutation runs** (`rulite-stats`, `rulite-sexp`) are executed by the separate Python stdlib harness [`scripts/alien_pit_rs.py`](../scripts/alien_pit_rs.py), modeled on `alien-pit v2.0.0`'s fail-closed contract and Report v3 schema.

## 1. Wave 0 Hygiene & Lock Sync Fixes

- [`scripts/publish_crates.py`](../scripts/publish_crates.py): added `"rulite-sexp"` and `"rulite-stats"` to `READY_WAVES` Wave 0 (leaf, no internal deps). Verified `publish_crates.validate_wave_order()` returns `OK`.
- [`docs/vitals_lock.json`](vitals_lock.json): added `"sexp": []` and `"stats": []` to `zero_ext_dep_crates`. Verified `python3 scripts/check --guards-only` returns `PASS`.
- [`bindings/python/Cargo.lock`](../bindings/python/Cargo.lock): synced `rul` pin `e63c76b5 -> 679fc624e4b487a5e24461e8b01bf0b4336a0923` and offline-synced drifted packages to match root `Cargo.lock` (`rulite-digest`, `rulite-zonemap`, `lz4_flex 0.14.2`, `zstd 0.14.6`, `zstd-safe 8.5.0`, `zstd-sys 2.2.1+zstd.1.6.0`). Verified `cargo metadata --manifest-path bindings/python/Cargo.toml --locked --offline --format-version=1` exits `0`.
- [`docs/alien_pit_wave2_2026-12-30.md`](alien_pit_wave2_2026-12-30.md): fixed line 13 typo (`before_v3.json` -> `after_v3.json`).

## 2. Environment & Host Contention Disclosure

- Platform: macOS ARM64 (`aarch64-apple-darwin`)
- Disk free on `/`: `27 GiB` (Phase 1) / `24 GiB` (Phase 2, `> 10 GiB` guard satisfied)
- `CARGO_TARGET_DIR`: shared `rul-sqlite-rul-align/target` (never `cargo clean`ed)
- **Host contention (`uptime` load averages):**
  - `sexp_spec.aln` BEFORE: `90.41 62.14 63.09`
  - `sexp_spec.aln` AFTER: `122.36 92.10 76.14`
  - `moments.rs` BEFORE: `37.75 50.84 75.24` (finished at `58.12 54.58 74.75`)
  - `sexp/lib.rs` BEFORE: `58.12 54.58 74.75` (finished at `34.73 47.15 68.50`)
  - `moments.rs` AFTER: finished at `112.19 70.87 75.18`
  - `sexp/lib.rs` AFTER: finished at `41.87 53.43 64.18`

## 3. Real `alien-pit v2.0.0` Pure-Alien Leaf Spec (`tests/alien_pit/sexp_spec.aln`)

Passes `alien --check-only --caps none --strict-types --file tests/alien_pit/sexp_spec.aln` with **0 imports**.
Mirrors `rulite-sexp` (`crates/sexp/src/lib.rs`): `MAX_SEXP_DEPTH = 256` clamping via balanced skip, `;` comment skip, `"..."` string and `|...|` escaped-symbol skipping with backslash/newline line tracking, `#(...)` vector skip, reader quotes (`'`, `` ` ``, `,`, `,@`), dangling quote discard before `)`, and graceful unmatched `)` / unclosed `(` EOF handling.

| Spec Module | Phase | Total | Killed | Timeout | Survived | Unviable | `score_bps` | Wall (ms) | Exit | Artifact |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `sexp_spec.aln` | BEFORE | 126 | 103 | 17 | 6 | 0 | `9523` (`95.23%`) | 244,870 | `0` | — |
| `sexp_spec.aln` | **AFTER** | 126 | **109** | 17 | **0** | 0 | **`10000` (`100.00%`)** | 415,998 | `0` (vs `10000`, `max-survivors=0`) | [`reports/sexp_spec_v3.json`](../tests/alien_pit/reports/sexp_spec_v3.json) (`4,813 B`) |

- **6 real survivors killed** (`#71`, `#75`, `#76`, `#88`, `#90`, `#105`):
  - `#71` (`sx-scan-loop` L157 `fx< -> fx<=`): added trailing `#` EOF check (`forms=1, vectors=0`).
  - `#75`, `#76` (`sx-scan-loop` L162 top-level `#(...)` form count): added top-level `#(1 2) x` (`forms=2, vectors=1`).
  - `#88`, `#90` (`sx-scan-loop` L179 `fx> depth 0 -> t / fx>=`): added `)(` check (`balanced=nil, forms=1`).
  - `#105` (`sx-scan-loop` L202 `,@` skip branch): added `,@(a)` check (`forms=1, quotes=1`).
- **Attestation / schema:** `tool_version=2.0.0`, `sha256=072bd7efcd8bf391106fc501a9b1b1d8c36719ca8badb82eb5f2302989c92b94`, stdlib v3 required-field + `additionalProperties` check PASS, `0` host-path leaks.

## 4. Rust PITest Harness (`scripts/alien_pit_rs.py`, `--kinds all --seed 501 --max 35 --timeout 45 --build-timeout 180`)

All 4 Rust Report v3 JSONs pass v3 required-field + `additionalProperties` validation, verified canonical SHA-256 attestation (`4/4 sha_match=True`), exact `by_kind` parity between BEFORE/AFTER pairs, and `0` `/Users/` or `/private/tmp/` leaks.

| Target | Phase | Sample | Total | Killed | Timeout | Survived | Unviable | `score_bps` | Delta | Wall (ms) | Peak Child RSS | Exit | Artifact |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `crates/stats/src/moments.rs` | BEFORE | `35/376` | 35 | 25 | 0 | 10 | 0 | `7142` (`71.42%`) | — | 68,838 | `142,655,488 B` | `0` | [`reports/stats_rs_before_v3.json`](../tests/alien_pit/reports/stats_rs_before_v3.json) (`13,109 B`) |
| `crates/stats/src/moments.rs` | **AFTER** | `35/376` | 35 | **33** | 0 | **2** | 0 | **`9428` (`94.28%`)** | **`+2286 bps` (`-8` surv)** | 57,154 | `145,195,008 B` | `0` (vs `9000`) | [`reports/stats_rs_after_v3.json`](../tests/alien_pit/reports/stats_rs_after_v3.json) (`8,376 B`) |
| `crates/sexp/src/lib.rs` | BEFORE | `35/268` | 35 | 18 | 2 | 7 | 8 | `7407` (`74.07%`) | — | 144,665 | `2,169,274,368 B` | `0` | [`reports/sexp_rs_before_v3.json`](../tests/alien_pit/reports/sexp_rs_before_v3.json) (`10,048 B`) |
| `crates/sexp/src/lib.rs` | **AFTER** | `35/268` | 35 | **23** | 2 | **2** | 8 | **`9259` (`92.59%`)** | **`+1852 bps` (`-5` surv)** | 124,091 | `1,879,113,728 B` | `0` (vs `9000`) | [`reports/sexp_rs_after_v3.json`](../tests/alien_pit/reports/sexp_rs_after_v3.json) (`7,099 B`) |

- Baseline ratchets (`--max-drop-bps 0`):
  - `stats_rs_after_v3.json`: `baseline.path = "tests/alien_pit/reports/stats_rs_before_v3.json"`, `delta_bps = +2286`, `delta_survived = -8`, `passed = true`.
  - `sexp_rs_after_v3.json`: `baseline.path = "tests/alien_pit/reports/sexp_rs_before_v3.json"`, `delta_bps = +1852`, `delta_survived = -5`, `passed = true`.
- Total real survivors killed across Wave 3: **`6` (`sexp_spec.aln`) + `8` (`moments.rs`) + `5` (`sexp/lib.rs`) = `19` killed**.

### `rulite-stats` Survivor Analysis ([`crates/stats/tests/alien_pit_survivors.rs`](../crates/stats/tests/alien_pit_survivors.rs))

- **8 real survivors killed:**
  - `#6` (`sterbenz_bounds` L57 `0.0 -> 1.0`): unit cluster `[1.0, 1.0 + 1/512, 1.0 - 1/512]` asserts `shift_origin == 1.0`.
  - `#190`, `#191` (`is_empty` L349), `#202` (`validate` L358), `#236`, `#237` (`validate_or_empty` L383–384 `&& -> ||`): direct `empty`/`single` checks plus forged `count == 0` accumulators with single non-zero `m2`/`m3`/`m4`/`-0.0`.
  - `#339` (`variance_with_ddof` L644 `count - ddof -> +`) and `#372` (`excess_kurtosis` L703 `- 3.0 -> + 3.0`): **closed-form assertions** (`[1, 3]` `sample_variance == 2.0`; `[-1, 1, -1, 1]` `excess_kurtosis == -2.0`; `[0, 0, 0, 4]` `g2 == -2/3`), fixing tautological `mx == my` comparisons in `parity_100k.rs`.
- **2 remaining survivors:**
  - `#124` (`checked_moments` L203 `count == 0 -> false`): unreachable private helper guard (all callers ensure `count >= 1`).
  - `#272` (`merge` L589 `self.count >= other.count -> true`): rounding tie-break branch; `small.count=1` vs `big.count=1_000_000_000_000` produced identical f64 bits on both branches. Follow-up: test `count=1` vs `count=1<<52` if needed to separate ULP rounding.

### `rulite-sexp` Survivor Analysis ([`crates/sexp/tests/alien_pit_survivors.rs`](../crates/sexp/tests/alien_pit_survivors.rs))

- **5 real survivors killed:**
  - `#6` (`push_sexp` L127 `max -> min`): multiline `'\n(a\n b)` asserts `end_line == 3`.
  - `#95` (`read_escaped_symbol` L246 `< -> >=`): `|a\|b|` preserves escaped pipe as `"a|b"`.
  - `#101` (`read_escaped_symbol` L250 `saturating_add(1) -> 0`): `|x\<newline>y|\nafter` asserts `"x\ny"` and `after.start_line() == 4`.
  - `#117` (`read_escaped_symbol` L261 `< -> <=`): escaped symbol filled to `MAX_ESCAPED_SYM_BYTES` followed by `\n` must stay length `256`.
  - `#145` (`skip_balanced_parens` L290 `*pos += 1 -> += 2` inside `;` skip): `#(;\n1) after` (odd `;`-to-`\n` span) asserts `after.start_line() == 2`.
- **2 mathematically equivalent survivors remaining:**
  - `#31` (`truncate_utf8_bytes` L178 `s.len() <= max_bytes -> false`): `str::is_char_boundary(end)` is `false` for `end > s.len()`, so the loop walks back to `s.len()` and returns `s`.
  - `#92` (`read_escaped_symbol` L246 `*pos < bytes.len() -> true`): `src[bytes.len()..].chars().next()` returns `None` cleanly on empty slice at EOF.
- (`#231`, `#257` timed out at `45s` as genuine infinite-loop mutations; 8 syntax/type mutants were unviable.)

## 5. Verification Checklist

- `publish_crates.validate_wave_order()`: `OK`
- `cargo metadata --manifest-path bindings/python/Cargo.toml --locked --offline --format-version=1`: `rc=0`
- `alien --check-only --caps none --strict-types --file tests/alien_pit/sexp_spec.aln`: `PASS`
- `python3 scripts/alien_pit_rs.py --self-test`: `PASS`
- `cargo fmt -- --check crates/stats/tests/alien_pit_survivors.rs crates/sexp/tests/alien_pit_survivors.rs`: `PASS`
- `cargo clippy --offline --locked -p rulite-stats -p rulite-sexp --all-targets -- -D warnings`: `PASS` (`0` warnings)
- `cargo test --offline --locked -p rulite-stats -p rulite-sexp`: `PASS` (`rulite-stats`: `3 + 4 + 3 = 10/10`, `rulite-sexp`: `4 + 5 = 9/9`)
- Strict v3 schema checks: `5/5 PASS`; canonical SHA-256 attestations: `4/4 PASS`; `by_kind` parity: `2/2 PASS`
- `python3 ./xtask check-dag`: `PASS` (`18 crates, 69 dependencies, rejected three invalid edges`)
- `python3 scripts/check --guards-only`: `PASS` (`boundaries, hygiene, claim-links, vitals-lock`)
- Upstream `alien-pit` working tree: clean (`0` changes)
- Host-path leak scan (`/Users/`, `/private/tmp/`): `0` leaks across all reports, specs, tests, and docs.
