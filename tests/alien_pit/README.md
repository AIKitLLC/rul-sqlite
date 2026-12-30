# `tests/alien_pit/` — Real `alien-pit v2.0.0` Pure-Alien Leaf Spec Suite

This directory holds **pure-Alien (`--caps none --strict-types`, 0 imports)** specification modules exercised directly by **`AIKitLLC/alien-pit v2.0.0`** (`/tmp/alien-pit-work/build/alien-pit`, built from read-only upstream source without modifying it):

- [`zonemap_spec.aln`](zonemap_spec.aln) + [`test_zonemap_spec.aln`](test_zonemap_spec.aln) — mirrors `rul-sqlite` IEEE-754 zone-map invariants (`x - x` finiteness test, `-0.0` detection & normalization, `(+inf, -inf)` NaN/empty sentinel, `zm-observe` NaN poisoning, `zm-merge`, `zm-skips-{gt,ge,lt,le,eq,range}`, `zm-covers-{gt,lt}`).
- [`bloom_spec.aln`](bloom_spec.aln) + [`test_bloom_spec.aln`](test_bloom_spec.aln) — mirrors `rul-sqlite` `RULP3` `SplitBlockBloom` invariants (`crates/store/src/bundle_range.rs`: Apache Parquet `SBBF_SALT[0..8]`, 32-bit wrapping multiply in 61-bit fixnums, `for_items` power-of-two sizing, block-index selection, 5-bit lane shift & single-bit mask, insert/check/idempotency).
- [`reports/`](reports/) — Report v3 JSON artifacts produced by the actual `alien-pit v2.0.0` CLI (`--schema v3`).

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

# Run alien-pit v2.0.0 in an isolated copy under /tmp/alien-pit-work/specs_run:
mkdir -p /tmp/alien-pit-work/specs_run && cp tests/alien_pit/*.aln /tmp/alien-pit-work/specs_run/
(cd /tmp/alien-pit-work/specs_run && \
  /tmp/alien-pit-work/build/alien-pit run --target zonemap_spec.aln \
    --build-cmd 'alien -O1 --lib-dir . --file test_zonemap_spec.aln --link-exe test_zonemap_spec' \
    --test-cmd './test_zonemap_spec' --kinds standard --timeout 5 --min-score 9500 --schema v3)
```
