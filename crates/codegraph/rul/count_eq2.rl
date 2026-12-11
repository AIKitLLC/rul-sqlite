# count_eq2.rl — count rows where col0 == A AND col1 == B.
#
# Hand-written Rul program (issue #104).
#
# Metrics served (see MANIFEST.md):
#   - fan-in / fan-out PER EDGE KIND: col0 = edge dst or src,
#     col1 = edge kind; constants = (node id, kind id).
#   - module coupling TOTALS per ordered pair: col0 = per-edge
#     source-module id, col1 = per-edge destination-module id;
#     constants = (from-module, to-module).
#   - BFS expand step: col0 = edge src, col1 = edge dst;
#     constants = (frontier node, candidate node) — a result > 0
#     means the candidate is one hop from the frontier node.
#
# Placeholders (DATA constants only): __N__ = row count,
# __A__ / __B__ = the two constants compared against.
#
# Big O: time O(N) per run, space O(N). Host call patterns:
# fan per-kind = O(V * K) runs over the edge table (K = 4 kinds)
# for O(V * K * E) total; BFS one hop = O(F * V) runs (F =
# frontier size) for O(F * V * E) — quadratic, see ADR.
cap 0x0
arena 0 len=__N__ lane=f64x8
arena 1 len=__N__ lane=f64x8
node $a = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $b = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $ga = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__A__
node $gb = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__B__
node $ma = CmpEq maskx8 fg=1 pol=simd a=$a b=$ga
node $mb = CmpEq maskx8 fg=1 pol=simd a=$b b=$gb
node $m = MaskAnd maskx8 fg=1 pol=simd a=$ma b=$mb
node $one = ConstF64 f64x8 fg=1 pol=simd tok=pure const=1.0
node $sel = SelectZero f64x8 fg=1 pol=simd a=$m b=$one
node $out = ReduceSum f64x1 fg=1 pol=simd a=$sel b=0
output $out
