//! Standalone ecosystem evaluation for issue #316:
//! evaluates **one single leaf crate** (`datafusion-table-providers-sqlite`)
//! with `default-features = false, features = ["bundled"]` (no `federation`),
//! reads a deterministic synthetic SQLite table through DataFusion's
//! `TableProvider`, bridges Arrow 60 `RecordBatch`es to `rulite-interchange`
//! (Arrow 57) via the wire-stable Arrow IPC **file format**, and asserts exact
//! equality on 5 aggregate query shapes against the DataFusion SQLite provider
//! and a read-only SQLite oracle.
//!
//! Notice: we deliberately avoid depending on `datafusion-table-providers-common`
//! directly — we register `SqliteTableProviderFactory` via DataFusion's SQL
//! `CREATE EXTERNAL TABLE ... STORED AS sqlite` path.
//!
//! Run:
//!   cargo run --release --manifest-path integrations/datafusion-provider-eval/Cargo.toml

use arrow_array::cast::AsArray;
use arrow_array::types::{Float64Type, Int64Type};
use arrow_array::{Array, RecordBatch};
use arrow_ipc::writer::FileWriter;
use arrow_schema::{DataType, Field, Schema};
use datafusion::catalog::TableProviderFactory;
use datafusion::common::{DFSchema, TableReference};
use datafusion::logical_expr::CreateExternalTable;
use datafusion::prelude::SessionContext;
use datafusion_table_providers_sqlite::SqliteTableProviderFactory;
use rulite_interchange::import_arrow_ipc;
use rulite_store::{Column, Store};
use rusqlite::{Connection, OpenFlags};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const CATEGORIES: [&str; 4] = ["compute", "storage", "network", "ai"];
const REGIONS: [&str; 4] = ["us-east", "us-west", "eu-central", "ap-south"];
const ROWS: usize = 3_000;

/// Fixed-seed LCG (Numerical Recipes constants) for deterministic synthetic rows.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rulite-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn seed_sqlite(path: &Path) {
    let conn = Connection::open(path).expect("open seed sqlite");
    // Pre-set WAL so `SqliteConnectionPool::setup()` does not mutate the DB header mode later.
    let _: String = conn
        .query_row("PRAGMA journal_mode=WAL;", [], |r| r.get(0))
        .expect("set WAL");
    conn.execute_batch(
        "CREATE TABLE usage_events (
            id INTEGER NOT NULL,
            category TEXT NOT NULL,
            region TEXT NOT NULL,
            amount_cents INTEGER NOT NULL,
            units INTEGER NOT NULL
        );",
    )
    .expect("create table");

    let mut rng = Lcg(0x316_2026_1221);
    let tx = conn.unchecked_transaction().expect("begin tx");
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO usage_events (id, category, region, amount_cents, units) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .expect("prepare insert");
        for i in 0..ROWS {
            let category = CATEGORIES[rng.below(CATEGORIES.len() as u64) as usize];
            let region = REGIONS[rng.below(REGIONS.len() as u64) as usize];
            let amount_cents = 500 + rng.below(249_500) as i64; // $5.00 - $2,500.00 in integer cents
            let units = 1 + rng.below(100) as i64;
            stmt.execute(rusqlite::params![
                i as i64,
                category,
                region,
                amount_cents,
                units
            ])
            .expect("insert row");
        }
    }
    tx.commit().expect("commit seed");
    // Checkpoint WAL cleanly so the base `.db` snapshot represents all committed rows.
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .expect("checkpoint");
    drop(conn);
}

fn batches_to_arrow_ipc_file(batches: &[RecordBatch]) -> Vec<u8> {
    assert!(!batches.is_empty(), "expected non-empty record batches");
    let schema = batches[0].schema();
    let mut buf = Vec::new();
    {
        let mut writer = FileWriter::try_new(&mut buf, &schema).expect("arrow ipc writer");
        for batch in batches {
            writer.write(batch).expect("write batch");
        }
        writer.finish().expect("finish arrow ipc");
    }
    buf
}

fn extract_scalar_i64(batches: &[RecordBatch], col: usize) -> i64 {
    let arr = batches[0].column(col);
    if let Some(a) = arr.as_primitive_opt::<Int64Type>() {
        a.value(0)
    } else if let Some(a) = arr.as_primitive_opt::<Float64Type>() {
        a.value(0) as i64
    } else {
        panic!("unexpected scalar type: {:?}", arr.data_type());
    }
}

fn extract_grouped(batches: &[RecordBatch]) -> BTreeMap<String, (i64, i64)> {
    let mut out = BTreeMap::new();
    for b in batches {
        let keys = b.column(0).as_string::<i32>();
        let cnts = b.column(1).as_primitive::<Int64Type>();
        let sums = b.column(2).as_primitive::<Int64Type>();
        for i in 0..b.num_rows() {
            out.insert(keys.value(i).to_string(), (cnts.value(i), sums.value(i)));
        }
    }
    out
}

