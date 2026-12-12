# One posting per lane. Score carries the sum from earlier distinct query terms.
# Inputs: term frequency, document length, previous score, document frequency,
# number of documents, total tokens. Padded lanes use tf=0 and are discarded.
cap 0x0
arena 0 len=__N__ lane=f64x8
arena 1 len=__N__ lane=f64x8
arena 2 len=__N__ lane=f64x8
arena 3 len=__N__ lane=f64x8
arena 4 len=__N__ lane=f64x8
arena 5 len=__N__ lane=f64x8
node $tf = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $dl = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $prev = ArenaInput f64x8 fg=1 pol=simd tok=read(2,1) a=2 b=0
node $df = ArenaInput f64x8 fg=1 pol=simd tok=read(3,1) a=3 b=0
node $docs = ArenaInput f64x8 fg=1 pol=simd tok=read(4,1) a=4 b=0
node $tokens = ArenaInput f64x8 fg=1 pol=simd tok=read(5,1) a=5 b=0
node $one = ConstF64 f64x8 fg=1 pol=simd tok=pure const=1.0
node $half = ConstF64 f64x8 fg=1 pol=simd tok=pure const=0.5
node $k = ConstF64 f64x8 fg=1 pol=simd tok=pure const=1.2
node $b = ConstF64 f64x8 fg=1 pol=simd tok=pure const=0.75
node $n = Add f64x8 fg=1 pol=simd a=$docs b=$one
node $d = Add f64x8 fg=1 pol=simd a=$df b=$half
node $ratio = Div f64x8 fg=1 pol=simd a=$n b=$d
node $idf = Ln f64x8 fg=1 pol=simd a=$ratio b=0
node $avg = Div f64x8 fg=1 pol=simd a=$tokens b=$docs
node $base = Sub f64x8 fg=1 pol=simd a=$one b=$b
node $weighted = Mul f64x8 fg=1 pol=simd a=$b b=$dl
node $scaled = Div f64x8 fg=1 pol=simd a=$weighted b=$avg
node $norm = Add f64x8 fg=1 pol=simd a=$base b=$scaled
node $penalty = Mul f64x8 fg=1 pol=simd a=$k b=$norm
node $den = Add f64x8 fg=1 pol=simd a=$tf b=$penalty
node $factor = Add f64x8 fg=1 pol=simd a=$k b=$one
node $raw = Mul f64x8 fg=1 pol=simd a=$idf b=$tf
node $num = Mul f64x8 fg=1 pol=simd a=$raw b=$factor
node $term = Div f64x8 fg=1 pol=simd a=$num b=$den
node $score = Add f64x8 fg=1 pol=simd a=$prev b=$term
output $score
