//! rulite-store — L4 persistence + write path (roadmap L4, issue #4).
//!
//! # On-disk format
//! A store directory holds:
//! - `MANIFEST` — the only mutable-named file; a line-based manifest
//!   listing the current epoch, every table (id, name, row count),
//!   every column (kind, immutable data file, row count, FNV-1a
//!   checksum) and, for TEXT columns, its dictionary file.
//! - Immutable column files `t<table>_c<col>_e<epoch>.col` (raw format
//!   of `rulite_columns::write_col`: u64 LE row count + f64 LE values)
//!   — or, in a compression-enabled store (F1, [`Store::open_compressed`]),
//!   `t<table>_c<col>_e<epoch>.ccol` sidecar files holding per-tile
//!   codec ids + payloads (`rulite_columns::codec`); the manifest
//!   (v2; v1 still parses) records a per-column `enc` flag selecting
//!   the format, and checksums are always over the decoded values —
//!   and dictionary files `t<table>_c<col>_e<epoch>.dict`
//!   (u32 count, then per string u32 byte-len + UTF-8 bytes).
//! Column files are never overwritten: each commit writes new files
//! for the tables it changes; unchanged tables keep referencing the
//! files of the epoch that produced them.
//!
//! # Crash-safe commit protocol (exact ordering + fsync points)
//! 1. Build the new snapshots in RAM (no locks on readers).
//! 2. For each changed table, for each column: write the data to
//!    `<final>.tmp-<pid>-<epoch>`, `sync_all` (fsync) the file, then
//!    `rename` it to its final immutable name.
//! 3. `sync_all` the store directory (fsync) so the renames are durable.
//! 4. Serialise the new manifest (all tables, new global epoch) to
//!    `MANIFEST.tmp-<pid>-<epoch>`, fsync that file.
//! 5. `rename(MANIFEST.tmp-…, MANIFEST)` — the single atomic publish
//!    point — then fsync the directory again.
//! A crash before step 5 leaves the old MANIFEST in place (the new
//! column files are orphans, ignored on open). A crash after step 5
//! leaves the new MANIFEST pointing only at files already fsynced in
//! steps 2–3. There is no interleaving in which MANIFEST references a
//! partially written file. On open, every referenced file's row count
//! and checksum are verified; a mismatch is a hard error, never a
//! silently torn read. Leftover `*.tmp-*` files are ignored.
//!
//! # Write model (Tony decision 2026-12-09, roadmap L4)
//! - Single writer PER TABLE: each table has its own writer mutex;
//!   a second writer on the same table queues on that mutex, writers
//!   on different tables build concurrently. Only the short publish
//!   phase (epoch assignment + manifest write) is serialised by a
//!   commit mutex — unavoidable, as there is one MANIFEST.
//! - Multi-table commits acquire table locks in strictly increasing
//!   table-id order (deadlock-free by construction), swap all tables,
//!   and only then publish one global epoch.
//! - Readers pin an epoch at read start and read the immutable
//!   snapshots of exactly that epoch — old or new, never torn.
//!   In-RAM history for the session is retained so pinned epochs stay
//!   readable; on disk only the latest epoch is the manifest.
//! - DDL (create table) takes a separate global DDL lock.
//! - Cross-table FK checks run at commit time against the post-commit
//!   state (the commit epoch): every FK value must exist in the
//!   referenced column. A failed check aborts the commit — no epoch
//!   is published and no table is swapped. (FK *declarations* are
//!   stored in the manifest; this is the cheap enforcement the
//!   roadmap allows — no cascading actions.)
//!
//! UPDATE / DELETE are snapshot-rebuild commits: the predicate
//! (existing frame predicate shapes: column, `Pred`, threshold; AND
//! of several) selects rows, a new column set is built, and it is
//! committed atomically as a new epoch. Snapshots stay immutable.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use rulite_columns::codec::{CodecId, CompressedColumn, Tile, TILE};
use rulite_columns::{Dictionary, TextColumn};
use rulite_frames::Pred;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColKind {
    F64,
    Text,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Column {
    F64(Vec<f64>),
    Text(TextColumn),
}

impl Column {
    pub fn len(&self) -> usize {
        match self {
            Column::F64(v) => v.len(),
            Column::Text(t) => t.len(),
        }
    }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn kind(&self) -> ColKind {
        match self { Column::F64(_) => ColKind::F64, Column::Text(_) => ColKind::Text }
    }
    /// Numeric view (TEXT columns expose their dictionary codes).
    pub fn as_f64(&self) -> &[f64] {
        match self { Column::F64(v) => v, Column::Text(t) => &t.codes }
    }
}

#[derive(Clone, Debug)]
pub struct ColumnDef {
    pub name: String,
    pub kind: ColKind,
}

/// Foreign key: `column` of the owning table must exist in
/// `ref_column` of `ref_table`. Checked at commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForeignKey {
    pub column: usize,
    pub ref_table: u64,
    pub ref_column: usize,
}

