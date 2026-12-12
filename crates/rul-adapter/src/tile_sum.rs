//! Verify the one-input identity reduction once for repeated short batches.
use super::{build_program, Query};
use rul::engine::{stencil_reduce_sum_f64x8, L1_TILE_LEN};

/// A fixed-length SumAll over one Rul tile. The plan owns no caller
/// bytecode or data. Input values may change on each execution.
#[derive(Clone, Copy, Debug)]
pub struct TileSum {
    len: usize,
}

impl TileSum {
    /// Only a built-in single-tile plan can create this handle.
    pub fn prepare(len: usize) -> Option<Self> {
        use rul::bytecode::{Opcode, TypeLane, CAP_NONE};
        if !(1..=L1_TILE_LEN).contains(&len) {
            return None;
        }
        let p = build_program(len, &Query::SumAll { value_col: 2 }, false).0?;
        rul::verifier::verify_program(&p).ok()?;
        let [input, sum] = p.nodes.as_slice() else {
            return None;
        };
        (p.arenas.len() == 1
            && p.arenas[0].element_count as usize == len
            && p.capability_mask == CAP_NONE
            && p.ffi_meta.is_empty()
            && p.export_meta.is_empty()
            && p.output_node == 1
            && input.opcode == Opcode::ArenaInput
            && input.in_a == 0
            && input.type_lane == TypeLane::F64X8
            && sum.opcode == Opcode::ReduceSum
            && sum.in_a == 0
            && sum.type_lane == TypeLane::F64_SCALAR)
            .then_some(Self { len })
    }

    /// Reject a different shape. With one tile there is no reduction tree
    /// to rebuild and the engine's own stencil reads the input directly.
    pub fn execute(&self, values: &[f64]) -> Option<f64> {
        (values.len() == self.len).then(|| 0.0 + stencil_reduce_sum_f64x8(values))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_tier2_for_every_tile_length() {
        let mut data: Vec<_> = (0..L1_TILE_LEN)
            .map(|i| {
                [
                    1e20,
                    -1e20,
                    0.125,
                    -0.0,
                    -7.5,
                    f64::MIN_POSITIVE,
                    1e-18,
                    1.0,
                    2.0,
                ][i % 9]
            })
            .collect();
        for n in 1..=L1_TILE_LEN {
            let plan = TileSum::prepare(n).unwrap();
            let p = build_program(n, &Query::SumAll { value_col: 2 }, false)
                .0
                .unwrap();
            for _ in 0..2 {
                data.rotate_left(1);
                let v = &data[..n];
                let reference = crate::run_scalar(&p, &[v]);
                assert_eq!(
                    plan.execute(v).unwrap().to_bits(),
                    reference.to_bits(),
                    "{n}"
                );
            }
            assert!(plan.execute(&data[..n - 1]).is_none());
        }
        assert!(TileSum::prepare(0).is_none());
        assert!(TileSum::prepare(L1_TILE_LEN + 1).is_none());
        let one = TileSum::prepare(1).unwrap();
        assert!(one.execute(&[1., 2.]).is_none());
        assert!(one.execute(&[f64::NAN]).unwrap().is_nan());
        assert_eq!(one.execute(&[f64::NEG_INFINITY]), Some(f64::NEG_INFINITY));
    }
}
