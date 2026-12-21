# Ordered addition of a partial score and fifteen more columns.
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
arena 8 len=__N__ lane=f64x8
arena 9 len=__N__ lane=f64x8
arena 10 len=__N__ lane=f64x8
arena 11 len=__N__ lane=f64x8
arena 12 len=__N__ lane=f64x8
arena 13 len=__N__ lane=f64x8
arena 14 len=__N__ lane=f64x8
arena 15 len=__N__ lane=f64x8
node $sum = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $a0 = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $a1 = ArenaInput f64x8 fg=1 pol=simd tok=read(2,1) a=2 b=0
node $a2 = ArenaInput f64x8 fg=1 pol=simd tok=read(3,1) a=3 b=0
node $a3 = ArenaInput f64x8 fg=1 pol=simd tok=read(4,1) a=4 b=0
node $a4 = ArenaInput f64x8 fg=1 pol=simd tok=read(5,1) a=5 b=0
node $a5 = ArenaInput f64x8 fg=1 pol=simd tok=read(6,1) a=6 b=0
node $a6 = ArenaInput f64x8 fg=1 pol=simd tok=read(7,1) a=7 b=0
node $a7 = ArenaInput f64x8 fg=1 pol=simd tok=read(8,1) a=8 b=0
node $a8 = ArenaInput f64x8 fg=1 pol=simd tok=read(9,1) a=9 b=0
node $a9 = ArenaInput f64x8 fg=1 pol=simd tok=read(10,1) a=10 b=0
node $a10 = ArenaInput f64x8 fg=1 pol=simd tok=read(11,1) a=11 b=0
node $a11 = ArenaInput f64x8 fg=1 pol=simd tok=read(12,1) a=12 b=0
node $a12 = ArenaInput f64x8 fg=1 pol=simd tok=read(13,1) a=13 b=0
node $a13 = ArenaInput f64x8 fg=1 pol=simd tok=read(14,1) a=14 b=0
node $a14 = ArenaInput f64x8 fg=1 pol=simd tok=read(15,1) a=15 b=0
node $s0 = Add f64x8 fg=1 pol=simd a=$sum b=$a0
node $s1 = Add f64x8 fg=1 pol=simd a=$s0 b=$a1
node $s2 = Add f64x8 fg=1 pol=simd a=$s1 b=$a2
node $s3 = Add f64x8 fg=1 pol=simd a=$s2 b=$a3
node $s4 = Add f64x8 fg=1 pol=simd a=$s3 b=$a4
node $s5 = Add f64x8 fg=1 pol=simd a=$s4 b=$a5
node $s6 = Add f64x8 fg=1 pol=simd a=$s5 b=$a6
node $s7 = Add f64x8 fg=1 pol=simd a=$s6 b=$a7
node $s8 = Add f64x8 fg=1 pol=simd a=$s7 b=$a8
node $s9 = Add f64x8 fg=1 pol=simd a=$s8 b=$a9
node $s10 = Add f64x8 fg=1 pol=simd a=$s9 b=$a10
node $s11 = Add f64x8 fg=1 pol=simd a=$s10 b=$a11
node $s12 = Add f64x8 fg=1 pol=simd a=$s11 b=$a12
node $s13 = Add f64x8 fg=1 pol=simd a=$s12 b=$a13
node $out = Add f64x8 fg=1 pol=simd a=$s13 b=$a14
output $out
