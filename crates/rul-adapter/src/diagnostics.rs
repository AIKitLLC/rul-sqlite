//! Keep Rul's static identifiers. Runtime identifiers are local and append-only.
use rul::engine::ExecError;

pub const ERROR_CATALOG: &str = include_str!("../errors.psv");

pub(crate) fn runtime_code(error: &ExecError) -> &'static str {
    match error {
        ExecError::VerificationFailed(diag) => {
            rul::diagnostics::diagnose_verify_error_detached(diag).code
        }
        ExecError::MissingArenaInput(..) => "RUL-R001",
        ExecError::ArenaLengthMismatch { .. } => "RUL-R002",
        ExecError::InvalidOperandState(..) => "RUL-R003",
        ExecError::GatherIndexOutOfBounds { .. } => "RUL-R004",
        ExecError::ContractAssertionFailed { .. } => "RUL-R005",
        ExecError::UnsupportedInColumnarTier => "RUL-R006",
        ExecError::LoopBoundExceeded { .. } => "RUL-R007",
        ExecError::IntegerDivisionError { .. } => "RUL-R008",
        ExecError::CastOutOfRange { .. } => "RUL-R009",
        ExecError::RegionAllocationFailed { .. } => "RUL-R010",
        ExecError::RegionBoundsOutOfRange { .. } => "RUL-R011",
        ExecError::CallDepthExceeded { .. } => "RUL-R012",
        ExecError::ConstDataOutOfBounds { .. } => "RUL-R013",
        ExecError::IndirectCallOutOfBounds { .. } => "RUL-R014",
        ExecError::UnsupportedOpcode(..) => "RUL-R015",
        ExecError::FfiBridgeFailed(..) => "RUL-R016",
        ExecError::TileDecodeFailed { .. } => "RUL-R017",
        ExecError::TileDecodeRequiresL1Plan => "RUL-R018",
    }
}

#[test]
fn catalog_covers_pinned_rul_and_host() {
    use std::collections::BTreeSet;
    // Upstream codes 1..13, 65..89, 91 and 92 only cover binary format and linking.
    assert_eq!(
        rul::diagnostics::DIAGNOSTIC_CODE_COUNT,
        93,
        "audit upstream additions"
    );
    let expected: BTreeSet<_> = (14..=64)
        .chain([90, 93])
        .map(|n| format!("RUL-E{n:03}"))
        .chain((1..=18).map(|n| format!("RUL-R{n:03}")))
        .chain((1..=12).map(|n| format!("RUL-H{n:03}")))
        .collect();
    let mut seen = BTreeSet::new();
    for line in ERROR_CATALOG.lines() {
        let fields: Vec<_> = line.split('|').collect();
        assert_eq!(fields.len(), 5);
        assert!(fields.iter().all(|v| !v.trim().is_empty()));
        assert!(seen.insert(fields[0].to_string()));
    }
    assert_eq!(seen, expected);
}
