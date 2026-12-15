# Author Rul snapshot queries

Schema 1 | Rul 1.3.1 | 1ea5e16257e304383fa7b3463037b6bde48da723

## snapshot
Use rulite.search to discover describe and run_rul. Execute describe first.
Use its row count as each arena length. Bind one column per arena in order
from id, category and amount. A pack table needs its own catalog operation.

## program
Write .rul with cap 0x0, no imports or exports. Read each arena with
ArenaInput and an explicit read token. Define nodes before use. Use f64x8
for column arithmetic and maskx8 for comparisons. Reduce to a scalar and
name the output explicitly. This program sums an eight-row amount column.

```rls
cap 0x0
arena 0 len=8 lane=f64x8
node $x = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $sum = ReduceSum f64x1 fg=1 pol=simd a=$x b=0
output $sum
```

## verify
Pass the source and columns ["amount"] to run_rul through rulite.execute.
Check the result against a small known fixture first. For amounts 1 through
8 the sum is 36. On rejection, check the arena sizes, lane types and tokens.
Keep CAP_NONE intact and report any unresolved rejection to the caller.
