# datafusion-provider-eval — single leaf crate evaluation (#316)

Standalone, read-only prototype evaluation bridging **one single leaf crate**
from [`datafusion-contrib/datafusion-table-providers`](https://github.com/datafusion-contrib/datafusion-table-providers)
(`datafusion-table-providers-sqlite = "0.16.0"`, `default-features = false,
features = ["bundled"]`) into `rulite-store` via `rulite-interchange`'s Arrow
IPC file-format importer.

Detached from the root workspace (`[workspace]` in `Cargo.toml`) so it does not
bloat root `Cargo.lock` or any crate under `crates/`.

## Run

```bash
cargo run --release --manifest-path integrations/datafusion-provider-eval/Cargo.toml
```

## Measured footprint & run (single machine prototype)

- **Machine**: Apple M1 Max (10 cores), Darwin 27.2.0 arm64
- **Dataset**: 3,000 synthetic deterministic rows (`Lcg(0x316_2026_1221)`),
  integer cents (`amount_cents`), 4 categories × 4 regions
- **Cargo dependency footprint**:
  - `Cargo.lock` unique packages: **361** (`cargo tree -e normal | sort -u`: **400**)
  - Clean `--release` build time: **576.09 s** (9m 35s; note the machine was
    concurrently running another local build job during measurement)
  - Incremental `--release` rebuild after `main.rs` edit: **19.06 s**
  - Direct upstream crate count from `datafusion-table-providers`: **1**
    (`datafusion-table-providers-sqlite`, no direct `-common` dependency)
- **Duplicate major/minor crates observed** (`cargo tree -d -e normal`):
  - **8 Arrow crates duplicated** across `57.3.3` (`rulite-interchange`) and
    `60.2.0` (`datafusion 56.0` / `datafusion-table-providers-sqlite 0.16.0`):
    `arrow-array`, `arrow-buffer`, `arrow-cast`, `arrow-data`, `arrow-ipc`,
    `arrow-ord`, `arrow-schema`, `arrow-select`
  - `lz4_flex`: `0.12.3` (`rulite-columns`) and `0.14.2`
  - `rusqlite` / `libsqlite3-sys`: **not duplicated** (pinned to `0.37` to
    match `datafusion-table-providers-sqlite 0.16.0`)

## Observed timings (3,000-row synthetic sample)

| Phase | Time (ms) | Notes |
| --- | ---: | --- |
| `df_setup_ms` | 5.991 | `SessionContext` + `SqliteTableProviderFactory::create` |
| `df_to_ipc_ms` | 8.085 | Full scan via DataFusion SQLite provider → 138,634 B Arrow IPC file buffer |
| `rulite_ingest_ms` | 88.333 | `rulite_interchange::import_arrow_ipc` into on-disk `rulite-store` |
| `df_5_queries_ms` | 12.373 | 3 DataFusion SQL statements (`COUNT`/`SUM`/`MIN`/`MAX`, `GROUP BY category`, filtered `GROUP BY region`) |
| `rulite_5_queries_ms` | 0.211 | Single-pass in-memory `TableData` SoA scan over the ingested snapshot |

Exact equality passed across all three engines:

- `DataFusion SQLite provider == rulite-store == read-only SQLite oracle`
- `count = 3000`, `sum_cents = 376809998`, `min_cents = 651`, `max_cents = 249942`
- `by_category`: `ai=(738, 91274120)`, `compute=(797, 98787342)`, `network=(736, 94129612)`, `storage=(729, 92618924)`
- `high_value_by_region` (`amount_cents >= 100000`): `ap-south=(416, 71952793)`, `eu-central=(459, 79562059)`, `us-east=(481, 85592531)`, `us-west=(462, 80319857)`
- `db_byte_identical = true` (WAL pre-enabled before taking the baseline byte snapshot)

> **Claim scope**: Prototype evaluation only on 3,000 synthetic rows on one
> Apple M1 Max machine. `df_5_queries_ms` includes DataFusion query planning
> and SQLite roundtrips across 3 SQL statements, whereas `rulite_5_queries_ms`
> is a single-pass Rust SoA scan over the already-ingested `TableData` snapshot;
> these numbers are not an apples-to-apples engine benchmark.

## Honest trade-offs & upstream compatibility findings

1. **Arrow IPC cleanly bridges incompatible Arrow majors**: `rulite-interchange`
   pins Arrow `57` while `datafusion-table-providers-sqlite 0.16.0` pins Arrow
   `60.2`. Serializing to Arrow IPC **file format** (`138,634` bytes) avoids
   forced major-version upgrades or type-level shims at the cost of one
   serialize/deserialize hop and compiling both Arrow majors in this standalone
   binary.
2. **`default-features = false` still pulls `datafusion-federation v0.6.3`**:
   `cargo tree -i datafusion-federation` shows:
   `datafusion-federation v0.6.3 -> datafusion-table-providers-common v0.16.0 -> datafusion-table-providers-sqlite v0.16.0`.
   Upstream `crates/common/Cargo.toml` sets `default = ["federation"]`, and
   `crates/sqlite/Cargo.toml` omits `default-features = false` on its `-common`
   dependency, so disabling `federation` on the leaf crate does not currently
   prune `datafusion-federation`.
3. **DataFusion 56 `OPTIONS` prefix mismatch**: `datafusion-sql 56.0.0`
   (`parse_options_map`) prefixes bare `OPTIONS ('mode' 'file')` keys with
   `format.`, while `SqliteTableProviderFactory::create` (`0.16.0`) looks up
   unprefixed `mode` and `file` / `sqlite_file` — silently falling back to
   `Mode::default()` (`Mode::Memory`, empty DB). This example calls
   `TableProviderFactory::create` directly with unprefixed options to avoid
   that silent fallback.
4. **WAL mode pragma on `Mode::File`**: `SqliteConnectionPool::setup()` runs
   `PRAGMA journal_mode=WAL` when opening a `Mode::File` database, which
   modifies a rollback-journal `.db` header. Seed or copy databases into WAL
   mode beforehand when byte-identical preservation is required.

## License

Dual-licensed `MIT OR Apache-2.0` to match the repository. Upstream
`datafusion-table-providers` is `Apache-2.0` and was evaluated strictly
read-only without modification.
