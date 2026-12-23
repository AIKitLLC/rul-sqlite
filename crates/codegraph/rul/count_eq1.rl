# count_eq1.rl — count rows of ONE column equal to a constant.
#
# Hand-written Rul program (issue #104). Authored in .rl (Rul text-assembly) source,
# assembled by rul::transpiler::assemble_rul, gated CAP_NONE,
# verified, executed on the Tier-2 fused columnar engine.
#
# Metrics served (see MANIFEST.md):
#   - fan-in / fan-out TOTALS: column = edge dst (fan-in) or
#     edge src (fan-out), constant = node id.
#   - module node counts: column = per-node module id,
#     constant = module id.
#   - edges-per-kind totals: column = edge kind, constant = kind.
#
# Placeholders (host substitutes DATA constants only — arena
# length and the group id; the logic is entirely in this file):
#   __N__ = arena length (row count of the column)
#   __A__ = the constant compared against (an id, as f64)
#
# Big O: time O(N) per run (one full column scan), space O(N)
# (the input arena). The host runs it once per group, so a full
# per-node fan pass costs O(V * E) — see the bottleneck analysis
# in docs/codegraph_arcade_adr.md (issue #104 section).
cap 0x0
arena 0 len=__N__ lane=f64x8
node $col = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $g = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__A__
node $m = CmpEq maskx8 fg=1 pol=simd a=$col b=$g
node $one = ConstF64 f64x8 fg=1 pol=simd tok=pure const=1.0
node $sel = SelectZero f64x8 fg=1 pol=simd a=$m b=$one
node $out = ReduceSum f64x1 fg=1 pol=simd a=$sel b=0
output $out