fn text_at(col: &Column, row: usize) -> &str {
    match col {
        Column::Text(t) => t
            .dict
            .value(t.codes[row] as u32)
            .expect("valid dictionary code"),
        other => panic!("expected text column, got {:?}", other.kind()),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Summary {
    count: i64,
    sum_cents: i64,
    min_cents: i64,
    max_cents: i64,
    by_category: BTreeMap<String, (i64, i64)>,
    high_value_by_region: BTreeMap<String, (i64, i64)>,
}

fn eval_rulite(store: &Store, table_id: u64) -> Summary {
    let reader = store.reader();
    let table = reader.table(table_id).expect("table present");
    let cat_col = &table.columns[1];
    let reg_col = &table.columns[2];
    let amt_col = table.columns[3].as_f64();

    let count = amt_col.len() as i64;
    let mut sum_cents = 0i64;
    let mut min_cents = i64::MAX;
    let mut max_cents = i64::MIN;
    let mut by_category: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let mut high_value_by_region: BTreeMap<String, (i64, i64)> = BTreeMap::new();

    for (i, &amt_f64) in amt_col.iter().enumerate() {
        let amt = amt_f64 as i64;
        sum_cents += amt;
        if amt < min_cents {
            min_cents = amt;
        }
        if amt > max_cents {
            max_cents = amt;
        }
        let cat = text_at(cat_col, i);
        let entry = by_category.entry(cat.to_string()).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += amt;

        if amt >= 100_000 {
            let reg = text_at(reg_col, i);
            let r_entry = high_value_by_region
                .entry(reg.to_string())
                .or_insert((0, 0));
            r_entry.0 += 1;
            r_entry.1 += amt;
        }
    }

    Summary {
        count,
        sum_cents,
        min_cents,
        max_cents,
        by_category,
        high_value_by_region,
    }
}

fn eval_sqlite_readonly(path: &Path) -> Summary {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open sqlite read-only");
    let (count, sum_cents, min_cents, max_cents): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), SUM(amount_cents), MIN(amount_cents), MAX(amount_cents) FROM usage_events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("sqlite scalar aggs");

    let mut by_category = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT category, COUNT(*), SUM(amount_cents) FROM usage_events \
                 GROUP BY category ORDER BY category",
            )
            .expect("sqlite cat prep");
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, i64>(1)?, r.get::<_, i64>(2)?),
                ))
            })
            .expect("sqlite cat query");
        for row in rows {
            let (k, v) = row.expect("cat row");
            by_category.insert(k, v);
        }
    }

    let mut high_value_by_region = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT region, COUNT(*), SUM(amount_cents) FROM usage_events \
                 WHERE amount_cents >= 100000 GROUP BY region ORDER BY region",
            )
            .expect("sqlite reg prep");
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, i64>(1)?, r.get::<_, i64>(2)?),
                ))
            })
            .expect("sqlite reg query");
        for row in rows {
            let (k, v) = row.expect("reg row");
            high_value_by_region.insert(k, v);
        }
    }

    Summary {
        count,
        sum_cents,
        min_cents,
        max_cents,
        by_category,
        high_value_by_region,
    }
}

