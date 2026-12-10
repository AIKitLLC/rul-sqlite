//! F2 — fixed-dimension f32 vector columns (roadmap F2, issue #9).
//!
//! A vector column sits BESIDE the f64 columns: embeddings are f32
//! in every producing model, and storing them as f64 would double
//! the memory of the one column type whose whole job is to be
//! scanned in bulk. The dimension is fixed at column creation;
//! every insert/load path validates against it and a mismatch is a
//! hard error ([`VectorError::DimMismatch`]), never a truncation.
//!
//! ## Storage layout — row-major (row-contiguous), and why
//!
//! `data[row * dim + d]` — one row's vector is one contiguous f32
//! run. The distance scan (the only hot path over this type)
//! computes a FULL distance per row before moving to the next row,
//! so row-contiguous storage makes each distance a unit-stride
//! streaming read that the compiler can widen; a dimension-major
//! (transposed) layout would stride every per-row read by the row
//! count and only pays off for single-dimension queries, which
//! NearestK never issues. Row-major it is.
//!
//! ## Values must be finite
//!
//! NaN / ±∞ components are rejected at construction and on append:
//! a NaN distance is unordered, and an exact search whose ordering
//! is undefined cannot honour its exactness contract. Embeddings
//! from real models are finite; a non-finite component is a data
//! bug and is reported as one.

use crate::SplitMix64;

/// Errors from vector-column construction and mutation. Every
/// variant is a hard error — no path silently truncates, pads, or
/// drops a mismatched vector.
#[derive(Clone, Debug, PartialEq)]
pub enum VectorError {
    /// A vector (or flat buffer) whose length is not exactly the
    /// column dimension (flat buffers: not a multiple of it).
    DimMismatch { expected: usize, got: usize },
    /// A NaN or infinite component (index = flat position).
    NonFinite { index: usize },
    /// Dimension 0 is not a vector column.
    ZeroDim,
}

impl std::fmt::Display for VectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VectorError::DimMismatch { expected, got } => {
                write!(
                    f,
                    "vector dimension mismatch: column dim is {expected}, got {got}"
                )
            }
            VectorError::NonFinite { index } => {
                write!(f, "non-finite vector component at flat index {index}")
            }
            VectorError::ZeroDim => write!(f, "vector column dimension must be >= 1"),
        }
    }
}

impl std::error::Error for VectorError {}

fn check_finite(data: &[f32]) -> Result<(), VectorError> {
    for (i, &v) in data.iter().enumerate() {
        if !v.is_finite() {
            return Err(VectorError::NonFinite { index: i });
        }
    }
    Ok(())
}

/// One fixed-dimension f32 vector column, row-major SoA:
/// `len()` rows × `dim()` f32 components, row `r` at
/// `data[r * dim .. (r + 1) * dim]`.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorColumn {
    dim: usize,
    data: Vec<f32>,
}

impl VectorColumn {
    /// An empty column of dimension `dim`.
    pub fn new(dim: usize) -> Result<VectorColumn, VectorError> {
        if dim == 0 {
            return Err(VectorError::ZeroDim);
        }
        Ok(VectorColumn {
            dim,
            data: Vec::new(),
        })
    }

    /// Build from a flat row-major buffer. `data.len()` must be a
    /// multiple of `dim` and every component finite.
    pub fn from_flat(dim: usize, data: Vec<f32>) -> Result<VectorColumn, VectorError> {
        if dim == 0 {
            return Err(VectorError::ZeroDim);
        }
        if !data.len().is_multiple_of(dim) {
            return Err(VectorError::DimMismatch {
                expected: dim,
                got: data.len(),
            });
        }
        check_finite(&data)?;
        Ok(VectorColumn { dim, data })
    }

    /// Build from row slices; every row must have exactly `dim`
    /// components (hard error on the first mismatch).
    pub fn from_rows(dim: usize, rows: &[&[f32]]) -> Result<VectorColumn, VectorError> {
        let mut col = VectorColumn::new(dim)?;
        for r in rows {
            col.push_row(r)?;
        }
        Ok(col)
    }

