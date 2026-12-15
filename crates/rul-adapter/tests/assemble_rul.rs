//! The hand-written-program path (issue #104): assemble .rul
//! source -> CAP_NONE gate -> verify -> Tier-2 execute.
use rulite_rul::{assemble_rul, program_to_rul, run_assembled, VerifiedHandle};

#[test]
fn assemble_rul_roundtrip_runs_exactly() {
    // A frame-built program decompiled to .rul and re-assembled
    // through the external-program gate runs bit-exactly.
    use rulite_frames::Query;
    let col: Vec<f64> = (1..=1_000).map(|i| i as f64).collect();
    let q = Query::SumAll { value_col: 2 };
    let (built, _) = rulite_rul::build_program(col.len(), &q, false);
    let built = built.unwrap();
    let src = program_to_rul(&built);
    let prog = assemble_rul(&src).expect("round-tripped .rul must assemble + verify");
    assert_eq!(prog, built);
    assert_eq!(run_assembled(&prog, &[&col]), Ok(500_500.0));
    let handle = VerifiedHandle::assemble(&src).expect("VerifiedHandle::assemble");
    let (v, rep) = handle.execute_report(&[&col]).expect("execute_report");
    assert_eq!(v.to_bits(), 500_500.0_f64.to_bits());
    assert_eq!(rep.telemetry.verify_ns, 0);
}

#[test]
fn assemble_rul_handwritten_count_runs() {
    let src = "\
cap 0x0
arena 0 len=4 lane=f64x8
node $col = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $g = ConstF64 f64x8 fg=1 pol=simd tok=pure const=2.0
node $m = CmpEq maskx8 fg=1 pol=simd a=$col b=$g
node $one = ConstF64 f64x8 fg=1 pol=simd tok=pure const=1.0
node $sel = SelectZero f64x8 fg=1 pol=simd a=$m b=$one
node $out = ReduceSum f64x1 fg=1 pol=simd a=$sel b=0
output $out
";
    let prog = assemble_rul(src).expect("hand-written count must assemble + verify");
    assert_eq!(run_assembled(&prog, &[&[2.0, 1.0, 2.0, 2.0]]), Ok(3.0));
}

#[test]
fn assemble_rul_rejects_garbage_and_capabilities() {
    assert!(assemble_rul("this is not rul at all $$$").is_err());
    assert!(assemble_rul("").is_err());
    // A real program that asks for a capability: flip the .rul
    // `cap` directive to CAP_FS_READ (0x10) — must be rejected
    // at the CAP_NONE gate.
    use rulite_frames::Query;
    let col: Vec<f64> = (1..=100).map(|i| i as f64).collect();
    let q = Query::SumAll { value_col: 2 };
    let (built, _) = rulite_rul::build_program(col.len(), &q, false);
    let src = program_to_rul(&built.unwrap());
    assert!(
        src.contains("cap 0x0"),
        "built programs are CAP_NONE: {src}"
    );
    let cap_src = src.replacen("cap 0x0", "cap 0x10", 1);
    let err = assemble_rul(&cap_src).expect_err("CAP_FS_READ program must be rejected");
    assert!(err.contains("CAP_NONE"), "gate message: {err}");
    // Arena/input mismatch is a clean error, not a panic.
    let ok_prog = assemble_rul(&src).unwrap();
    assert!(run_assembled(&ok_prog, &[]).is_err());
    assert!(run_assembled(&ok_prog, &[&col[..50]]).is_err());
}
