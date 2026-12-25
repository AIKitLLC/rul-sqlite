//! One reduction topology for native and wasm. Each leaf is a single-worker
//! Rul Tier 2 program. Splits are in whole blocks so zone maps stay aligned.
//! The host only adds partials. No multiplication or fused multiply-add.
use rul::bytecode::{ExecPolicy, Opcode, RulProgram};
use rul::engine::{ArenaZoneMap, ExecError, RuntimeValue, VerifiedProgram, L1_TILE_LEN};

const BLOCK: usize = 256 * L1_TILE_LEN;

// Allowed dead_code because `wasm/src/lib.rs` includes this file via `#[path]`
// and only calls `sum_verified`, while `rulite-rul` calls `sum` on native and wasm32.
#[allow(dead_code)]
pub fn sum(
    p: &RulProgram,
    inputs: &[&[f64]],
    zones: Option<&ArenaZoneMap>,
    workers: usize,
) -> Option<Result<f64, ExecError>> {
    sum_impl(p, false, inputs, zones, workers)
}

pub fn sum_verified(
    vp: &VerifiedProgram,
    inputs: &[&[f64]],
    zones: Option<&ArenaZoneMap>,
    workers: usize,
) -> Option<Result<f64, ExecError>> {
    sum_impl(vp.program(), true, inputs, zones, workers)
}

fn sum_impl(
    p: &RulProgram,
    already_verified: bool,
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
    let total = n.div_ceil(BLOCK).max(1);
    let full_len = n.min(BLOCK);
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
            if !already_verified {
                if let Err(e) = rul::verifier::verify_program(p) {
                    return Some(Err(ExecError::VerificationFailed(e)));
                }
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
    let _ = already_verified;
    let mut leaf = p.clone();
    for node in &mut leaf.nodes {
        node.schedule.policy = ExecPolicy::SimdStream;
    }
    for arena in &mut leaf.arenas {
        arena.element_count = full_len as u32;
    }
    let verified_tail = if n % BLOCK != 0 && total > 1 {
        let mut tail = leaf.clone();
        for arena in &mut tail.arenas {
            arena.element_count = (n % BLOCK) as u32;
        }
        match VerifiedProgram::verify(tail) {
            Ok(vp) => Some(vp),
            Err(e) => return Some(Err(ExecError::VerificationFailed(e))),
        }
    } else {
        None
    };
    let verified_leaf = match VerifiedProgram::verify(leaf) {
        Ok(vp) => vp,
        Err(e) => return Some(Err(ExecError::VerificationFailed(e))),
    };
    let evaluate = |i: usize| {
        let lo = i * BLOCK;
        let hi = (lo + BLOCK).min(n);
        let part = if hi - lo == full_len {
            &verified_leaf
        } else {
            verified_tail
                .as_ref()
                .expect("tail block prepared when n % BLOCK != 0")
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
        let local = zones.and_then(|z| {
            let tile_lo = lo / L1_TILE_LEN;
            let tile_hi = tile_lo
                .saturating_add(BLOCK / L1_TILE_LEN)
                .min(z.tile_bounds.len());
            let bounds = z.tile_bounds.get(tile_lo..tile_hi)?;
            if bounds.is_empty() {
                return None;
            }
            let any_nan = (tile_lo..tile_hi).any(|t| z.tile_has_nan(t));
            Some(if any_nan {
                ArenaZoneMap::from_tile_bounds(bounds.to_vec())
            } else {
                ArenaZoneMap::from_tile_bounds_no_nan(bounds.to_vec())
            })
        });
        match part
            .execute_tier2_with_zonemap(slices, local.as_ref())?
            .output
        {
            RuntimeValue::Scalar(s) => Ok(s),
            _ => Err(ExecError::InvalidOperandState(part.program().output_node)),
        }
    };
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
    #[cfg(not(target_arch = "wasm32"))]
    if workers > 1 {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let w = workers.min(n);
        let next = AtomicUsize::new(0);
        let worker_chunks: Vec<Vec<(usize, Result<f64, ExecError>)>> =
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(w - 1);
                for _ in 1..w {
                    handles.push(scope.spawn(|| {
                        let mut local = Vec::with_capacity(n / w + 8);
                        loop {
                            let idx = next.fetch_add(1, Ordering::Relaxed);
                            if idx >= n {
                                break;
                            }
                            local.push((idx, leaf(start + idx)));
                        }
                        local
                    }));
                }
                let mut main_local = Vec::with_capacity(n / w + 8);
                loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= n {
                        break;
                    }
                    main_local.push((idx, leaf(start + idx)));
                }
                let mut all = Vec::with_capacity(w);
                all.push(main_local);
                for h in handles {
                    all.push(h.join().unwrap());
                }
                all
            });
        let mut partials: Vec<Option<Result<f64, ExecError>>> = (0..n).map(|_| None).collect();
        for chunk in worker_chunks {
            for (idx, val) in chunk {
                partials[idx] = Some(val);
            }
        }
        let values: Vec<f64> = partials
            .into_iter()
            .map(|slot| slot.expect("every leaf block evaluated"))
            .collect::<Result<Vec<f64>, ExecError>>()?;
        return Ok(pairwise_sum(&values));
    }
    let _ = workers;
    let mid = n / 2;
    Ok(merge(start, mid, 1, leaf)? + merge(start + mid, n - mid, 1, leaf)?)
}

#[cfg(not(target_arch = "wasm32"))]
fn pairwise_sum(values: &[f64]) -> f64 {
    if values.len() == 1 {
        return values[0];
    }
    let mid = values.len() / 2;
    pairwise_sum(&values[..mid]) + pairwise_sum(&values[mid..])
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