    /// Append one row. `row.len()` must equal `dim()` and every
    /// component must be finite — hard errors, nothing appended on
    /// failure.
    pub fn push_row(&mut self, row: &[f32]) -> Result<(), VectorError> {
        if row.len() != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: row.len(),
            });
        }
        check_finite(row)?;
        self.data.extend_from_slice(row);
        Ok(())
    }

    /// Append a flat row-major batch (validated like
    /// [`VectorColumn::from_flat`]).
    pub fn extend_flat(&mut self, data: &[f32]) -> Result<(), VectorError> {
        if !data.len().is_multiple_of(self.dim) {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: data.len(),
            });
        }
        check_finite(data)?;
        self.data.extend_from_slice(data);
        Ok(())
    }

    /// Append another column of the SAME dimension (hard error
    /// otherwise).
    pub fn extend(&mut self, other: &VectorColumn) -> Result<(), VectorError> {
        if other.dim != self.dim {
            return Err(VectorError::DimMismatch {
                expected: self.dim,
                got: other.dim,
            });
        }
        self.data.extend_from_slice(&other.data);
        Ok(())
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Row count (NOT the flat component count).
    pub fn len(&self) -> usize {
        self.data.len() / self.dim
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Row `r`'s vector (exactly `dim()` components).
    pub fn row(&self, r: usize) -> &[f32] {
        &self.data[r * self.dim..(r + 1) * self.dim]
    }

    /// The whole flat row-major buffer.
    pub fn as_slice(&self) -> &[f32] {
        &self.data
    }

    /// The rows in `keep` (ascending row ids), as a new column of
    /// the same dimension — the snapshot-rebuild helper the store's
    /// DELETE path uses.
    pub fn select_rows(&self, keep: &[usize]) -> VectorColumn {
        let mut data = Vec::with_capacity(keep.len() * self.dim);
        for &r in keep {
            data.extend_from_slice(self.row(r));
        }
        VectorColumn {
            dim: self.dim,
            data,
        }
    }
}

/// Deterministic synthetic embedding dataset for the F2 gates and
/// benches: `n` vectors of dimension `dim`, components drawn from
/// splitmix64 (seeded by `seed`) mapped to [-1, 1). The mapping is
/// `(next_u64 >> 40) / 2^24` — the top 24 bits, exactly
/// representable in f32 — so the dataset is bit-identical on every
/// platform and run. This is the generator the acceptance tests and
/// `vector_bench` share; the tests' reference brute force is a
/// separate implementation over the same generated column.
pub fn gen_embeddings(n: usize, dim: usize, seed: u64) -> VectorColumn {
    let mut rng = SplitMix64(seed);
    let mut data = Vec::with_capacity(n * dim);
    for _ in 0..n * dim {
        let u = (rng.next_u64() >> 40) as f32; // 24-bit value, exact in f32
        data.push(u / 16_777_216.0 * 2.0 - 1.0);
    }
    VectorColumn::from_flat(dim, data).expect("generated embeddings are finite and dim-aligned")
}

/// Seed of the canonical F2 embedding generator (distinct from the
/// base dataset seed so vector data never correlates with it).
pub const EMBED_SEED: u64 = 0xF2E0_0000_0000_0001;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dim_is_fixed_and_mismatch_is_a_hard_error() {
        let mut c = VectorColumn::new(3).unwrap();
        c.push_row(&[1.0, 2.0, 3.0]).unwrap();
        assert_eq!(
            c.push_row(&[1.0, 2.0]),
            Err(VectorError::DimMismatch {
                expected: 3,
                got: 2
            })
        );
        assert_eq!(
            c.push_row(&[1.0, 2.0, 3.0, 4.0]),
            Err(VectorError::DimMismatch {
                expected: 3,
                got: 4
            })
        );
        assert_eq!(c.len(), 1, "failed pushes append nothing");
        assert_eq!(
            VectorColumn::from_flat(3, vec![0.0; 5]),
            Err(VectorError::DimMismatch {
                expected: 3,
                got: 5
            })
        );
        assert_eq!(VectorColumn::new(0), Err(VectorError::ZeroDim));
        let other = VectorColumn::from_flat(4, vec![0.0; 8]).unwrap();
        assert_eq!(
            c.extend(&other),
            Err(VectorError::DimMismatch {
                expected: 3,
                got: 4
            })
        );
    }

    #[test]
    fn non_finite_components_are_rejected() {
        assert_eq!(
            VectorColumn::from_flat(2, vec![1.0, f32::NAN]),
            Err(VectorError::NonFinite { index: 1 })
        );
        let mut c = VectorColumn::new(2).unwrap();
        assert_eq!(
            c.push_row(&[f32::INFINITY, 0.0]),
            Err(VectorError::NonFinite { index: 0 })
        );
        assert_eq!(c.len(), 0);
    }

    #[test]
    fn row_major_layout_and_select_rows() {
        let c = VectorColumn::from_rows(2, &[&[1.0, 2.0], &[3.0, 4.0], &[5.0, 6.0]]).unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c.dim(), 2);
        assert_eq!(c.row(1), &[3.0, 4.0]);
        assert_eq!(c.as_slice(), &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        let s = c.select_rows(&[2, 0]);
        assert_eq!(s.as_slice(), &[5.0, 6.0, 1.0, 2.0]);
        assert_eq!(s.dim(), 2);
    }

    #[test]
    fn generated_embeddings_are_deterministic_and_in_range() {
        let a = gen_embeddings(1_000, 128, EMBED_SEED);
        let b = gen_embeddings(1_000, 128, EMBED_SEED);
        assert_eq!(a, b);
        assert_eq!(a.len(), 1_000);
        assert_eq!(a.dim(), 128);
        assert!(a.as_slice().iter().all(|&v| (-1.0..1.0).contains(&v)));
        let c = gen_embeddings(1_000, 128, EMBED_SEED ^ 1);
        assert_ne!(a, c, "different seed, different data");
    }
}