#[derive(Clone, Debug)]
pub struct TableData {
    pub id: u64,
    pub name: String,
    pub defs: Vec<ColumnDef>,
    pub fks: Vec<ForeignKey>,
    pub columns: Vec<Column>,
}

impl TableData {
    pub fn rows(&self) -> usize {
        self.columns.first().map(|c| c.len()).unwrap_or(0)
    }
    /// Deterministic FNV-1a checksum over all column values (and text
    /// dictionaries) — used by tests to assert snapshot identity.
    pub fn checksum(&self) -> u64 {
        let mut h = Fnv::new();
        for c in &self.columns {
            match c {
                Column::F64(v) => for x in v { h.write(&x.to_bits().to_le_bytes()); },
                Column::Text(t) => {
                    for x in &t.codes { h.write(&x.to_bits().to_le_bytes()); }
                    for s in t.dict.values() { h.write(s.as_bytes()); h.write(&[0xff]); }
                }
            }
        }
        h.0
    }
    pub fn agg(&self, col: usize) -> (i64, f64) {
        let v = self.columns[col].as_f64();
        (v.len() as i64, v.iter().sum())
    }
}

struct Fnv(u64);
impl Fnv {
    fn new() -> Fnv { Fnv(0xcbf29ce484222325) }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }
}

#[derive(Clone, Debug)]
pub enum ColumnBatch {
    F64(Vec<f64>),
    Text(Vec<String>),
}

pub type Predicates = Vec<(usize, Pred, f64)>;

fn row_matches(cols: &[Column], preds: &Predicates, row: usize) -> bool {
    preds.iter().all(|&(ci, p, thr)| p.apply(cols[ci].as_f64()[row], thr))
}

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    Corrupt(String),
    NoSuchTable(u64),
    Schema(String),
    FkViolation(String),
}
impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "io: {e}"),
            StoreError::Corrupt(m) => write!(f, "corrupt store: {m}"),
            StoreError::NoSuchTable(id) => write!(f, "no such table id {id}"),
            StoreError::Schema(m) => write!(f, "schema: {m}"),
            StoreError::FkViolation(m) => write!(f, "FK violation at commit: {m}"),
        }
    }
}
impl std::error::Error for StoreError {}
impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self { StoreError::Io(e) }
}
pub type Result<T> = std::result::Result<T, StoreError>;

fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ColMeta {
    kind: ColKind,
    file: String,
    dict_file: Option<String>,
    rows: usize,
    checksum: u64,
    /// F1: 0 = raw `.col` file, 1 = per-tile compressed sidecar file
    /// (`.ccol`, format in [`ccol_bytes`]); the per-tile codec ids live
    /// in the sidecar header, and the manifest references it via this
    /// flag + the file name. The checksum above is always over the
    /// DECODED values, so verification is identical either way.
    enc: u8,
}
#[derive(Clone, Debug)]
struct TableMeta {
    id: u64,
    name: String,
    rows: usize,
    defs: Vec<ColumnDef>,
    fks: Vec<ForeignKey>,
    cols: Vec<ColMeta>,
}
#[derive(Clone, Debug)]
struct Manifest {
    epoch: u64,
    tables: Vec<TableMeta>,
}

