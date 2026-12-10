# dist_l2_row.rl — squared L2 distance between two embedding
# rows (length D): sum over dims of (a_d - b_d)^2.
#
# Hand-written Rul program (issue #104). The whole distance is
# computed INSIDE this program (no caller-side assembly): arena
# 0 = stored row, arena 1 = query row, f32 -> f64 converted by
# the host exactly as the oracle's distance function does. The
# host runs it once per candidate row, collects the scalar
# distances, and does the sort / top-k (an explicitly host-side
# step in the issue-#104 split).
#
# Arena length is EMBED_DIM (128), written literally; the host
# asserts the embedding dimension matches.
#
# Big O: time O(D) per run, space O(D). A full nearest scan is
# O(V * D) — the same work as the oracle's brute force.
cap 0x0
arena 0 len=128 lane=f64x8
arena 1 len=128 lane=f64x8
node $e = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $q = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $s = Sub f64x8 fg=1 pol=simd a=$e b=$q
node $p = Mul f64x8 fg=1 pol=simd a=$s b=$s
node $out = ReduceSum f64x1 fg=1 pol=simd a=$p b=0
output $out
