# count_eq3.rl — count rows where col0 == A AND col1 == B AND
# col2 == C.
#
# Hand-written Rul program (issue #104).
#
# Metrics served (see MANIFEST.md):
#   - module coupling PER EDGE KIND: col0 = per-edge
#     source-module id, col1 = per-edge destination-module id,
#     col2 = edge kind; constants = (from, to, kind).
#   - BFS expand step with an edge-kind filter: col0 = edge src,
#     col1 = edge dst, col2 = edge kind; the host sums this
#     program's result over the allowed kinds.
#
# Placeholders (DATA constants only): __N__ = row count,
# __A__ / __B__ / __C__ = the three constants compared against.
#
# Big O: time O(N) per run, space O(N). Coupling per-kind costs
# O(M^2 * K) runs over the edge table (M = module count, K = 4
# kinds) for O(M^2 * K * E) total — see the ADR bottleneck
# analysis.
cap 0x0
arena 0 len=__N__ lane=f64x8
arena 1 len=__N__ lane=f64x8
arena 2 len=__N__ lane=f64x8
node $a = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $b = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $c = ArenaInput f64x8 fg=1 pol=simd tok=read(2,1) a=2 b=0
node $ga = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__A__
node $gb = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__B__
node $gc = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__C__
node $ma = CmpEq maskx8 fg=1 pol=simd a=$a b=$ga
node $mb = CmpEq maskx8 fg=1 pol=simd a=$b b=$gb
node $mc = CmpEq maskx8 fg=1 pol=simd a=$c b=$gc
node $mab = MaskAnd maskx8 fg=1 pol=simd a=$ma b=$mb
node $m = MaskAnd maskx8 fg=1 pol=simd a=$mab b=$mc
node $one = ConstF64 f64x8 fg=1 pol=simd tok=pure const=1.0
node $sel = SelectZero f64x8 fg=1 pol=simd a=$m b=$one
node $out = ReduceSum f64x1 fg=1 pol=simd a=$sel b=0
output $out