fn col_checksum(col: &Column) -> u64 {
    let mut h = Fnv::new();
    match col {
        Column::F64(v) => for x in v { h.write(&x.to_bits().to_le_bytes()); },
        Column::Text(t) => {
            for x in &t.codes { h.write(&x.to_bits().to_le_bytes()); }
            for s in t.dict.values() { h.write(s.as_bytes()); h.write(&[0xff]); }
        }
    }
    h.0
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

struct State {
    epoch: u64,
    tables: BTreeMap<u64, Arc<TableData>>,
    /// epoch -> tables snapshot, for pinned-epoch readers (session).
    history: BTreeMap<u64, BTreeMap<u64, Arc<TableData>>>,
    /// Per-table manifest metadata for the files the current epoch
    /// references (unchanged tables keep their original epoch files).
    metas: BTreeMap<u64, TableMeta>,
}

pub struct Store {
    dir: PathBuf,
    /// F1: when true, commits write F64 columns (and TEXT code
    /// columns) as per-tile compressed `.ccol` sidecar files.
    compress: bool,
    state: RwLock<State>,
    table_locks: RwLock<HashMap<u64, Arc<Mutex<()>>>>,
    ddl_lock: Mutex<()>,
    commit_lock: Mutex<()>,
}

fn fsync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let f = std::fs::File::open(dir)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn write_fsynced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = std::fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

/// F1 compressed-column sidecar format (`.ccol`):
/// `"RULC1"` magic (5 B) + u64 LE row count + u32 LE tile size +
/// u32 LE tile count, then per tile: u8 codec id + u32 LE payload
/// length + payload bytes (payload formats: `rulite_columns::codec`).
/// Written with the same temp→fsync→rename ordering as raw columns.
fn ccol_bytes(col: &[f64]) -> Vec<u8> {
    let cc = CompressedColumn::compress(col);
    let mut buf = Vec::with_capacity(cc.framed_bytes());
    buf.extend_from_slice(b"RULC1");
    buf.extend_from_slice(&(col.len() as u64).to_le_bytes());
    buf.extend_from_slice(&(TILE as u32).to_le_bytes());
    buf.extend_from_slice(&(cc.tiles.len() as u32).to_le_bytes());
    for t in &cc.tiles {
        buf.push(t.codec as u8);
        buf.extend_from_slice(&(t.data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&t.data);
    }
    buf
}

fn read_ccol(bytes: &[u8]) -> Result<Vec<f64>> {
    if bytes.len() < 21 || &bytes[0..5] != b"RULC1" {
        return Err(StoreError::Corrupt("bad ccol header".into()));
    }
    let rows = u64::from_le_bytes(bytes[5..13].try_into().unwrap()) as usize;
    let tile_size = u32::from_le_bytes(bytes[13..17].try_into().unwrap()) as usize;
    let n_tiles = u32::from_le_bytes(bytes[17..21].try_into().unwrap()) as usize;
    if tile_size == 0 || n_tiles != rows.div_ceil(tile_size) {
        return Err(StoreError::Corrupt("ccol tile count mismatch".into()));
    }
    let mut tiles = Vec::with_capacity(n_tiles);
    let mut off = 21;
    let mut remaining = rows;
    for _ in 0..n_tiles {
        if off + 5 > bytes.len() {
            return Err(StoreError::Corrupt("ccol truncated tile header".into()));
        }
        let codec = CodecId::from_u8(bytes[off]).ok_or_else(|| StoreError::Corrupt("ccol bad codec id".into()))?;
        let plen = u32::from_le_bytes(bytes[off + 1..off + 5].try_into().unwrap()) as usize;
        off += 5;
        if off + plen > bytes.len() {
            return Err(StoreError::Corrupt("ccol truncated tile payload".into()));
        }
        let len = remaining.min(tile_size);
        tiles.push(Tile { codec, data: bytes[off..off + plen].to_vec(), len });
        off += plen;
        remaining -= len;
    }
    Ok(CompressedColumn { tiles, len: rows }.decode_all())
}

fn col_bytes(col: &[f64]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(8 + col.len() * 8);
    buf.extend_from_slice(&(col.len() as u64).to_le_bytes());
    for v in col { buf.extend_from_slice(&v.to_le_bytes()); }
    buf
}

fn dict_bytes(d: &Dictionary) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&(d.len() as u32).to_le_bytes());
    for s in d.values() {
        buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }
    buf
}