#[tokio::main]
async fn main() {
    let work = temp_dir("df-provider-eval");
    let db_path = work.join("usage.db");
    let store_dir = work.join("rulite_store");
    fs::create_dir_all(&store_dir).expect("create store dir");

    seed_sqlite(&db_path);
    let before_bytes = fs::read(&db_path).expect("read db before");

    // Register single leaf crate `datafusion-table-providers-sqlite` (`default-features = false`).
    // We call `TableProviderFactory::create` directly rather than SQL `CREATE EXTERNAL TABLE`
    // because DataFusion 56 prefixes bare `OPTIONS ('mode' 'file')` keys with `format.`, whereas
    // `datafusion-table-providers-sqlite 0.16.0` reads unprefixed `mode` and `file` / `sqlite_file`
    // (silently falling back to an empty in-memory database when unprefixed keys are absent).
    let t_setup = Instant::now();
    let ctx = SessionContext::new();
    let factory = SqliteTableProviderFactory::new();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("category", DataType::Utf8, false),
        Field::new("region", DataType::Utf8, false),
        Field::new("amount_cents", DataType::Int64, false),
        Field::new("units", DataType::Int64, false),
    ]));
    let df_schema = Arc::new(DFSchema::try_from(schema).expect("df schema"));
    let options = HashMap::from([
        ("sqlite_file".to_string(), db_path.display().to_string()),
        ("mode".to_string(), "file".to_string()),
    ]);
    let cmd = CreateExternalTable::builder(
        TableReference::bare("usage_events"),
        db_path.display().to_string(),
        "SQLITE",
        df_schema,
    )
    .with_options(options)
    .build();
    let provider = factory
        .create(&ctx.state(), &cmd)
        .await
        .expect("create sqlite table provider");
    ctx.register_table("usage_events", provider)
        .expect("register usage_events");
    let setup_ms = t_setup.elapsed().as_secs_f64() * 1_000.0;

    // 1. Read through DataFusion TableProvider -> Arrow 60 RecordBatches -> Arrow IPC file bytes.
    let t_export = Instant::now();
    let batches = ctx
        .sql("SELECT id, category, region, amount_cents, units FROM usage_events")
        .await
        .expect("select all")
        .collect()
        .await
        .expect("collect all");
    let ipc_bytes = batches_to_arrow_ipc_file(&batches);
    let export_ms = t_export.elapsed().as_secs_f64() * 1_000.0;

    // 2. Ingest into rulite-store via rulite-interchange (Arrow 57 IPC reader).
    let t_ingest = Instant::now();
    let store = Store::open(&store_dir).expect("open rulite store");
    import_arrow_ipc(&store, 1, "usage_events", Cursor::new(&ipc_bytes))
        .expect("import arrow ipc into rulite-store");
    let ingest_ms = t_ingest.elapsed().as_secs_f64() * 1_000.0;

    // 3. Evaluate all 5 aggregate shapes on DataFusion SQLite provider.
    let t_df_q = Instant::now();
    let df_scalar = ctx
        .sql(
            "SELECT COUNT(*), SUM(amount_cents), MIN(amount_cents), MAX(amount_cents) \
             FROM usage_events",
        )
        .await
        .expect("df scalar sql")
        .collect()
        .await
        .expect("df scalar collect");
    let df_cat = ctx
        .sql(
            "SELECT category, COUNT(*), SUM(amount_cents) FROM usage_events \
             GROUP BY category ORDER BY category",
        )
        .await
        .expect("df cat sql")
        .collect()
        .await
        .expect("df cat collect");
    let df_reg = ctx
        .sql(
            "SELECT region, COUNT(*), SUM(amount_cents) FROM usage_events \
             WHERE amount_cents >= 100000 GROUP BY region ORDER BY region",
        )
        .await
        .expect("df reg sql")
        .collect()
        .await
        .expect("df reg collect");
    let df_query_ms = t_df_q.elapsed().as_secs_f64() * 1_000.0;

    let df_summary = Summary {
        count: extract_scalar_i64(&df_scalar, 0),
        sum_cents: extract_scalar_i64(&df_scalar, 1),
        min_cents: extract_scalar_i64(&df_scalar, 2),
        max_cents: extract_scalar_i64(&df_scalar, 3),
        by_category: extract_grouped(&df_cat),
        high_value_by_region: extract_grouped(&df_reg),
    };

    // 4. Evaluate on rulite-store and read-only SQLite oracle.
    let t_rul_q = Instant::now();
    let rul_summary = eval_rulite(&store, 1);
    let rul_query_ms = t_rul_q.elapsed().as_secs_f64() * 1_000.0;

    let oracle_summary = eval_sqlite_readonly(&db_path);

    // Exact equality across all three engines.
    assert_eq!(
        df_summary, oracle_summary,
        "DataFusion SQLite provider vs SQLite oracle"
    );
    assert_eq!(rul_summary, oracle_summary, "rulite-store vs SQLite oracle");

    // Check whether base `.db` bytes changed after provider setup + queries.
    let after_bytes = fs::read(&db_path).expect("read db after");
    let db_byte_identical = before_bytes == after_bytes;

    println!("=== datafusion-provider-eval (#316) ===");
    println!("rows:                {ROWS}");
    println!("ipc_bytes:           {}", ipc_bytes.len());
    println!("db_byte_identical:   {db_byte_identical} (WAL pre-enabled)");
    println!("df_setup_ms:         {setup_ms:.3}");
    println!("df_to_ipc_ms:        {export_ms:.3}");
    println!("rulite_ingest_ms:    {ingest_ms:.3}");
    println!("df_5_queries_ms:     {df_query_ms:.3}");
    println!("rulite_5_queries_ms: {rul_query_ms:.3}");
    println!("count:               {}", rul_summary.count);
    println!("sum_cents:           {}", rul_summary.sum_cents);
    println!("min_cents:           {}", rul_summary.min_cents);
    println!("max_cents:           {}", rul_summary.max_cents);
    println!("by_category:         {:?}", rul_summary.by_category);
    println!(
        "high_value_by_reg:   {:?}",
        rul_summary.high_value_by_region
    );
    println!("EXACT EQUALITY OK (DataFusion == rulite-store == SQLite oracle)");

    let _ = fs::remove_dir_all(&work);
}
