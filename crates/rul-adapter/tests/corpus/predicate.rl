# gt -2,0,2,4 6
cap 0x0
arena 0 len=4 lane=f64x8
node $x = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $t = ConstF64 f64x8 fg=1 pol=simd tok=pure const=1
node $m = CmpGt maskx8 fg=1 pol=simd a=$x b=$t
node $v = SelectZero f64x8 fg=1 pol=simd a=$m b=$x
node $sum = ReduceSum f64x1 fg=1 pol=simd a=$v b=0
output $sum
