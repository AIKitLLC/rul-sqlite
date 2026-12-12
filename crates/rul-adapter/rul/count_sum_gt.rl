# For accepted integers x, encode one match as radix + (x - lower).
# The host proves sum(x - lower) < radix and total <= 2^53.
cap 0x0
arena 0 len=__N__ lane=f64x8
node $amount = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $thr = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__THRESHOLD__
node $offset = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__OFFSET__
node $gt = CmpGt maskx8 fg=1 pol=simd a=$amount b=$thr
node $pair = Add f64x8 fg=1 pol=simd a=$amount b=$offset
node $selected = SelectZero f64x8 fg=1 pol=simd a=$gt b=$pair
node $out = ReduceSum f64x1 fg=1 pol=simd a=$selected b=0
output $out
