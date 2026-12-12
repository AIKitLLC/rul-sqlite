# Keep endpoint + 1 for allowed edge kinds. Zero denotes a rejected or padded lane.
cap 0x0
arena 0 len=__N__ lane=f64x8
arena 1 len=__N__ lane=f64x8
node $kind = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $endpoint = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $k0 = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__K0__
node $m0 = CmpEq maskx8 fg=1 pol=simd a=$kind b=$k0
node $k1 = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__K1__
node $m1 = CmpEq maskx8 fg=1 pol=simd a=$kind b=$k1
node $k2 = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__K2__
node $m2 = CmpEq maskx8 fg=1 pol=simd a=$kind b=$k2
node $k3 = ConstF64 f64x8 fg=1 pol=simd tok=pure const=__K3__
node $m3 = CmpEq maskx8 fg=1 pol=simd a=$kind b=$k3
node $left = MaskOr maskx8 fg=1 pol=simd a=$m0 b=$m1
node $right = MaskOr maskx8 fg=1 pol=simd a=$m2 b=$m3
node $keep = MaskOr maskx8 fg=1 pol=simd a=$left b=$right
node $out = SelectZero f64x8 fg=1 pol=simd a=$keep b=$endpoint
output $out