fn read_dict(bytes: &[u8]) -> Result<Dictionary> {
    let mut d = Dictionary::new();
    if bytes.len() < 4 { return Err(StoreError::Corrupt("dict too short".into())); }
    let n = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
    let mut off = 4;
    for _ in 0..n {
        if off + 4 > bytes.len() { return Err(StoreError::Corrupt("dict truncated".into())); }
        let len = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        off += 4;
        if off + len > bytes.len() { return Err(StoreError::Corrupt("dict string truncated".into())); }
        let s = std::str::from_utf8(&bytes[off..off + len]).map_err(|_| StoreError::Corrupt("dict not utf8".into()))?;
        d.intern(s);
        off += len;
    }
    Ok(d)
}

impl Store {
    /// Open (or create) a store directory. Verifies every file the
    /// manifest references (row count + checksum).
    pub fn open(dir: &Path) -> Result<Store> {
        Self::open_inner(dir, false)
    }

    /// Open with F1 compression enabled for subsequent commits.
    /// Reading is format-driven (per-column `enc` flag in the
    /// manifest), so compressed and raw stores both open through
    /// either constructor; this flag only steers the write path.
    pub fn open_compressed(dir: &Path) -> Result<Store> {
        Self::open_inner(dir, true)
    }

    fn open_inner(dir: &Path, compress: bool) -> Result<Store> {
        std::fs::create_dir_all(dir)?;
        let mpath = dir.join("MANIFEST");
        let (epoch, tables, metas) = if mpath.exists() {
            let text = std::fs::read_to_string(&mpath)?;
            let m = parse_manifest(&text)?;
            let metas: BTreeMap<u64, TableMeta> = m.tables.iter().map(|t| (t.id, t.clone())).collect();
            let mut tables = BTreeMap::new();
            for tm in &m.tables {
                let mut columns = Vec::new();
                for (ci, cm) in tm.cols.iter().enumerate() {
                    let vals = if cm.enc == 1 {
                        read_ccol(&std::fs::read(dir.join(&cm.file))?)?
                    } else {
                        rulite_columns::read_col(&dir.join(&cm.file))
                    };
                    if vals.len() != cm.rows {
                        return Err(StoreError::Corrupt(format!("table {} col {ci}: file rows {} != manifest {}", tm.id, vals.len(), cm.rows)));
                    }
                    let col = match cm.kind {
                        ColKind::F64 => Column::F64(vals),
                        ColKind::Text => {
                            let df = cm.dict_file.as_ref().ok_or_else(|| StoreError::Corrupt("text col without dict".into()))?;
                            let dict = read_dict(&std::fs::read(dir.join(df))?)?;
                            Column::Text(TextColumn { dict, codes: vals })
                        }
                    };
                    if col_checksum(&col) != cm.checksum {
                        return Err(StoreError::Corrupt(format!("table {} col {ci}: checksum mismatch", tm.id)));
                    }
                    columns.push(col);
                }
                let td = TableData { id: tm.id, name: tm.name.clone(), defs: tm.defs.clone(), fks: tm.fks.clone(), columns };
                if td.rows() != tm.rows { return Err(StoreError::Corrupt(format!("table {} row count mismatch", tm.id))); }
                tables.insert(tm.id, Arc::new(td));
            }
            (m.epoch, tables, metas)
        } else {
            (0, BTreeMap::new(), BTreeMap::new())
        };
        let locks: HashMap<u64, Arc<Mutex<()>>> = tables.keys().map(|&id| (id, Arc::new(Mutex::new(())))).collect();
        let mut history = BTreeMap::new();
        history.insert(epoch, tables.clone());
        Ok(Store {
            dir: dir.to_path_buf(),
            compress,
            state: RwLock::new(State { epoch, tables, history, metas }),
            table_locks: RwLock::new(locks),
            ddl_lock: Mutex::new(()),
            commit_lock: Mutex::new(()),
        })
    }

    pub fn epoch(&self) -> u64 { self.state.read().unwrap().epoch }

    pub fn table_ids(&self) -> Vec<u64> { self.state.read().unwrap().tables.keys().copied().collect() }

    /// Pin the current epoch for reading.
    pub fn reader(&self) -> Reader {
        let st = self.state.read().unwrap();
        Reader { epoch: st.epoch, tables: st.tables.clone() }
    }

    /// Pin a specific epoch (must be retained in session history, or
    /// be the on-disk epoch after open).
    pub fn reader_at(&self, epoch: u64) -> Option<Reader> {
        let st = self.state.read().unwrap();
        st.history.get(&epoch).map(|t| Reader { epoch, tables: t.clone() })
    }

