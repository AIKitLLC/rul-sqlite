# `tests/alien_pit/` — Real `alien-pit v2.0.0` Pure-Alien Leaf Spec Suite

This directory holds **pure-Alien (`--caps none --strict-types`, 0 imports)** specification modules exercised directly by **`AIKitLLC/alien-pit v2.0.0`** (`/tmp/alien-pit-work/build/alien-pit`, built from read-only upstream source without modifying it):

- [`zonemap_spec.aln`](zonemap_spec.aln) + [`test_zonemap_spec.aln`](test_zonemap_spec.aln) — mirrors `rul-sqlite` IEEE-754 zone-map invariants (`x - x` finiteness test, `-0.0` detection & normalization, `(+inf, -inf)` NaN/empty sentinel, `zm-observe` NaN poisoning, `zm-merge`, `zm-skips-{gt,ge,lt,le,eq,range}`, `zm-covers-{gt,lt}`).
- [`bloom_spec.aln`](bloom_spec.aln) + [`test_bloom_spec.aln`](test_bloom_spec.aln) — mirrors `rul-sqlite` `RULP3` `SplitBlockBloom` invariants (`crates/store/src/bundle_range.rs`: Apache Parquet `SBBF_SALT[0..8]`, 32-bit wrapping multiply in 61-bit fixnums, `for_items` power-of-two sizing, block-index selection, 5-bit lane shift & single-bit mask, insert/check/idempotency).
- [`stats_spec.aln`](stats_spec.aln) + [`test_stats_spec.aln`](test_stats_spec.aln) — mirrors Sterbenz-shift `shift_origin` (`(1 ± 2^-8)*x0` exact binary band `0.99609375`/`1.00390625`, NaN rejection, `-0.0` unshifted preservation, `1e16` offset exactness, online Welford `M2` update with band activation and unshifted fallback).
- [`sexp_spec.aln`](sexp_spec.aln) + [`test_sexp_spec.aln`](test_sexp_spec.aln) — mirrors `rulite-sexp` (`crates/sexp/src/lib.rs`: depth-bounded paren balancing `MAX_SEXP_DEPTH = 256`, `;` comment skip, `"..."` string & `|...|` escaped-symbol skip with backslash/newline tracking, `#(...)` vector skip, reader quotes `'`, `` ` ``, `,`, `,@`, dangling quote discard before `)`, unmatched `)` and unclosed `(` EOF handling).
- [`reports/`](reports/) — Report v3 JSON artifacts produced by the actual `alien-pit v2.0.0` CLI (`--schema v3`: `zonemap_spec_v3.json`, `bloom_spec_v3.json`, `stats_spec_v3.json`, `sexp_spec_v3.json`) and by the separate Rust harness `scripts/alien_pit_rs.py` (`frames_rs_*`, `crc32c_rs_*`, `sha256_rs_*`, `bloom_rs_*`, `zonemap_rs_*`, `tdigest_rs_*`, `stats_rs_*`, `sexp_rs_*`).

> **Honesty boundary**: `alien-pit v2.0.0` mutates `.aln` (Alien Lisp) source — **not** `.rs`. Rust leaf-crate mutation testing lives separately in [`scripts/alien_pit_rs.py`](../../scripts/alien_pit_rs.py) (modeled on `alien-pit v2.0.0`'s fail-closed contract and Report v3 schema).

## Reproducing

```sh
export PATH="$HOME/.cache/alien-src/build:$PATH"
# Build alien-pit v2.0.0 in an isolated /tmp directory (never modifies upstream repo):
mkdir -p /tmp/alien-pit-work/lib /tmp/alien-pit-work/src /tmp/alien-pit-work/build
cp /path/to/alien-pit/lib/pit_core.aln /tmp/alien-pit-work/lib/
cp /path/to/alien-pit/src/pit_html.aln /path/to/alien-pit/src/pit_cli.aln /tmp/alien-pit-work/src/
alien -O2 --lib-dir /tmp/alien-pit-work/lib --lib-dir /tmp/alien-pit-work/src \
  --file /tmp/alien-pit-work/src/pit_cli.aln --link-exe /tmp/alien-pit-work/build/alien-pit

# Verify pure-leaf typechecks:
alien --check-only --caps none --strict-types --file tests/alien_pit/zonemap_spec.aln
alien --check-only --caps none --strict-types --file tests/alien_pit/bloom_spec.aln
alien --check-only --caps none --strict-types --file tests/alien_pit/stats_spec.aln
alien --check-only --caps none --strict-types --file tests/alien_pit/sexp_spec.aln

# Run alien-pit v2.0.0 in an isolated copy under /tmp/alien-pit-work/specs_run:
mkdir -p /tmp/alien-pit-work/specs_run && cp tests/alien_pit/*.aln /tmp/alien-pit-work/specs_run/
(cd /tmp/alien-pit-work/specs_run && \
  /tmp/alien-pit-work/build/alien-pit run --target zonemap_spec.aln \
    --build-cmd 'alien -O1 --lib-dir . --file test_zonemap_spec.aln --link-exe test_zonemap_spec' \
    --test-cmd './test_zonemap_spec' --kinds standard --timeout 5 --min-score 9500 --schema v3)
(cd /tmp/alien-pit-work/specs_run && \
  /tmp/alien-pit-work/build/alien-pit run --target stats_spec.aln \
    --build-cmd 'alien -O1 --lib-dir . --file test_stats_spec.aln --link-exe test_stats_spec' \
    --test-cmd './test_stats_spec' --kinds standard --timeout 5 --min-score 10000 --max-survivors 0 --schema v3)
(cd /tmp/alien-pit-work/specs_run && \
  /tmp/alien-pit-work/build/alien-pit run --target sexp_spec.aln \
    --build-cmd 'alien -O1 --lib-dir . --file test_sexp_spec.aln --link-exe test_sexp_spec' \
    --test-cmd './test_sexp_spec' --kinds standard --timeout 5 --min-score 10000 --max-survivors 0 --schema v3)
```
