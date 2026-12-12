# Ordered addition of a partial score and three more columns.
# Preserve the exact left fold used for both bounds and document scores.
cap 0x0
arena 0 len=__N__ lane=f64x8
arena 1 len=__N__ lane=f64x8
arena 2 len=__N__ lane=f64x8
arena 3 len=__N__ lane=f64x8
node $sum = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $a = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $b = ArenaInput f64x8 fg=1 pol=simd tok=read(2,1) a=2 b=0
node $c = ArenaInput f64x8 fg=1 pol=simd tok=read(3,1) a=3 b=0
node $first = Add f64x8 fg=1 pol=simd a=$sum b=$a
node $second = Add f64x8 fg=1 pol=simd a=$first b=$b
node $out = Add f64x8 fg=1 pol=simd a=$second b=$c
output $out