    fn lock_for(&self, id: u64) -> Arc<Mutex<()>> {
        let mut m = self.table_locks.write().unwrap();
        m.entry(id).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    }

    fn snapshot(&self, id: u64) -> Result<Arc<TableData>> {
        self.state.read().unwrap().tables.get(&id).cloned().ok_or(StoreError::NoSuchTable(id))
    }

    // -- DDL ------------------------------------------------------------
    pub fn create_table(&self, id: u64, name: &str, defs: Vec<ColumnDef>, fks: Vec<ForeignKey>) -> Result<u64> {
        let _ddl = self.ddl_lock.lock().unwrap();
        if !valid_name(name) || defs.iter().any(|d| !valid_name(&d.name)) {
            return Err(StoreError::Schema("names must be [A-Za-z0-9_-]+".into()));
        }
        if self.state.read().unwrap().tables.contains_key(&id) {
            return Err(StoreError::Schema(format!("table id {id} already exists")));
        }
        let columns = defs.iter().map(|d| match d.kind {
            ColKind::F64 => Column::F64(Vec::new()),
            ColKind::Text => Column::Text(TextColumn::from_strs(&[])),
        }).collect();
        let td = TableData { id, name: name.to_string(), defs, fks, columns };
        self.commit(vec![td])
    }

    // -- Write path -------------------------------------------------------
    /// Append a row batch to one table (the C of CRUD).
    pub fn append(&self, table: u64, batch: Vec<ColumnBatch>) -> Result<u64> {
        let lock = self.lock_for(table);
        let _g = lock.lock().unwrap();
        let cur = self.snapshot(table)?;
        let new = build_append(&cur, batch)?;
        self.commit_locked(vec![new])
    }

    /// Append to several tables as ONE commit: locks in increasing
    /// table-id order, one epoch published after all swaps.
    pub fn append_multi(&self, parts: Vec<(u64, Vec<ColumnBatch>)>) -> Result<u64> {
        let mut ids: Vec<u64> = parts.iter().map(|p| p.0).collect();
        ids.sort_unstable();
        ids.dedup();
        let locks: Vec<Arc<Mutex<()>>> = ids.iter().map(|&i| self.lock_for(i)).collect();
        let _guards: Vec<_> = locks.iter().map(|l| l.lock().unwrap()).collect();
        let mut news = Vec::new();
        for (id, batch) in parts {
            news.push(build_append(&*self.snapshot(id)?, batch)?);
        }
        self.commit_locked(news)
    }

    /// UPDATE: set `assignments` (f64 columns, by column index) on rows
    /// matching all predicates; snapshot-rebuild commit.
    pub fn update(&self, table: u64, preds: Predicates, assignments: Vec<(usize, f64)>) -> Result<u64> {
        let lock = self.lock_for(table);
        let _g = lock.lock().unwrap();
        let cur = self.snapshot(table)?;
        let new = build_update(&cur, &preds, &assignments)?;
        self.commit_locked(vec![new])
    }

    /// DELETE: drop rows matching all predicates; snapshot-rebuild commit.
    pub fn delete(&self, table: u64, preds: Predicates) -> Result<u64> {
        let lock = self.lock_for(table);
        let _g = lock.lock().unwrap();
        let cur = self.snapshot(table)?;
        let new = build_filter(&cur, &preds, false)?;
        self.commit_locked(vec![new])
    }

    /// Generic multi-table commit of pre-built snapshots, honouring
    /// lock ordering. Used by tests for epoch-pinning scenarios.
    pub fn commit_tables(&self, news: Vec<TableData>) -> Result<u64> {
        let mut ids: Vec<u64> = news.iter().map(|t| t.id).collect();
        ids.sort_unstable();
        ids.dedup();
        let locks: Vec<Arc<Mutex<()>>> = ids.iter().map(|&i| self.lock_for(i)).collect();
        let _guards: Vec<_> = locks.iter().map(|l| l.lock().unwrap()).collect();
        self.commit_locked(news)
    }

    fn commit(&self, news: Vec<TableData>) -> Result<u64> {
        // DDL / internal path: still take the per-table locks in order.
        let mut ids: Vec<u64> = news.iter().map(|t| t.id).collect();
        ids.sort_unstable(); ids.dedup();
        let locks: Vec<Arc<Mutex<()>>> = ids.iter().map(|&i| self.lock_for(i)).collect();
        let _guards: Vec<_> = locks.iter().map(|l| l.lock().unwrap()).collect();
        self.commit_locked(news)
    }

