# sum 1,2,-3,4,5,6,7,8,9 39
cap 0x0
arena 0 len=9 lane=f64x8
node $x = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $sum = ReduceSum f64x1 fg=1 pol=simd a=$x b=0
output $sum
