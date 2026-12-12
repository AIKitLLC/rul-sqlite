//! One reduction topology for native and wasm. Each leaf is a single-worker
//! Rul Tier 2 program. Splits are in whole blocks so zone maps stay aligned.
//! The host only adds partials. No multiplication or fused multiply-add.
use rul::bytecode::{ExecPolicy, Opcode, RulProgram};
use rul::engine::{execute_tier2_with_zonemap, ArenaZoneMap, ExecError, RuntimeValue, L1_TILE_LEN};

const BLOCK: usize = 256 * L1_TILE_LEN;

pub fn sum(
    p: &RulProgram,
    inputs: &[&[f64]],
    zones: Option<&ArenaZoneMap>,
    workers: usize,
) -> Option<Result<f64, ExecError>> {
    use Opcode::*;
    let n = inputs.first()?.len();
    if p.nodes.get(p.output_node as usize)?.opcode != ReduceSum
        || (n <= BLOCK
            && !p
                .nodes
                .iter()
                .any(|v| v.schedule.policy == ExecPolicy::MultiCore))
    {
        return None;
    }
    // Only flat, row-local frame expressions ending in a single reduction
    // may be partitioned. Leave arbitrary assembled programs untouched.
    if p.arenas.len() != inputs.len()
        || inputs
            .iter()
            .zip(&p.arenas)
            .any(|(x, a)| x.len() != n || a.element_count as usize != n)
        || !p.nodes.iter().enumerate().all(|(i, v)| {
            i == p.output_node as usize
                || matches!(
                    v.opcode,
                    ArenaInput
                        | ConstF64
                        | CmpEq
                        | CmpGt
                        | CmpLt
                        | SelectZero
                        | MaskAnd
                        | MaskOr
                        | MaskNot
                        | Add
                )
        })
    {
        return None;
    }
    let mut leaf = p.clone();
    for node in &mut leaf.nodes {
        node.schedule.policy = ExecPolicy::SimdStream;
    }
    let total = n.div_ceil(BLOCK).max(1);
    for arena in &mut leaf.arenas {
        arena.element_count = n.min(BLOCK) as u32;
    }
    let evaluate = |i: usize| {
        let lo = i * BLOCK;
        let hi = (lo + BLOCK).min(n);
        let mut tail;
        let part = if hi - lo == n.min(BLOCK) {
            &leaf
        } else {
            tail = leaf.clone();
            for arena in &mut tail.arenas {
                arena.element_count = (hi - lo) as u32;
            }
            &tail
        };
        let single;
        let many;
        let slices: &[&[f64]] = if let [x] = inputs {
            single = [&x[lo..hi]];
            &single
        } else {
            many = inputs.iter().map(|x| &x[lo..hi]).collect::<Vec<_>>();
            &many
        };
        let local = zones.map(|z| ArenaZoneMap {
            tile_bounds: z
                .tile_bounds
                .iter()
                .skip(lo / L1_TILE_LEN)
                .take(BLOCK / L1_TILE_LEN)
                .copied()
                .collect(),
        });
        match execute_tier2_with_zonemap(part, slices, local.as_ref())?.output {
            RuntimeValue::Scalar(s) => Ok(s),
            _ => Err(ExecError::InvalidOperandState(part.output_node)),
        }
    };
    // Tier 2 normally copies each ArenaInput into an f64 register tile.
    // For a verified identity sum, call that exact Rul stencil on the
    // input slice. No scratch registers or per-block program clones.
    #[cfg(not(target_arch = "wasm32"))]
    if let ([input, sum], [values]) = (p.nodes.as_slice(), inputs) {
        use rul::bytecode::{TypeLane, CAP_NONE};
        if p.capability_mask == CAP_NONE
            && p.ffi_meta.is_empty()
            && p.export_meta.is_empty()
            && p.output_node == 1
            && input.opcode == ArenaInput
            && input.in_a == 0
            && input.type_lane == TypeLane::F64X8
            && sum.in_a == 0
            && sum.type_lane == TypeLane::F64_SCALAR
        {
            if let Err(e) = rul::verifier::verify_program(p) {
                return Some(Err(ExecError::VerificationFailed(e)));
            }
            return Some(merge(0, total, workers.clamp(1, total), &|i| {
                let lo = i * BLOCK;
                let hi = (lo + BLOCK).min(n);
                Ok(values[lo..hi]
                    .chunks(L1_TILE_LEN)
                    .map(rul::engine::stencil_reduce_sum_f64x8)
                    .fold(0., |a, b| a + b))
            }));
        }
    }
    Some(merge(0, total, workers.clamp(1, total), &evaluate))
}

fn merge(
    start: usize,
    n: usize,
    workers: usize,
    leaf: &(impl Fn(usize) -> Result<f64, ExecError> + Sync),
) -> Result<f64, ExecError> {
    if n == 1 {
        return leaf(start);
    }
    let mid = n / 2;
    #[cfg(not(target_arch = "wasm32"))]
    if workers > 1 {
        return std::thread::scope(|scope| {
            let left = scope.spawn(|| merge(start, mid, workers / 2, leaf));
            let right = merge(start + mid, n - mid, workers - workers / 2, leaf)?;
            Ok(left.join().unwrap()? + right)
        });
    }
    let _ = workers;
    Ok(merge(start, mid, 1, leaf)? + merge(start + mid, n - mid, 1, leaf)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_program, run_scalar_workers};
    use rulite_frames::Query;

    #[test]
    fn direct_stencil_matches_rul_and_preserves_rejection() {
        let mut input = vec![0.; BLOCK + 9];
        for (i, v) in input.iter_mut().enumerate() {
            *v = [1e13, -0.7, -1e13, 0.3, 0.1][i % 5];
        }
        let make = |n| {
            build_program(n, &Query::SumAll { value_col: 2 }, false)
                .0
                .unwrap()
        };
        for n in [
            1,
            L1_TILE_LEN - 1,
            L1_TILE_LEN,
            L1_TILE_LEN + 1,
            BLOCK - 1,
            BLOCK,
            BLOCK + 1,
            BLOCK + 9,
        ] {
            let x = &input[..n];
            let expected = x
                .chunks(BLOCK)
                .map(|part| {
                    let report =
                        rul::engine::execute_tier2_fused(&make(part.len()), &[part]).unwrap();
                    let RuntimeValue::Scalar(value) = report.output else {
                        panic!()
                    };
                    value
                })
                .fold(0., |a, b| a + b);
            assert_eq!(
                run_scalar_workers(&make(n), &[x], 8).to_bits(),
                expected.to_bits()
            );
        }
        let mut bad = make(input.len());
        bad.nodes[0].in_a = 1;
        assert!(sum(&bad, &[&input], None, 1).unwrap().is_err());
    }
}