    /// Publish phase. Caller holds the relevant table locks.
    /// FK checks run against the post-commit state before anything is
    /// written; the epoch is published only after all file writes,
    /// the manifest rename, and all in-RAM swaps are done.
    fn commit_locked(&self, news: Vec<TableData>) -> Result<u64> {
        let _commit = self.commit_lock.lock().unwrap();
        // Post-commit view for FK checks.
        let mut post: BTreeMap<u64, Arc<TableData>> = self.state.read().unwrap().tables.clone();
        for t in &news { post.insert(t.id, Arc::new(t.clone())); }
        check_fks(&post)?;
        let new_epoch = self.state.read().unwrap().epoch + 1;
        // Steps 2–3: write + fsync new column files, fsync dir.
        let mut metas: HashMap<u64, TableMeta> = HashMap::new();
        for t in &news {
            let mut cols = Vec::new();
            for (ci, col) in t.columns.iter().enumerate() {
                let (fname, bytes, enc) = if self.compress {
                    (format!("t{}_c{}_e{}.ccol", t.id, ci, new_epoch), ccol_bytes(col.as_f64()), 1u8)
                } else {
                    (format!("t{}_c{}_e{}.col", t.id, ci, new_epoch), col_bytes(col.as_f64()), 0u8)
                };
                let tmp = self.dir.join(format!("{}.tmp-{}-{}", fname, std::process::id(), new_epoch));
                write_fsynced(&tmp, &bytes)?;
                std::fs::rename(&tmp, self.dir.join(&fname))?;
                let dict_file = match col {
                    Column::Text(tc) => {
                        let df = format!("t{}_c{}_e{}.dict", t.id, ci, new_epoch);
                        let dtmp = self.dir.join(format!("{}.tmp-{}-{}", df, std::process::id(), new_epoch));
                        write_fsynced(&dtmp, &dict_bytes(&tc.dict))?;
                        std::fs::rename(&dtmp, self.dir.join(&df))?;
                        Some(df)
                    }
                    _ => None,
                };
                cols.push(ColMeta { kind: col.kind(), file: fname, dict_file, rows: col.len(), checksum: col_checksum(col), enc });
            }
            metas.insert(t.id, TableMeta { id: t.id, name: t.name.clone(), rows: t.rows(), defs: t.defs.clone(), fks: t.fks.clone(), cols });
        }
        fsync_dir(&self.dir)?;
        // Steps 4–5: manifest tmp + fsync, atomic rename, dir fsync.
        let mut all_map: BTreeMap<u64, TableMeta> = self.state.read().unwrap().metas.clone();
        for (id, m) in &metas { all_map.insert(*id, m.clone()); }
        let all: Vec<TableMeta> = all_map.values().cloned().collect();
        let manifest = Manifest { epoch: new_epoch, tables: all };
        let mtmp = self.dir.join(format!("MANIFEST.tmp-{}-{}", std::process::id(), new_epoch));
        write_fsynced(&mtmp, render_manifest(&manifest).as_bytes())?;
        std::fs::rename(&mtmp, self.dir.join("MANIFEST"))?;
        fsync_dir(&self.dir)?;
        // Publish: swap all tables, then bump epoch + record history.
        let mut st = self.state.write().unwrap();
        for t in news { st.tables.insert(t.id, Arc::new(t)); }
        st.epoch = new_epoch;
        st.metas = all_map;
        let snap = st.tables.clone();
        st.history.insert(new_epoch, snap);
        Ok(new_epoch)
    }

}

fn check_fks(post: &BTreeMap<u64, Arc<TableData>>) -> Result<()> {
    for t in post.values() {
        for fk in &t.fks {
            let ref_t = post.get(&fk.ref_table).ok_or_else(|| StoreError::FkViolation(format!("table {} references missing table {}", t.id, fk.ref_table)))?;
            let ref_vals: HashSet<u64> = ref_t.columns[fk.ref_column].as_f64().iter().map(|v| v.to_bits()).collect();
            for v in t.columns[fk.column].as_f64() {
                if !ref_vals.contains(&v.to_bits()) {
                    return Err(StoreError::FkViolation(format!("table {} col {} value {v} not in table {} col {}", t.id, fk.column, fk.ref_table, fk.ref_column)));
                }
            }
        }
    }
    Ok(())
}

