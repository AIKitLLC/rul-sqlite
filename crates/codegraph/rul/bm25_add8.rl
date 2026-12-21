# Ordered addition of a partial score and seven more columns.
# Preserve the exact left fold used for both bounds and document scores.
cap 0x0
arena 0 len=__N__ lane=f64x8
arena 1 len=__N__ lane=f64x8
arena 2 len=__N__ lane=f64x8
arena 3 len=__N__ lane=f64x8
arena 4 len=__N__ lane=f64x8
arena 5 len=__N__ lane=f64x8
arena 6 len=__N__ lane=f64x8
arena 7 len=__N__ lane=f64x8
node $sum = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $a0 = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $a1 = ArenaInput f64x8 fg=1 pol=simd tok=read(2,1) a=2 b=0
node $a2 = ArenaInput f64x8 fg=1 pol=simd tok=read(3,1) a=3 b=0
node $a3 = ArenaInput f64x8 fg=1 pol=simd tok=read(4,1) a=4 b=0
node $a4 = ArenaInput f64x8 fg=1 pol=simd tok=read(5,1) a=5 b=0
node $a5 = ArenaInput f64x8 fg=1 pol=simd tok=read(6,1) a=6 b=0
node $a6 = ArenaInput f64x8 fg=1 pol=simd tok=read(7,1) a=7 b=0
node $s0 = Add f64x8 fg=1 pol=simd a=$sum b=$a0
node $s1 = Add f64x8 fg=1 pol=simd a=$s0 b=$a1
node $s2 = Add f64x8 fg=1 pol=simd a=$s1 b=$a2
node $s3 = Add f64x8 fg=1 pol=simd a=$s2 b=$a3
node $s4 = Add f64x8 fg=1 pol=simd a=$s3 b=$a4
node $s5 = Add f64x8 fg=1 pol=simd a=$s4 b=$a5
node $out = Add f64x8 fg=1 pol=simd a=$s5 b=$a6
output $out
