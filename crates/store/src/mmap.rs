//! Memory-mapped read-only snapshot access (`#111` Slices 2–3).
//!
//! See `docs/mmap_storage_adr.md` for the dependency ADR, alignment contract,
//! immutability guarantees, residual external-truncation risk, and `wasm32`
//! materialized fallback.

use std::collections::BTreeMap;
use std::path::Path;

use rulite_columns::{Dictionary, VectorColumn};

use super::{
    parse_manifest, read_cvec, read_dict_stream, read_values, read_vec, ColKind, ColMeta,
    ColumnDef, Fnv, ForeignKey, Result, StoreError,
};

#[cfg(not(target_arch = "wasm32"))]
use memmap2::Mmap;

/// Map an immutable committed store file read-only.
///
/// Safety invariant (see `docs/mmap_storage_adr.md`): `rulite-store` never
/// mutates committed `t<table>_c<col>_e<epoch>.*` files in place; every write
/// publishes new epoch files and swaps `MANIFEST` atomically.
#[cfg(not(target_arch = "wasm32"))]
#[allow(unsafe_code)]
fn map_readonly_file(file: &std::fs::File) -> Result<Mmap> {
    // SAFETY: Committed rulite-store column files are write-once/immutable
    // under the L4 copy-on-write epoch model. External out-of-band truncation
    // is documented as a residual OS-level contract in docs/mmap_storage_adr.md.
    unsafe { Mmap::map(file) }.map_err(StoreError::Io)
}

/// An `f64` column backed either by a zero-copy read-only OS memory mapping of
/// a raw `.col` file (`enc == 0`, little-endian native) or by an owned `Vec<f64>`
/// (for `.ccol` compressed columns, big-endian hosts, or `wasm32`).
pub struct MmapF64Column {
    rows: usize,
    expected_checksum: u64,
    backing: F64Backing,
}

enum F64Backing {
    #[cfg(all(not(target_arch = "wasm32"), target_endian = "little"))]
    Mapped(Mmap),
    Owned(Vec<f64>),
}