fn build_append(cur: &TableData, batch: Vec<ColumnBatch>) -> Result<TableData> {
    if batch.len() != cur.columns.len() { return Err(StoreError::Schema("batch column count mismatch".into())); }
    let mut columns = Vec::new();
    let mut nrows: Option<usize> = None;
    for (col, b) in cur.columns.iter().zip(batch) {
        let blen = match &b { ColumnBatch::F64(v) => v.len(), ColumnBatch::Text(v) => v.len() };
        if let Some(n) = nrows { if n != blen { return Err(StoreError::Schema("batch columns have differing lengths".into())); } }
        nrows = Some(blen);
        columns.push(match (col, b) {
            (Column::F64(old), ColumnBatch::F64(mut v)) => { let mut nv = old.clone(); nv.append(&mut v); Column::F64(nv) }
            (Column::Text(old), ColumnBatch::Text(vals)) => {
                let mut tc = old.clone();
                for s in &vals { let c = tc.dict.intern(s); tc.codes.push(c as f64); }
                Column::Text(tc)
            }
            _ => return Err(StoreError::Schema("batch kind does not match column kind".into())),
        });
    }
    Ok(TableData { id: cur.id, name: cur.name.clone(), defs: cur.defs.clone(), fks: cur.fks.clone(), columns })
}

fn build_update(cur: &TableData, preds: &Predicates, assignments: &[(usize, f64)]) -> Result<TableData> {
    for &(ci, _) in assignments {
        if cur.columns[ci].kind() != ColKind::F64 { return Err(StoreError::Schema("UPDATE assignments support f64 columns only".into())); }
    }
    let mut columns = cur.columns.clone();
    for row in 0..cur.rows() {
        if row_matches(&cur.columns, preds, row) {
            for &(ci, v) in assignments {
                if let Column::F64(c) = &mut columns[ci] { c[row] = v; }
            }
        }
    }
    Ok(TableData { id: cur.id, name: cur.name.clone(), defs: cur.defs.clone(), fks: cur.fks.clone(), columns })
}

fn build_filter(cur: &TableData, preds: &Predicates, keep_matches: bool) -> Result<TableData> {
    let keep: Vec<usize> = (0..cur.rows()).filter(|&r| row_matches(&cur.columns, preds, r) == keep_matches).collect();
    let columns = cur.columns.iter().map(|c| match c {
        Column::F64(v) => Column::F64(keep.iter().map(|&i| v[i]).collect()),
        Column::Text(t) => Column::Text(TextColumn { dict: t.dict.clone(), codes: keep.iter().map(|&i| t.codes[i]).collect() }),
    }).collect();
    Ok(TableData { id: cur.id, name: cur.name.clone(), defs: cur.defs.clone(), fks: cur.fks.clone(), columns })
}

// ---------------------------------------------------------------------------
// Reader (pinned epoch)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Reader {
    epoch: u64,
    tables: BTreeMap<u64, Arc<TableData>>,
}
impl Reader {
    pub fn epoch(&self) -> u64 { self.epoch }
    pub fn table(&self, id: u64) -> Option<Arc<TableData>> { self.tables.get(&id).cloned() }
    pub fn rows(&self, id: u64) -> Option<usize> { self.tables.get(&id).map(|t| t.rows()) }
}

// ---------------------------------------------------------------------------
// Manifest render / parse
// ---------------------------------------------------------------------------

fn render_manifest(m: &Manifest) -> String {
    let mut s = String::new();
    s.push_str("RULITE-MANIFEST 2\n");
    s.push_str(&format!("epoch {}\n", m.epoch));
    for t in &m.tables {
        s.push_str(&format!("table {} {} {}\n", t.id, t.name, t.rows));
        for d in &t.defs {
            s.push_str(&format!("def {} {} {}\n", t.id, d.name, if d.kind == ColKind::F64 { "f64" } else { "text" }));
        }
        for fk in &t.fks {
            s.push_str(&format!("fk {} {} {} {}\n", t.id, fk.column, fk.ref_table, fk.ref_column));
        }
        for (ci, c) in t.cols.iter().enumerate() {
            s.push_str(&format!("col {} {} {} {} {} {} {} {}\n", t.id, ci, if c.kind == ColKind::F64 { "f64" } else { "text" }, c.file, c.dict_file.as_deref().unwrap_or("-"), c.rows, c.checksum, c.enc));
        }
    }
    s.push_str("end\n");
    s
}

