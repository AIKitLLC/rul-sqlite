# perf_hotspot.rl — compute per-function performance hotspot score (issue #263).
#
# Hand-written Rul program (issue #104). Authored in .rl source,
# assembled by rul::transpiler::assemble_rul, gated CAP_NONE,
# verified, executed on the Tier-2 fused columnar engine.
#
# Formula per lane:
#   score = (fan_in + 1) * (cyclomatic + cognitive + 8 * max_loop_depth^2)
#
# Inputs (arenas of len __N__, f64x8):
#   0: fan_in
#   1: cyclomatic
#   2: cognitive
#   3: max_loop_depth
cap 0x0
arena 0 len=__N__ lane=f64x8
arena 1 len=__N__ lane=f64x8
arena 2 len=__N__ lane=f64x8
arena 3 len=__N__ lane=f64x8
node $fan_in = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $cyc = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $cog = ArenaInput f64x8 fg=1 pol=simd tok=read(2,1) a=2 b=0
node $loop_d = ArenaInput f64x8 fg=1 pol=simd tok=read(3,1) a=3 b=0
node $ld2 = Mul f64x8 fg=1 pol=simd a=$loop_d b=$loop_d
node $c8 = ConstF64 f64x8 fg=1 pol=simd tok=pure const=8.0
node $loop_w = Mul f64x8 fg=1 pol=simd a=$ld2 b=$c8
node $sum1 = Add f64x8 fg=1 pol=simd a=$cyc b=$cog
node $cw = Add f64x8 fg=1 pol=simd a=$sum1 b=$loop_w
node $one = ConstF64 f64x8 fg=1 pol=simd tok=pure const=1.0
node $fi1 = Add f64x8 fg=1 pol=simd a=$fan_in b=$one
node $out = Mul f64x8 fg=1 pol=simd a=$fi1 b=$cw
output $out
