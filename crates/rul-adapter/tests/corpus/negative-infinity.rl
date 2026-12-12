# sum -Infinity -Infinity
cap 0x0
arena 0 len=1 lane=f64x8
node $x = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $sum = ReduceSum f64x1 fg=1 pol=simd a=$x b=0
output $sum
