# Accumulate eight consecutive dimensions. One candidate per lane.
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
arena 16 len=__N__ lane=f64x8
node $x0 = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $x1 = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $x2 = ArenaInput f64x8 fg=1 pol=simd tok=read(2,1) a=2 b=0
node $x3 = ArenaInput f64x8 fg=1 pol=simd tok=read(3,1) a=3 b=0
node $x4 = ArenaInput f64x8 fg=1 pol=simd tok=read(4,1) a=4 b=0
node $x5 = ArenaInput f64x8 fg=1 pol=simd tok=read(5,1) a=5 b=0
node $x6 = ArenaInput f64x8 fg=1 pol=simd tok=read(6,1) a=6 b=0
node $x7 = ArenaInput f64x8 fg=1 pol=simd tok=read(7,1) a=7 b=0
node $x8 = ArenaInput f64x8 fg=1 pol=simd tok=read(8,1) a=8 b=0
node $x9 = ArenaInput f64x8 fg=1 pol=simd tok=read(9,1) a=9 b=0
node $x10 = ArenaInput f64x8 fg=1 pol=simd tok=read(10,1) a=10 b=0
node $x11 = ArenaInput f64x8 fg=1 pol=simd tok=read(11,1) a=11 b=0
node $x12 = ArenaInput f64x8 fg=1 pol=simd tok=read(12,1) a=12 b=0
node $x13 = ArenaInput f64x8 fg=1 pol=simd tok=read(13,1) a=13 b=0
node $x14 = ArenaInput f64x8 fg=1 pol=simd tok=read(14,1) a=14 b=0
node $x15 = ArenaInput f64x8 fg=1 pol=simd tok=read(15,1) a=15 b=0
node $x16 = ArenaInput f64x8 fg=1 pol=simd tok=read(16,1) a=16 b=0
node $d0 = Sub f64x8 fg=1 pol=simd a=$x1 b=$x9
node $p0 = Mul f64x8 fg=1 pol=simd a=$d0 b=$d0
node $s0 = Add f64x8 fg=1 pol=simd a=$x0 b=$p0
node $d1 = Sub f64x8 fg=1 pol=simd a=$x2 b=$x10
node $p1 = Mul f64x8 fg=1 pol=simd a=$d1 b=$d1
node $s1 = Add f64x8 fg=1 pol=simd a=$s0 b=$p1
node $d2 = Sub f64x8 fg=1 pol=simd a=$x3 b=$x11
node $p2 = Mul f64x8 fg=1 pol=simd a=$d2 b=$d2
node $s2 = Add f64x8 fg=1 pol=simd a=$s1 b=$p2
node $d3 = Sub f64x8 fg=1 pol=simd a=$x4 b=$x12
node $p3 = Mul f64x8 fg=1 pol=simd a=$d3 b=$d3
node $s3 = Add f64x8 fg=1 pol=simd a=$s2 b=$p3
node $d4 = Sub f64x8 fg=1 pol=simd a=$x5 b=$x13
node $p4 = Mul f64x8 fg=1 pol=simd a=$d4 b=$d4
node $s4 = Add f64x8 fg=1 pol=simd a=$s3 b=$p4
node $d5 = Sub f64x8 fg=1 pol=simd a=$x6 b=$x14
node $p5 = Mul f64x8 fg=1 pol=simd a=$d5 b=$d5
node $s5 = Add f64x8 fg=1 pol=simd a=$s4 b=$p5
node $d6 = Sub f64x8 fg=1 pol=simd a=$x7 b=$x15
node $p6 = Mul f64x8 fg=1 pol=simd a=$d6 b=$d6
node $s6 = Add f64x8 fg=1 pol=simd a=$s5 b=$p6
node $d7 = Sub f64x8 fg=1 pol=simd a=$x8 b=$x16
node $p7 = Mul f64x8 fg=1 pol=simd a=$d7 b=$d7
node $s7 = Add f64x8 fg=1 pol=simd a=$s6 b=$p7
output $s7