fn parse_manifest(text: &str) -> Result<Manifest> {
    let mut lines = text.lines();
    // v1 manifests (pre-F1) have no per-column enc token; they parse
    // with enc = 0 (raw). v2 appends the enc flag to each col line.
    let version = match lines.next() {
        Some("RULITE-MANIFEST 1") => 1,
        Some("RULITE-MANIFEST 2") => 2,
        _ => return Err(StoreError::Corrupt("bad manifest header".into())),
    };
    let mut epoch = None;
    let mut tables: BTreeMap<u64, TableMeta> = BTreeMap::new();
    for line in lines {
        let p: Vec<&str> = line.split_whitespace().collect();
        match p.as_slice() {
            ["epoch", e] => epoch = Some(e.parse().map_err(|_| StoreError::Corrupt("bad epoch".into()))?),
            ["table", id, name, rows] => {
                let id: u64 = id.parse().map_err(|_| StoreError::Corrupt("bad table id".into()))?;
                tables.insert(id, TableMeta { id, name: name.to_string(), rows: rows.parse().map_err(|_| StoreError::Corrupt("bad rows".into()))?, defs: vec![], fks: vec![], cols: vec![] });
            }
            ["def", id, name, kind] => {
                let id: u64 = id.parse().map_err(|_| StoreError::Corrupt("bad def id".into()))?;
                let t = tables.get_mut(&id).ok_or_else(|| StoreError::Corrupt("def before table".into()))?;
                t.defs.push(ColumnDef { name: name.to_string(), kind: if *kind == "f64" { ColKind::F64 } else { ColKind::Text } });
            }
            ["fk", id, col, rt, rc] => {
                let id: u64 = id.parse().map_err(|_| StoreError::Corrupt("bad fk id".into()))?;
                let t = tables.get_mut(&id).ok_or_else(|| StoreError::Corrupt("fk before table".into()))?;
                t.fks.push(ForeignKey { column: col.parse().map_err(|_| StoreError::Corrupt("bad fk".into()))?, ref_table: rt.parse().map_err(|_| StoreError::Corrupt("bad fk".into()))?, ref_column: rc.parse().map_err(|_| StoreError::Corrupt("bad fk".into()))? });
            }
            ["col", id, _ci, kind, file, dict, rows, sum] if version == 1 => {
                let id: u64 = id.parse().map_err(|_| StoreError::Corrupt("bad col id".into()))?;
                let t = tables.get_mut(&id).ok_or_else(|| StoreError::Corrupt("col before table".into()))?;
                t.cols.push(ColMeta { kind: if *kind == "f64" { ColKind::F64 } else { ColKind::Text }, file: file.to_string(), dict_file: if *dict == "-" { None } else { Some(dict.to_string()) }, rows: rows.parse().map_err(|_| StoreError::Corrupt("bad col rows".into()))?, checksum: sum.parse().map_err(|_| StoreError::Corrupt("bad checksum".into()))?, enc: 0 });
            }
            ["col", id, _ci, kind, file, dict, rows, sum, enc] if version == 2 => {
                let id: u64 = id.parse().map_err(|_| StoreError::Corrupt("bad col id".into()))?;
                let t = tables.get_mut(&id).ok_or_else(|| StoreError::Corrupt("col before table".into()))?;
                t.cols.push(ColMeta { kind: if *kind == "f64" { ColKind::F64 } else { ColKind::Text }, file: file.to_string(), dict_file: if *dict == "-" { None } else { Some(dict.to_string()) }, rows: rows.parse().map_err(|_| StoreError::Corrupt("bad col rows".into()))?, checksum: sum.parse().map_err(|_| StoreError::Corrupt("bad checksum".into()))?, enc: enc.parse().map_err(|_| StoreError::Corrupt("bad col enc".into()))? });
            }
            ["end"] => break,
            _ => return Err(StoreError::Corrupt(format!("bad manifest line: {line}"))),
        }
    }
    Ok(Manifest { epoch: epoch.ok_or_else(|| StoreError::Corrupt("no epoch".into()))?, tables: tables.into_values().collect() })
}