impl MmapF64Column {
    pub fn len(&self) -> usize {
        self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    /// Zero-copy slice view over the column values.
    pub fn as_slice(&self) -> &[f64] {
        match &self.backing {
            #[cfg(all(not(target_arch = "wasm32"), target_endian = "little"))]
            F64Backing::Mapped(mmap) => {
                use zerocopy::FromBytes;
                // `.col` starts with an 8-byte u64 row count; mmap base is page-aligned,
                // so byte offset 8 is guaranteed 8-byte aligned for `f64`.
                <[f64]>::ref_from_bytes(&mmap[8..])
                    .expect("validated .col length and 8-byte alignment")
            }
            F64Backing::Owned(v) => v.as_slice(),
        }
    }

    #[inline]
    pub fn get(&self, row: usize) -> f64 {
        self.as_slice()[row]
    }

    /// Verify the FNV-1a checksum against the manifest value (touches all pages).
    pub fn verify_checksum(&self) -> Result<()> {
        let mut h = Fnv::new();
        h.write_f64s(self.as_slice());
        if h.0 != self.expected_checksum {
            return Err(StoreError::Corrupt("mmap f64 checksum mismatch".into()));
        }
        Ok(())
    }

    pub fn is_mapped(&self) -> bool {
        match &self.backing {
            #[cfg(all(not(target_arch = "wasm32"), target_endian = "little"))]
            F64Backing::Mapped(_) => true,
            F64Backing::Owned(_) => false,
        }
    }
}

/// A fixed-dimension `f32` vector column backed either by a read-only OS memory
/// mapping of a raw `RULV1` `.vec` file (demand-paged row-on-demand reads, zero
/// heap allocation for the matrix) or by an owned [`VectorColumn`] (for `.cvec`
/// compressed columns or `wasm32`).
pub struct MmapVecColumn {
    rows: usize,
    dim: usize,
    expected_checksum: u64,
    backing: VecBacking,
}

enum VecBacking {
    #[cfg(not(target_arch = "wasm32"))]
    Mapped(Mmap),
    Owned(VectorColumn),
}

#[cfg(not(target_arch = "wasm32"))]
const VEC_HEADER_LEN: usize = 17;

impl MmapVecColumn {
    pub fn len(&self) -> usize {
        self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn is_mapped(&self) -> bool {
        match &self.backing {
            #[cfg(not(target_arch = "wasm32"))]
            VecBacking::Mapped(_) => true,
            VecBacking::Owned(_) => false,
        }
    }

    /// Raw little-endian `f32` payload bytes (`rows * dim * 4` bytes) when backed
    /// by a read-only OS memory mapping, enabling zero-copy 64-float early-out
    /// distance scans without copying rejected row tails.
    pub fn raw_le_bytes(&self) -> Option<&[u8]> {
        match &self.backing {
            #[cfg(not(target_arch = "wasm32"))]
            VecBacking::Mapped(mmap) => Some(&mmap[VEC_HEADER_LEN..]),
            VecBacking::Owned(_) => None,
        }
    }

    /// Direct reference to the underlying [`VectorColumn`] when materialized
    /// (`.cvec` compressed or `wasm32` fallback).
    pub fn as_owned(&self) -> Option<&VectorColumn> {
        match &self.backing {
            #[cfg(not(target_arch = "wasm32"))]
            VecBacking::Mapped(_) => None,
            VecBacking::Owned(vc) => Some(vc),
        }
    }

    /// Read row `row` into `dst` (which must have length `self.dim()`).
    /// On a mapped `.vec` file this faults ONLY the OS page(s) covering that row.
    #[inline]
    pub fn read_row_into(&self, row: usize, dst: &mut [f32]) {
        debug_assert_eq!(dst.len(), self.dim);
        debug_assert!(row < self.rows);
        match &self.backing {
            #[cfg(not(target_arch = "wasm32"))]
            VecBacking::Mapped(mmap) => {
                let row_bytes = self.dim * 4;
                let off = VEC_HEADER_LEN + row * row_bytes;
                let src = &mmap[off..off + row_bytes];
                for (out, &chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                    *out = f32::from_le_bytes(chunk);
                }
            }
            VecBacking::Owned(vc) => {
                dst.copy_from_slice(vc.row(row));
            }
        }
    }

    /// Read a contiguous chunk of `count` rows starting at `start` into `dst`
    /// (`dst.len() == count * self.dim()`).
    pub fn read_rows_chunk(&self, start: usize, count: usize, dst: &mut [f32]) {
        debug_assert_eq!(dst.len(), count * self.dim);
        debug_assert!(start + count <= self.rows);
        match &self.backing {
            #[cfg(not(target_arch = "wasm32"))]
            VecBacking::Mapped(mmap) => {
                let byte_start = VEC_HEADER_LEN + start * self.dim * 4;
                let byte_len = count * self.dim * 4;
                let src = &mmap[byte_start..byte_start + byte_len];
                for (out, &chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                    *out = f32::from_le_bytes(chunk);
                }
            }
            VecBacking::Owned(vc) => {
                let lo = start * self.dim;
                dst.copy_from_slice(&vc.as_slice()[lo..lo + count * self.dim]);
            }
        }
    }

    /// Verify the FNV-1a checksum against the manifest value (touches all pages).
    pub fn verify_checksum(&self) -> Result<()> {
        let mut h = Fnv::new();
        h.write(&(self.dim as u64).to_le_bytes());
        match &self.backing {
            #[cfg(not(target_arch = "wasm32"))]
            VecBacking::Mapped(mmap) => {
                h.write(&mmap[VEC_HEADER_LEN..]);
            }
            VecBacking::Owned(vc) => {
                #[cfg(target_endian = "little")]
                {
                    use zerocopy::IntoBytes;
                    h.write(vc.as_slice().as_bytes());
                }
                #[cfg(target_endian = "big")]
                for &v in vc.as_slice() {
                    h.write(&v.to_bits().to_le_bytes());
                }
            }
        }
        if h.0 != self.expected_checksum {
            return Err(StoreError::Corrupt("mmap vec checksum mismatch".into()));
        }
        Ok(())
    }

    /// Materialize the entire vector column into heap memory.
    pub fn to_vector_column(&self) -> Result<VectorColumn> {
        match &self.backing {
            #[cfg(not(target_arch = "wasm32"))]
            VecBacking::Mapped(_) => {
                let mut flat = vec![0.0f32; self.rows * self.dim];
                self.read_rows_chunk(0, self.rows, &mut flat);
                VectorColumn::from_flat(self.dim, flat)
                    .map_err(|e| StoreError::Corrupt(format!("mmap vec data: {e}")))
            }
            VecBacking::Owned(vc) => Ok(vc.clone()),
        }
    }
}

/// One column in an [`MmapTable`].
pub enum MmapColumn {
    F64(MmapF64Column),
    Text {
        dict: Dictionary,
        codes: MmapF64Column,
        expected_checksum: u64,
    },
    Vector(MmapVecColumn),
}

impl MmapColumn {
    pub fn len(&self) -> usize {
        match self {
            MmapColumn::F64(c) => c.len(),
            MmapColumn::Text { codes, .. } => codes.len(),
            MmapColumn::Vector(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn kind(&self) -> ColKind {
        match self {
            MmapColumn::F64(_) => ColKind::F64,
            MmapColumn::Text { .. } => ColKind::Text,
            MmapColumn::Vector(v) => ColKind::Vector(v.dim() as u32),
        }
    }

    pub fn as_f64(&self) -> &[f64] {
        match self {
            MmapColumn::F64(c) => c.as_slice(),
            MmapColumn::Text { codes, .. } => codes.as_slice(),
            MmapColumn::Vector(_) => {
                panic!("vector columns have no f64 view (use as_vector)")
            }
        }
    }

    pub fn as_vector(&self) -> Option<&MmapVecColumn> {
        match self {
            MmapColumn::Vector(v) => Some(v),
            _ => None,
        }
    }

    pub fn verify_checksum(&self) -> Result<()> {
        match self {
            MmapColumn::F64(c) => c.verify_checksum(),
            MmapColumn::Text {
                dict,
                codes,
                expected_checksum,
            } => {
                let mut h = Fnv::new();
                h.write_f64s(codes.as_slice());
                for s in dict.values() {
                    h.write(s.as_bytes());
                    h.write(&[0xff]);
                }
                if h.0 != *expected_checksum {
                    return Err(StoreError::Corrupt("mmap text checksum mismatch".into()));
                }
                Ok(())
            }
            MmapColumn::Vector(v) => v.verify_checksum(),
        }
    }
}

/// One read-only table inside an [`MmapSnapshot`].
pub struct MmapTable {
    pub id: u64,
    pub name: String,
    pub defs: Vec<ColumnDef>,
    pub fks: Vec<ForeignKey>,
    pub columns: Vec<MmapColumn>,
    rows: usize,
}

impl MmapTable {
    pub fn rows(&self) -> usize {
        self.rows
    }
}

/// Read-only pinned-epoch snapshot opened via [`super::Store::open_mmap`].
///
/// Open validates `MANIFEST`, file headers, and exact byte lengths in
/// O(tables × columns) without faulting payload pages into RSS. Call
/// [`MmapSnapshot::verify_checksums`] to verify full-file FNV-1a checksums.
pub struct MmapSnapshot {
    epoch: u64,
    tables: BTreeMap<u64, MmapTable>,
}

impl MmapSnapshot {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn table_ids(&self) -> Vec<u64> {
        self.tables.keys().copied().collect()
    }

    pub fn table(&self, id: u64) -> Option<&MmapTable> {
        self.tables.get(&id)
    }

    pub fn rows(&self, table: u64) -> Option<usize> {
        self.tables.get(&table).map(MmapTable::rows)
    }

    /// Verify FNV-1a checksums across every column in every table.
    pub fn verify_checksums(&self) -> Result<()> {
        for (tid, t) in &self.tables {
            for (ci, col) in t.columns.iter().enumerate() {
                col.verify_checksum().map_err(|_| {
                    StoreError::Corrupt(format!("table {tid} col {ci}: checksum mismatch"))
                })?;
            }
        }
        Ok(())
    }
}

fn open_f64_col(dir: &Path, cm: &ColMeta) -> Result<MmapF64Column> {
    #[cfg(all(not(target_arch = "wasm32"), target_endian = "little"))]
    if cm.enc == 0 {
        let path = dir.join(&cm.file);
        let file = std::fs::File::open(&path)?;
        let len = file.metadata()?.len();
        let expected_payload = (cm.rows as u64)
            .checked_mul(8)
            .and_then(|b| b.checked_add(8))
            .ok_or_else(|| StoreError::Corrupt("col byte length overflow".into()))?;
        if len < 8 || len != expected_payload {
            return Err(StoreError::Corrupt(
                "mmap .col file truncated or length mismatch".into(),
            ));
        }
        let mmap = map_readonly_file(&file)?;
        let header_rows = u64::from_le_bytes(mmap[..8].try_into().unwrap());
        if header_rows != cm.rows as u64 {
            return Err(StoreError::Corrupt(
                "mmap .col header row count mismatch".into(),
            ));
        }
        return Ok(MmapF64Column {
            rows: cm.rows,
            expected_checksum: cm.checksum,
            backing: F64Backing::Mapped(mmap),
        });
    }

    let (vals, _, _) = read_values(dir, cm)?;
    Ok(MmapF64Column {
        rows: cm.rows,
        expected_checksum: cm.checksum,
        backing: F64Backing::Owned(vals),
    })
}

fn open_vec_col(dir: &Path, cm: &ColMeta, dim: u32) -> Result<MmapVecColumn> {
    if dim == 0 {
        return Err(StoreError::Corrupt("vector dim must be >= 1".into()));
    }
    #[cfg(not(target_arch = "wasm32"))]
    if cm.enc == 0 {
        let path = dir.join(&cm.file);
        let file = std::fs::File::open(&path)?;
        let len = file.metadata()?.len();
        if len < VEC_HEADER_LEN as u64 {
            return Err(StoreError::Corrupt("short vec header".into()));
        }
        let expected_bytes = (cm.rows as u64)
            .checked_mul(u64::from(dim))
            .and_then(|n| n.checked_mul(4))
            .and_then(|b| b.checked_add(VEC_HEADER_LEN as u64))
            .ok_or_else(|| StoreError::Corrupt("vec byte length overflow".into()))?;
        if len != expected_bytes {
            return Err(StoreError::Corrupt("vec file length mismatch".into()));
        }
        let mmap = map_readonly_file(&file)?;
        if &mmap[..5] != b"RULV1"
            || u64::from_le_bytes(mmap[5..13].try_into().unwrap()) != cm.rows as u64
            || u32::from_le_bytes(mmap[13..17].try_into().unwrap()) != dim
        {
            return Err(StoreError::Corrupt(
                "invalid vec header or manifest mismatch".into(),
            ));
        }
        return Ok(MmapVecColumn {
            rows: cm.rows,
            dim: dim as usize,
            expected_checksum: cm.checksum,
            backing: VecBacking::Mapped(mmap),
        });
    }

    let vc = match cm.enc {
        0 => read_vec(&dir.join(&cm.file), cm.rows, dim, Some(cm.checksum))?,
        1 => read_cvec(&dir.join(&cm.file), cm.rows, dim, Some(cm.checksum))?,
        _ => {
            return Err(StoreError::Corrupt(
                "vector column with unsupported enc".into(),
            ))
        }
    };
    Ok(MmapVecColumn {
        rows: cm.rows,
        dim: dim as usize,
        expected_checksum: cm.checksum,
        backing: VecBacking::Owned(vc),
    })
}

pub(super) fn open_mmap_snapshot(dir: &Path) -> Result<MmapSnapshot> {
    let mpath = dir.join("MANIFEST");
    if !mpath.try_exists()? {
        return Ok(MmapSnapshot {
            epoch: 0,
            tables: BTreeMap::new(),
        });
    }
    let text = std::fs::read_to_string(&mpath)?;
    let m = parse_manifest(&text)?;
    let mut tables = BTreeMap::new();
    for tm in m.tables {
        if tm.defs.len() != tm.cols.len() {
            return Err(StoreError::Corrupt(format!(
                "table {} column count mismatch",
                tm.id
            )));
        }
        let mut columns = Vec::with_capacity(tm.cols.len());
        for cm in &tm.cols {
            if cm.rows != tm.rows {
                return Err(StoreError::Corrupt(format!(
                    "table {} row count mismatch",
                    tm.id
                )));
            }
            let col = match cm.kind {
                ColKind::F64 => MmapColumn::F64(open_f64_col(dir, cm)?),
                ColKind::Text => {
                    let df = cm
                        .dict_file
                        .as_ref()
                        .ok_or_else(|| StoreError::Corrupt("text col without dict".into()))?;
                    let dict = read_dict_stream(&dir.join(df))?;
                    let codes = open_f64_col(dir, cm)?;
                    MmapColumn::Text {
                        dict,
                        codes,
                        expected_checksum: cm.checksum,
                    }
                }
                ColKind::Vector(dim) => MmapColumn::Vector(open_vec_col(dir, cm, dim)?),
            };
            columns.push(col);
        }
        tables.insert(
            tm.id,
            MmapTable {
                id: tm.id,
                name: tm.name,
                defs: tm.defs,
                fks: tm.fks,
                columns,
                rows: tm.rows,
            },
        );
    }
    Ok(MmapSnapshot {
        epoch: m.epoch,
        tables,
    })
}
