# dot_row.rl — dot product of two embedding rows (length D).
#
# Hand-written Rul program (issue #104). One half of the cosine
# NearestK distance: the host runs this program per candidate
# row (arena 0 = the stored row, arena 1 = the query row, both
# converted f32 -> f64 exactly as the Rust oracle's distance
# function does) and combines the result with sumsq_row.rl
# outputs into 1 - dot / (|a| * |b|) — the same caller-side
# scalar assembly the rulite frame engine uses for AVG
# (sum / count divided by the caller).
#
# The arena length is EMBED_DIM (128), a crate-level constant;
# it is written literally here and the host asserts the graph's
# embedding dimension matches before running.
#
# Exactness: the dot product measured bit-equal to the
# oracle's sequential f64 accumulation on every dogfood row
# (and 200/200 random 128-dim trials) — but the Tier-2
# ReduceSum association is not documented as sequential, and
# the sibling sumsq_row.rl sums DO diverge on ~1/3 of rows.
# Treat bit-exactness here as measured, not guaranteed: gap
# G3 in docs/codegraph_arcade_adr.md.
#
# Big O: time O(D) per run, space O(D). A full nearest scan is
# O(V * D) — the same work as the oracle's brute force.
cap 0x0
arena 0 len=128 lane=f64x8
arena 1 len=128 lane=f64x8
node $e = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $q = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $p = Mul f64x8 fg=1 pol=simd a=$e b=$q
node $out = ReduceSum f64x1 fg=1 pol=simd a=$p b=0
output $out
