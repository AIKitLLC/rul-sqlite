# sumsq_row.rl — sum of squares of one embedding row (length D).
#
# Hand-written Rul program (issue #104). The |a|^2 / |b|^2 terms
# of the cosine distance: the host runs it once per candidate
# row and once for the query row, then combines with dot_row.rl
# (see that file for the caller-side assembly precedent and the
# exactness note). The zero-vector rule (distance defined as
# 1.0 when either norm is 0) is the oracle's definition; the
# host applies it to this program's scalar output.
#
# Arena length is EMBED_DIM (128), written literally; the host
# asserts the embedding dimension matches.
#
# Big O: time O(D) per run, space O(D).
cap 0x0
arena 0 len=128 lane=f64x8
node $e = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $p = Mul f64x8 fg=1 pol=simd a=$e b=$e
node $out = ReduceSum f64x1 fg=1 pol=simd a=$p b=0
output $out
