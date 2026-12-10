# RFC: Native single-pass group-by / grouped reduction (Discussion #68, Phase 3)

**From:** the AI Kit LLC team (`tony-aikit`), downstream authors of
[rul-sqlite](https://github.com/AIKitLLC/rul-sqlite)
**Status:** RFC for co-design, per the Phase 3 steer in
[Discussion #68](https://github.com/rul-lang/rul/discussions/68) — no PR
attached, no code proposed for merge. We are offering to prototype whichever
direction is chosen here.
**Evidence trail:**
[AIKitLLC/rul-sqlite#104](https://github.com/AIKitLLC/rul-sqlite/issues/104),
[PR #106](https://github.com/AIKitLLC/rul-sqlite/pull/106) (merged), ADR gap
G1 in
[`docs/codegraph_arcade_adr.md`](https://github.com/AIKitLLC/rul-sqlite/blob/main/docs/codegraph_arcade_adr.md),
program manifest in
[`crates/codegraph/rul/MANIFEST.md`](https://github.com/AIKitLLC/rul-sqlite/blob/main/crates/codegraph/rul/MANIFEST.md).

---

## 0. The steer we are answering, in your words

From @tymon5368's reply on Discussion #68 (2026-12-10):

> 3. **Phase 3 (Grouped / multi-output reduction) — Let's co-design via an RFC
> first.** Because the `v1.0` 105-opcode ISA and 16-byte `NodeFrame` layout
> are frozen across `v1.x`, let's explore how far we can push single-pass
> multi-aggregate / grouped output using existing `Owned` output regions
> (`RegionColumnStore` / `Plain` `I64`+`F64` group accumulator regions or
> `Section 5d RLFX` zero-copy caller slices, and/or `src/cas.rs` verified
> `group_by` intrinsics) vs. what genuinely warrants a future ISA extension
> RFC.

This RFC is written inside those constraints, which we accept as given:

- The frozen `v1.0` binary contract stays frozen: 16-byte `NodeFrame`, 105
  opcodes, across `v1.x`.
- `#![forbid(unsafe_code)]`; zero external crates in the root `Cargo.toml`.
- The verifier stays single-pass O(N) and fail-closed; the 4-way differential
  (Tier 0 == Tier 1 == Tier 2 == AOT) is the correctness model to preserve.
- First question for every design option below: *can this be expressed with
  the existing `Owned` output regions / RLFX caller slices / `cas.rs`
  intrinsics, with no ISA change?* Only what genuinely cannot is a candidate
  for a future ISA extension.

## 1. Problem: one scalar per program makes every grouped aggregate O(G · N)

A Rul program returns **one scalar**. Any count/aggregate *per group* over a
column of length N with G groups therefore costs **G program runs, each a
full O(N) scan** — O(G · N) row-visits, plus G rounds of
assemble/verify/execute overhead. This is not a micro-optimisation gap; it is
the main performance ceiling we have hit for downstream analytics on Rul.

### 1.1 Measured evidence (code graph metrics, PR #106)

We ported the ARCADE code-graph metrics (fan-in/fan-out per node, module
coupling per ordered module pair) to hand-written `.rl` programs, with the
previous Rust implementation as an exact-equality oracle (all integer counts
match exactly; tests in PR #106). On the dogfood graph — rul-sqlite's own
codebase, V = 925 nodes, E = 3,059 edges, M = 13 modules, K = 4 edge kinds:

| | Row-visits | Program runs | Wall-clock (release) |
|---|---:|---:|---:|
| Rust oracle (single-pass, glue) | — | — | **0.99 ms** |
| Rul per-group scalar programs | **29,849,511** | **9,767** | **420.15 ms** |

The fan-in/out block alone is 10·V·E ≈ 28.3M row-visits (2 totals + 2·K
per-kind runs per node, each scanning the full edge column). At product
scale — V = 100k nodes / E = 1M edges, a mid-size monorepo — the fan block
alone is 10·V·E = **10¹² row-visits**: hours at the measured ~71M
row-visits/s, ~8 TB of f64 column traffic at the pure-scan floor. The
per-group port is correct and gated, but it does not scale, and we do not
want the small-graph wall-clock read as evidence otherwise.

The same shape already appeared in Discussion #68 §3 with a different
workload: a 16-group `GROUP BY` needs 32 passes (COUNT + SUM per group),
measured 28.13 ms vs 2.19 ms for a single-pass grouped aggregation (~13×).
Our downstream frame engine consequently classifies the `GroupMulti` /
`CountDistinct` / `TextGroupBy` shapes as **glue-only** today — logic living
outside the verified kernel, which is precisely where we would rather not
keep it.

### 1.2 Who hits this next

- **Code graph / ARCADE metrics** (above): fan-in/out O(V·E), coupling
  O(M²·K·E), BFS expansion O(H·F·V·E) per the manifest.
- **rulite-vec** (embeddable vector DB on rulite, in design): per-centroid /
  per-cluster counts and sums for IVF training are the same grouped shape.
- **Test/coverage tooling**: per-file / per-function counters are grouped
  counts over an event column.

## 2. The core design tension: grouped output is a column, not a scalar

Everything in the current output model is shaped around one scalar result.
Group-by's natural output is **per-group**: a group-key column plus one
aggregate column per aggregate — G rows, where G is data-dependent. So the
real design question is not the aggregation loop (a segmented scan is
trivial); it is **how per-group output enters the output model** without
breaking the frozen contract, the verifier, or the differential.

One encouraging datapoint from our #104 audit: a **column output shape
already exists** — a program whose `output` is an `f64x8` node returns a
`ColumnF64` (we verified a whole-graph vector-output variant working,
returning e.g. `ColumnF64([0.0, 25.0])`). What does not exist is a way for a
program to *reduce into* G output slots keyed by a group column, with the
verifier able to bound and check that output statically.

### Option A — Segmented reduction over a sorted key column

The key column is sorted ascending (host-side, or by a future sort node —
see Q2). A grouped-reduction construct scans keys + values once, detects
segment boundaries, reduces within each segment, and emits two output
columns into an `Owned` output region: the distinct keys (ascending) and
the per-group aggregates.

- **Verifier impact:** the scan is a single forward pass, O(N) to verify and
  to execute. Output size G ≤ N is statically boundable if the output region
  capacity is declared (see Option C). Segment logic is sequential and
  local — no random access, no data-dependent control flow beyond boundary
  detection.
- **Differential impact:** the segment scan is the *same* algorithm in
  Tier 0/1/2 and AOT — sequential, in index order. This is the easiest
  option to keep bit-identical across all four targets (and see §3: it can
  pin the reduction order).
- **CAP_NONE compatibility:** no capabilities involved; pure compute over
  caller arenas, output into a caller-provided `Owned` region or an RLFX
  §5d zero-copy caller slice.
- **Determinism:** canonical — group order is sorted-key order on every
  target, and within-segment reduction order is index order by
  construction.
- **Costs / trade-offs:** the caller pays a sort, O(N log N), once per key
  column (amortised across every aggregate computed over that grouping; our
  keys are dictionary-coded ids, and sorted runs are reusable). Unsorted
  input must be rejected or the contract must state sortedness is a
  precondition the caller guarantees — a fail-closed check (verify
  sortedness in the same pass, abort on violation) keeps it honest at O(N).

### Option B — Hash group-by node

A node maintains a hash table from key → accumulator slot, emitting
dictionary-coded group ids plus a per-group aggregate column.

- **Verifier impact:** still one pass to execute, but the verifier cannot
  bound the table as tightly: output size G ≤ N holds, yet the working set
  is data-dependent, and worst-case behaviour (adversarial keys) is
  quadratic unless the hash and growth policy are specified exactly.
- **Differential impact:** the heaviest of the three. The hash function,
  probing/growth policy, and iteration order must be **bit-identical**
  across Tier 0/1/2 and all AOT backends, or the 4-way differential breaks
  — and with zero external crates allowed, the hash must be an in-tree,
  fully specified algorithm.
- **CAP_NONE compatibility:** fine (pure compute), as with A.
- **Determinism:** the weak point. Insertion-order output is
  implementation-defined unless pinned; first-seen order is pinnable but
  still differs from canonical sorted order, so every consumer must sort
  afterwards anyway (O(G log G)) or accept a non-canonical order.
- **Costs / trade-offs:** expected O(N) with **no sort precondition** — the
  only option that accepts arbitrary input order. That convenience is paid
  for in specification surface and differential risk.

### Option C — Restricted primitive family with a bounded, declared output arena

No general grouped-output model. Instead, a small family of primitives —
`group_count`, `group_sum` (extensible to `group_min` / `group_max`) — each
declaring in the program header a **maximum group count**; output is written
into a caller-provided `Owned` region of that declared capacity.
Overflow (more distinct groups than declared) is a **fail-closed error**,
never truncation. Semantics are defined independently of strategy —
output is (keys ascending, aggregates) — with the reference implementation
being Option A's segmented scan.

- **Verifier impact:** smallest of the three. The declared capacity is a
  header constant, so output bounds are static; the scan stays single-pass
  O(N). The verifier's job barely grows.
- **Differential impact:** the reference semantics are Option A's, so the
  same bit-identical argument applies; an implementation may use another
  strategy internally only if it reproduces the canonical output exactly.
- **CAP_NONE compatibility:** fine.
- **Determinism:** canonical by definition (sorted keys, in-segment index
  order), same as A.
- **Costs / trade-offs:** least general — no arbitrary multi-output
  programs, one primitive per aggregate kind, and callers must know (or
  over-declare) a group bound. In practice downstream group counts are
  known or cheaply boundable (distinct-count pre-pass, dictionary size),
  and over-declaring only costs output-region memory, O(bound).

**Our recommendation: A as the semantic core, surfaced through C's bounded
declared output arena; defer B.** Sorted-segmented semantics give canonical
determinism and the smallest differential risk; the declared bound keeps
the verifier static and fail-closed; and the existing `Owned` output
regions / RLFX caller slices look sufficient to carry the output — so this
may need **no ISA change at all** in v1.x, with a hash variant revisited
only if a workload demonstrates that a sorted-input contract is a real
obstacle.

## 3. Determinism, and the link to gap G3 (reduction order)

Our ADR records a related gap, **G3**: the Tier-2 `ReduceSum` association
order is currently unspecified — it is *not* the sequential order, and it
is not documented. Measured on a ~930-row probe: dot products matched a
sequential f64 reference on every row, but squared-norm sums diverged on
~1/3 of rows and final cosine distances on ~2% of rows (observed deltas
≤ 1 ulp; integer counts are exact in f64 and unaffected).

Segmented group-by is an opportunity to pin this down for the grouped
case at least: if the semantics state that **within a segment, reduction
proceeds in index order**, then grouped sums become bit-exact against a
sequential reference by construction, on every tier. We ask in Q5 whether
that pinning is acceptable — or whether association is intentionally
implementation-defined across tiers, in which case grouped f64 sums (unlike
counts) can never promise bit-exact parity and downstream gates must be
written accordingly. Either answer is workable; not knowing is the problem.

## 4. Complexity

Per the owner's convention we omit O(1) rows (nothing here is O(1) except
per-run fixed overhead, which *is* the bottleneck in the status quo and is
therefore noted).

| Shape | Time | Output space | Notes |
|---|---|---:|---|
| Status quo: per-group scalar programs | O(G · N) per grouped query | — | plus G program runs of assemble/verify/execute overhead each — at G ≈ V this fixed cost, not the scan, dominates (420 ms vs 0.99 ms above) |
| A: segmented, input already sorted | O(N) per grouped query | O(G) | one pass computes *all* groups; multiple aggregates over the same grouping share the pass structure |
| A: segmented, incl. caller sort | O(N log N) once per key column + O(N) per query | O(G) | sort is reusable across aggregates and queries over the same grouping |
| B: hash | expected O(N), worst-case O(N · G) adversarial | O(G) | plus a canonicalisation sort O(G log G) if sorted output is required; determinism cost detailed in §2 |
| C: bounded primitives (A semantics) | O(N) per grouped query | O(bound), bound declared in header | fail-closed on overflow |

Target: **single-pass O(N) time for count/sum per group over sorted input,
O(G) output space.**

## 5. Concrete payoff (dogfood numbers, recomputed)

Same graph as §1.1 (V = 925, E = 3,059, M = 13, K = 4):

| Metric | Today (per-group programs) | With single-pass group-by |
|---|---|---|
| Fan-in/out totals + per-kind | 10·V·E ≈ **28,295,750** row-visits, 9,250 runs | **O(E)** per grouped pass over a (node, kind) composite key — ≈ 3,059 row-visits per pass, a small constant number of passes |
| Module coupling totals + per-kind | O(M²·K·E) worst; ≈ **1.5M** row-visits measured | **O(E)** — one pass over the (src-module, dst-module, kind) composite key |
| Program runs for all metrics | **9,767** | a handful — one per grouped query (≈ 6) |
| Projected wall-clock | 420.15 ms (measured) | scan work collapses to ~18K row-visits; remaining cost is per-run fixed overhead on ~6 runs — we project parity with the oracle's 0.99 ms order of magnitude, and flag this as a *projection from measured rates*, not a measurement |
| At V = 100k / E = 1M | fan block ≈ **10¹²** row-visits (breaks) | fan block ≈ **10⁶** row-visits per pass (one pass over the edge column) |

In Big O terms: fan-in/out **O(V·E) → O(E)**, coupling
**O(M²·K·E) → O(E)**.

## 6. Syntax sketch (.rls style, for discussion — naming is open)

Today's per-group program (abbreviated from our shipped
`crates/codegraph/rul/count_eq1.rl`; the host runs it once per node,
substituting the group constant):

```rls
cap 0x0
arena 0 len=__N__ lane=f64x8            # edge-dst column
node $col = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $g   = ConstF64   f64x8 fg=1 pol=simd tok=pure const=__A__   # one node id
node $m   = CmpEq      maskx8 fg=1 pol=simd a=$col b=$g
node $one = ConstF64   f64x8 fg=1 pol=simd tok=pure const=1.0
node $sel = SelectZero f64x8 fg=1 pol=simd a=$m b=$one
node $out = ReduceSum  f64x1 fg=1 pol=simd a=$sel b=0
output $out                             # ONE scalar: the count for node __A__
```

Proposed grouped form (Option C surface over Option A semantics; output
into a caller-provided `Owned` region / RLFX caller slice, capacity
declared in the header):

```rls
cap 0x0
arena 0 len=__N__ lane=f64x8            # key column: edge-dst ids, sorted ascending (contract)
arena 1 len=__N__ lane=f64x8            # value column (omit / const 1.0 for pure counts)
group_arena 0 capacity=__G__            # bounded output region, declared; overflow = fail-closed error
node $k   = ArenaInput f64x8 fg=1 pol=simd tok=read(0,1) a=0 b=0
node $v   = ArenaInput f64x8 fg=1 pol=simd tok=read(1,1) a=1 b=0
node $cnt = GroupCount f64x8 fg=1 pol=simd key=$k                 # per-segment counts
node $sum = GroupSum   f64x8 fg=1 pol=simd key=$k val=$v          # per-segment sums
group_output 0 keys=$k counts=$cnt sums=$sum   # (distinct keys ascending, counts, sums) — G rows
```

One run of the second program replaces V runs of the first — and, with
composite keys (Q3), one run also replaces the M·(M−1)·K runs behind the
coupling block.

## 7. Questions for @tymon5368

1. **Output model.** Do the existing `Owned` output regions
   (`RegionColumnStore` / `Plain` `I64`+`F64` group accumulator regions),
   RLFX §5d zero-copy caller slices, or the `src/cas.rs` verified
   `group_by` intrinsics already provide a home for per-group output
   within the frozen v1.x contract — or does grouped output genuinely
   warrant a future ISA extension? We would rather build on the regions
   than propose new opcodes.
2. **Sorted vs hash.** Is a sorted-input contract (segmented reduction,
   Option A) acceptable as the semantic basis — and if so, who sorts: is
   sortedness a caller precondition (fail-closed checked in-pass), or
   should a sort node be in scope for this RFC?
3. **Composite keys.** Our coupling metric needs grouping by
   (src-module, dst-module, kind). May group keys be multi-column in the
   first version, or should v1 be single-key with composite grouping left
   to a downstream composition we haven't seen yet?
4. **Output bounds.** Is a declared capacity in the program header, with
   fail-closed overflow (Option C), acceptable to the verifier's model —
   or must output size be exact before execution (e.g. a mandatory
   distinct-count pre-pass)?
5. **Reduction order (G3).** Can group-by pin within-segment reduction to
   index order, making grouped f64 sums bit-exact vs a sequential
   reference on all tiers — or is `ReduceSum` association intentionally
   implementation-defined, in which case we will document grouped sums as
   non-bit-exact and keep exact gates to integer counts only?

## 8. What we offer

We will prototype the chosen direction downstream first (as we did for the
WASM target in Phase 1), behind the same discipline as everything above:
exact-equality gates against the Rust oracle before any timing, benchmarks
updated after the feature, and the 4-way differential treated as the
acceptance test — then bring the prototype back here for review before
any PR.

— AI Kit LLC team
