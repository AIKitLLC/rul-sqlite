# Market calibration & AI Kit Studio application plan — 2026-12-09

Two questions from Tony: (A) how does the speed claim hold up against
real tests and the market, and (B) how would we apply this engine to
AI Kit Studio's own applications?

Everything labelled **measured** was run on this machine (shared VM,
4 vCPUs reported, ~1.5 effective, 8 GB RAM — the same box as all prior
rul-sqlite numbers). Everything else is labelled **published** (with
source) or **ESTIMATE**.

## Verdict up front

- The 150–230× vs SQLite is **real but normal-for-columnar**. On
  scan/aggregation terrain, published columnar-vs-SQLite gaps run from
  ~4× (100k rows, through language drivers) through 10–100× (textbook
  range since C-Store/Abadi 2008) to ~700× aggregate on ClickBench at
  100M rows. Our number sits at the high end of the band for 1M rows,
  for identifiable reasons (worst-case SQLite baseline shape + a
  pre-compiled frame path with no per-query parse/plan). It is **not**
  evidence that the engine is 150× better than the columnar state of
  the art.
- Against the actual competitors, measured today on the identical
  dataset and queries: **rul-sqlite is ~2.6–5× faster than DuckDB
  2.0.1 and ~3–5× faster than Polars 2.2.0 on scan/group-by shapes at
  1M rows** — ahead, in the same league, with the edge coming mostly
  from removing the SQL front door (parse/plan/dispatch) rather than
  from a fundamentally faster kernel. On indexed point/range lookups
  the frame API's near-zero per-query cost is decisive, but those
  comparisons are overhead-dominated and should not be headline
  claims.
- The credible market seat is not "faster SQLite" and not "faster
  DuckDB". It is the one neither occupies: a **frame-first,
  agent-native, WASM-tiny (372 KB / 114 KB gzip, measured) columnar
  engine for derived analytics snapshots** — which is exactly the
  shape AI Kit Studio's Dynamic Apps + dynamic MCP (#7950) need.

---

# Part A — The claim vs real tests and the market

## A.0 Baseline recap (what the 150–230× actually is)

From `docs/bench_results_2026-12-09_v3.md` (SQLite 3.46.0 via rusqlite
bundled amalgamation, warm cache, same process/machine; exact-equality
correctness gates):

| Query (1M rows, single table, numeric) | SQLite | rul-sqlite v3 | ratio |
|---|---:|---:|---:|
| Q1 COUNT+SUM full scan | 66.580 ms | 0.423 ms | ~157× |
| Q2 filter agg, ~1% selectivity | 53.698 ms | 0.773 ms | ~69× |
| Q3 PK range, 1,000 rows (both indexed) | 134 µs | 2 µs | ~67× |
| Q4 point lookup, mixed keys (avg) | 18 µs | 0.352 µs | ~51× |
| Q5 GROUP BY, 16 groups | 501.140 ms | 2.189 ms | ~229× |

Terrain caveats that must travel with these numbers:

1. This is a **columnar analytics engine vs a row-store OLTP engine on
   scan workloads** — SQLite's weakest terrain, by its authors' own
   positioning (A.3).
2. The SQLite baseline schema has **no secondary indexes** (PK only).
   A covering index on `(category, amount)` would materially improve
   SQLite's Q5/Q2. The claim is about the default shape, not about a
   tuned SQLite.
3. SQLite's Q5 (501 ms) is partly a SQLite worst case: GROUP BY over
   an unindexed REAL-column table goes through a sorter.
4. rul-sqlite's Q1 COUNT is free (row count is known metadata); the
   423 µs is the SUM program. SQLite/DuckDB compute both in one pass.
   The distortion is small (COUNT adds no column traffic) but it is
   there.
5. 1M rows × 8 B = 8 MB per column. Everything fits in L3-adjacent
   memory territory; nothing here tests larger-than-RAM behaviour
   (rul-sqlite has none — no spilling).

## A.1 Terrain honesty — what multiple is NORMAL for columnar vs SQLite?

Evidence, from the most to least favourable to big multiples:

| Evidence | Scale / setup | Columnar-vs-SQLite gap on scans |
|---|---|---|
| ClickBench published results, c6a.4xlarge (16 vCPU), hits table ~100M rows: sum of the 42 queries both engines finished — SQLite 12,858.8 s vs DuckDB 18.5 s; single pure scan-agg (Q3: SUM+COUNT+AVG) 405.31 s vs 0.061 s. DuckDB used all 16 threads; SQLite one. | 100M rows, 105 cols | **~695× aggregate; ~6,600× on one pure scan-agg** (~400× per-thread-normalised, ESTIMATE) — via meghraj.dev's analysis of the ClickBench result files [1]; ClickBench medians: ClickHouse 148 ms, DuckDB 348 ms hot median [2] |
| Browser engines on 500 MB TPC-H lineitem CSV (M2, Chrome): GROUP BY 8 columns — DuckDB-WASM 0.4 s vs SQLite-WASM 22 s; article's summary range for analytical SQL on large scans | ~500 MB | **~55× on that query; 10–100× as the stated range** [3] |
| Independent measured comparison, 100k rows, 2 vCPU VM, Python drivers both sides: aggregation scan (GROUP BY) SQLite 40.7 ms vs DuckDB 10.4 ms; 1,000 point lookups SQLite 9.5 ms vs DuckDB 1,185 ms | 100k rows | **~4× on aggregation; SQLite ~125× faster on point lookups** [4] |
| Abadi, Madden & Hachem, "Column-Stores vs. Row-Stores" (SIGMOD 2008), the field's reference paper: column stores "more than an order of magnitude better" than row stores on analytical workloads; gains come from storage layout **plus** executor techniques (vectorised processing, compression, late materialisation), not layout alone | warehouse benchmarks | **>10× as the textbook floor; 10–100× the commonly observed band** [5] |
| Our own DuckDB-vs-SQLite numbers, measured today on the rul-sqlite dataset (A.2) | 1M rows | **~32–46× (Q1), ~27× (Q2), ~36–84× (Q5)** |

**Calibration verdict:** a 150–230× gap over SQLite on pure
single-table scan/aggregation shapes is **inside the normal columnar
band** — above the 1M-row DuckDB-vs-SQLite gap we measured today
(~30–85×), below the 100M-row ClickBench gap (~700×). Three effects
push our number to the high end at this scale:

1. **Baseline shape.** SQLite pays full row materialisation (B-tree
   leaf pages, per-row type decoding) on every scan, and a sorter on
   Q5. This is the same effect that makes ClickBench's SQLite numbers
   so extreme.
2. **No front door.** A rul-sqlite query is a pre-built, pre-verified
   112–176-byte program invoked through a typed API. DuckDB/Polars
   pay parse + optimise + dispatch on every query (~0.5–3 ms of fixed
   cost at this scale, visible in A.2). At 1M rows that fixed cost is
   most of the remaining gap.
3. **Specialisation.** f64-only columns, integer-valued data, one
   table, no NULLs, no strings, no transactions. General engines pay
   for generality on every row.

And the honest counterweights, also measured: on **indexed point
lookups**, SQLite beats DuckDB ~27× through SQL (18 µs vs ~480 µs,
A.2) and beats every scan-shaped approach by orders of magnitude —
the nrtechstudio split (SQLite 125× faster on lookups, 4× slower on
aggregation) is the terrain map in miniature [4]. Our Q3/Q4 wins come
from giving the frame path a real index (v2) plus near-zero call
overhead, not from scan speed.

## A.2 The real competitors — measured head-to-head vs DuckDB and Polars

**Method (measured today, this VM).** DuckDB 2.0.1 CLI and Polars
2.2.0 (venv, Parquet scan) were installed locally. The dataset was
regenerated byte-identically from the `src/main.rs` splitmix64
generator (seed `0xA17_5EED_0000_0001`; replication verified: Q1 sum
5,005,159,729, Q2 10,118 / 100,677,934, Q3 1,000 / 4,972,290, Q4
6,109, Q5 16 groups — all exact vs the rul-sqlite harness). DuckDB
ran the same five queries over (a) its native in-memory table and
(b) Parquet, at `threads=1` and `threads=4`; timings are `.timer`
real-time medians (15 reps), with Q1/Q3/Q4 refined by a batch method
(200–300 repetitions per session, control-session subtracted) because
the CLI timer's 1 ms floor is too coarse at this scale. Polars ran
lazy Parquet scans at 4 and 1 threads (medians of 15). Scripts and
raw output: `~/workspace/duckdb-bench/` (`gen_csv.py`,
`bench_duckdb.py`, `batch_time.py`, `bench_polars.py`,
`duckdb_results.json`).

| Query | SQLite 3.46 | DuckDB 2.0.1 native (t1 / t4) | DuckDB Parquet (t1 / t4) | Polars 2.2.0 Parquet (t1 / t4) | rul-sqlite v3 | rul vs best DuckDB |
|---|---:|---:|---:|---:|---:|---:|
| Q1 COUNT+SUM | 66.580 ms | 2.095 / 1.450 ms | 5 / 3 ms | 3.80 / 2.27 ms | **0.423 ms** | **~3.4×** |
| Q2 filter agg | 53.698 ms | 3 / 2 ms | 6 / 3 ms | 4.46 / 2.45 ms | **0.773 ms** | **~2.6×** |
| Q3 PK range 1k rows | 0.134 ms (B-tree) | 0.703 / 0.717 ms | 4 / 4 ms | 2.46 / 2.92 ms | **0.002 ms** (index) | ~350× † |
| Q4 point lookup | 0.018 ms (prepared) | 0.482 / 0.587 ms | 3 / 4 ms | 2.35 / 2.90 ms | **0.000352 ms** (index, mixed keys) | ~1,400× † |
| Q5 GROUP BY 16 | 501.140 ms | 14 / 6 ms | 19 / 9 ms | 17.59 / 7.96 ms | **2.189 ms** (glue) | **~2.7×** |

† Overhead-dominated: DuckDB/Polars numbers for Q3/Q4 are ~entirely
per-statement cost (SQL parse/plan, or Python-API dispatch for
Polars) — the engine work is a zonemap-pruned probe. These rows prove
the frame API's fixed-cost advantage in a many-small-queries regime;
they are **not** kernel-speed comparisons and must not be quoted as
such.

Reading the table honestly:

- **On the scan shapes (Q1/Q2/Q5), rul-sqlite leads DuckDB by
  ~2.6–3.4× and Polars by ~3–5× at 1M rows.** The mechanism is
  mundane, not magical: pre-verified specialised programs + zero-copy
  slices + no front door, vs general engines' vectorised pipelines
  (DuckDB processes 2,048-tuple vectors, with dictionary execution,
  compressed segments and zonemaps — machinery that pays off at
  100M+ rows, wider tables, and string workloads we cannot run at
  all today).
- **The fixed-cost regime is the story at agent scale.** At 1M rows,
  every general engine pays ~0.5–3 ms before touching data. An agent
  issuing hundreds of small aggregations per task feels that as
  seconds; the frame path pays ~µs. As data grows toward 100M rows,
  fixed costs amortise and the comparison converges to kernel
  bandwidth and threading, where DuckDB's maturity (real SIMD,
  compression-aware execution, out-of-core) narrows the gap — **MEASURED
  (2026-12-21, #42, [`bench_compare_scale_2026-12-21.md`](bench_compare_scale_2026-12-21.md)):**
  on Apple M1 Max (`32 GiB` RAM, all engines 100% RAM-resident, exact-equality
  gated), `rul-sqlite` vs DuckDB 2.0.1 narrowed on `Q1` (`5.86×` @ 1M → `3.33×`
  @ 100M, `8.825` vs `29.401 ms`) and `Q2` (`5.13×` @ 1M → `4.33×` @ 100M,
  `8.271` vs `35.803 ms`, after fixing a pre-optimization `Q2` packing cliff
  where DuckDB **won `2.00×`** at 100M), held `~7.2×` on `Q5` (`14.436` vs
  `103.515 ms`), and **lost on peak RSS at 100M** (`2,386 MiB` vs DuckDB
  `1,833–2,196 MiB` and SQLite `1,717 MiB`). Out-of-core and wide-table
  (`30–100` cols) regimes remain untested.
- **SQLite still owns its home terrain in this very table**: indexed
  point lookup through SQL — SQLite 18 µs vs DuckDB ~480 µs. Any
  claim that columnar "replaces" SQLite is falsified by our own
  measurements.
- **ClickHouse-local** was not installed (server-grade binary,
  wrong deployment shape for this comparison); published ClickBench
  medians put it ~2.35× ahead of DuckDB at 100M rows (148 ms vs
  348 ms hot median, c6a.4xlarge) [2]. At 1M rows its per-query
  overhead would be expected in the same ms band as DuckDB's
  (ESTIMATE). It is the scale-out reference, not a competitor for
  the embedded/agent seat.

## A.3 Claim hygiene

**Defensible public wording (use this shape):**

> "On in-memory, single-table numeric scan and aggregation workloads
> over 1M rows, rul-sqlite answers pre-compiled frame queries
> 150–230× faster than SQLite 3.46 and ~3–6× faster than DuckDB 2.0
> on the same machine — with exact-equality correctness checks
> against SQLite on every query."
>
> VN: "Trên workload quét và tổng hợp số học một bảng, 1 triệu dòng,
> trong RAM, rul-sqlite trả lời các frame query đã biên dịch sẵn
> nhanh hơn SQLite 3.46 từ 150–230× và hơn DuckDB 2.0 khoảng 3–6×
> trên cùng một máy — mọi kết quả đều qua kiểm tra khớp tuyệt đối
> với SQLite."

Every qualifier in that sentence is load-bearing: *in-memory*,
*single-table*, *numeric*, *scan/aggregation*, *1M rows*,
*pre-compiled frame queries* (not SQL), *versioned baselines*,
*same machine*, *correctness-gated*.

**Misleading wording (never use):**

- "230× faster than SQLite" without the workload scope — implies a
  general replacement; falsified on point lookups, writes, joins,
  text, and anything transactional.
- "Faster than DuckDB" without "~3–6×, at 1M rows, on these shapes" —
  invites a ClickBench-scale rebuttal we would lose on several
  shapes today.
- Quoting the Q4 single-warm-key 60 ns (v2 headline) or the Q3/Q4
  ratios vs DuckDB († rows) as engine speed.
- "SQLite replacement" in any form until L1–L4 land *and* the A.4
  suites pass; today the applicable fraction of SQLite's own test
  surface is ~0% (see `docs/test_suites_2026-12-09.md`).

**Market context — where a small frame-first engine credibly sits:**

- SQLite's own docs decline the analytics contest in advance:
  "SQLite does not compete with client/server databases. SQLite
  competes with fopen()." [6] Beating SQLite at scans is beating a
  champion who isn't in the ring — fine as an internal milestone,
  weak as a market claim.
- **DuckDB owns the "SQLite for analytics" seat** and is still
  accelerating: ~39k GitHub stars and DB-Engines overall rank #42 by
  June 2026 (DuckCon 7, "State of the Duck") [7], and in December
  2026 DuckLabs announced DuckDB Scales plus managed DuckDB inside
  Amazon Athena [8]. Competing with DuckDB as a general SQL OLAP
  engine is competing with that momentum head-on.
- **The SQLite-rewrite lane is crowded and loud**: Turso's Rust
  rewrite (ex-Limbo) is pre-1.0 (v0.8.x), ships concurrent writes,
  markets itself explicitly for agentic workloads ("the shape of
  SQLite… for the next 10 years of agentic workloads" [9]), bundles
  an MCP server in its CLI, and Turso the company was acquired by
  Supabase (announced Oct 2026) [10]. They occupy the
  *SQL-compatible* end of the agent-data niche. Notably, their
  headline benchmark is writes (64 connections ≈ 9,500 TPS vs
  SQLite ≈ 1,370, company-reported for v0.8 [10]) — the OLTP axis,
  not scan analytics.
- **In-browser/in-edge data is now normal**: SQLite ships an
  official WASM build with OPFS persistence [11]; DuckDB-WASM is
  widely deployed. Our measured WASM artifact (372 KB raw /
  114 KB gzip, zero imports, Q1/Q5 at ~native speed in Node — see
  `docs/parallel_and_wasm_2026-12-09.md`) is small enough to embed
  inside a single Dynamic App or a Worker isolate, a budget class
  the general engines' multi-MB WASM builds do not target
  (qualitative context, not a measured comparison).
- **The open seat**: agents as the caller. Agents do not need SQL
  text, a query optimiser's generality, or human-facing tooling;
  they need typed, pre-verified, composable aggregate calls with
  µs-level fixed costs, over derived snapshots of app data, callable
  through MCP. That is precisely rul-sqlite's frame design and
  nobody's headline product today. The claim to build is
  *"the analytics layer agents call directly"* — with DuckDB cited
  respectfully as the general-purpose reference we benchmark
  against, not a strawman we "beat".

## A.4 Test program to harden the claim

Sequenced against the compatibility roadmap
(`docs/compatibility_roadmap.md`). Each suite is listed with what it
would actually prove — and what it would not.

| # | Test | Gate | What it proves | What it does not prove |
|---|---|---|---|---|
| 1 | **Scale & shape matrix** on synthetic data: 1M / 10M / 100M rows × narrow (3 cols) measured vs DuckDB 2.0.1 + SQLite 3.55.0 ([#42](https://github.com/AIKitLLC/rul-sqlite/issues/42), [`bench_compare_scale_2026-12-21.md`](bench_compare_scale_2026-12-21.md)); wide (30 / 100 cols) & skewed shapes remain open | none — frame-expressible today | **MEASURED (3-col uniform, 2026-12-21):** fixed-cost gap narrows from `5.1–6.3×` @ 1M to `3.3–7.2×` @ 100M (`8.3–14.4 ms` vs DuckDB `29.4–103.5 ms`; `420–2,754×` vs SQLite `3.5–39.8 s`); pre-fix `Q2` inverted to DuckDB `2.00×` win before block-packed `AmountGt`; both SQLite (`1,717 MiB`) and DuckDB (`1,833–2,196 MiB`) beat `rulite` (`2,386 MiB`) on 100M peak RSS | Wide tables (30/100 cols), out-of-core (>RAM), real-world skew |
| 2 | **ClickBench, numeric subset** (the COUNT/SUM/AVG-over-numeric-columns queries) on the real 100M-row hits dataset, bespoke numeric loader; full 43 queries later | numeric subset: none; full: **L1** (hits is string-heavy) | Standing on the public leaderboard's own dataset vs published ClickHouse/DuckDB numbers; the first externally comparable datapoint | Join/text competence (subset); anything about writes |
| 3 | **NYC taxi** real-data run (public, numeric-heavy: fares, distances, timestamps; filter + group-by shapes ≈ Q2/Q5 at 100M+ rows) | none (numeric projection) | Real distribution, real skew, real timestamps — kills the "synthetic data" objection | Text/dimension handling (vendor ids etc. need dict encoding to be interesting — pairs naturally with L1) |
| 4 | **TPC-H SF1 → SF10** | frame-level after **L2** (joins); official-style after **L3** (SQL) | Generality: join-heavy OLAP, the establishment's benchmark; expect the advantage to compress hard — that is the point of running it | That we should optimise for TPC-H; it is a credibility instrument, not a target |
| 5 | **GitHub Archive events** (JSON event stream → materialised columns) | **L1** (text dict) | The Studio-shaped workload end-to-end: JSON docs in, columnar analytics out — doubles as the Part B pilot's public twin | OLTP anything |
| 6 | **TPC-DS** | post-**L3** | Completeness theatre; run last, if ever | Much — 99 queries of SQL surface we deliberately subset |

**Top 3 to run next:** (1) the scale & shape matrix vs DuckDB —
cheapest, and it directly stress-tests the A.2 verdict where it is
most likely to break; (2) the ClickBench numeric subset — first
externally anchored number; (3) NYC taxi — first real-data number.
TPC-H waits for L2 by design; quoting any TPC-H ambition before
then would repeat the claim-hygiene mistakes A.3 warns against.

---

# Part B — Applying rul-sqlite to AI Kit Studio

## B.0 Governing rule for every application below

**rul-sqlite is a derived, rebuildable analytics accelerator —
never the source of truth.** Studio's source of truth stays where it
is today: Dynamic App doc stores / D1 (SQLite) in lumilink-be on
Cloudflare Workers. Every candidate below materialises a columnar
snapshot *from* that truth, serves frame queries over it, and can
be discarded and rebuilt at any time. This rule is what makes the
engine's current limits (no persistence until L4, no SQL until L3,
single-writer-per-table) safe to deploy around: the worst case is a
stale snapshot, never lost data.

Scoring: Impact / Effort / Fit on 1–5 (Effort 5 = hardest).
Priority = Impact + Fit − Effort. Scores are judgement calls by
this report; mechanisms are specified so Tony can re-score.

## B.1 Candidates

| # | Candidate | I | E | F | Priority |
|---|---|---:|---:|---:|---:|
| C1 | Analytics accelerator for Dynamic App collections, served via per-app dynamic MCP (#7950) | 5 | 4 | 5 | **6** |
| C4 | Fleet / agent telemetry store on each Fleet computer | 3 | 2 | 5 | **6** |
| C2 | Studio platform analytics (usage events, ARCADE, PR/CI metrics, opportunity data) | 3 | 2 | 5 | **6** |
| C3 | WASM build inside Dynamic Apps — client-side analytics in the browser | 4 | 3 | 4 | 5 |
| C5 | Edge pre-aggregation for the public catalog (#7897) | 3 | 3 | 4 | 4 |

Tie-break for the three 6s: C1 is the only candidate that is a
*product* feature (other people's agents, other people's apps); C4
and C2 are internal dogfood. Recommended order: **C4/C2 first as
cheap dogfood to harden the materialiser, C1 as the flagship
pilot**, C3/C5 reusing C1's machinery.

### C1 — Dynamic App collections analytics via dynamic MCP (#7950)

*Mechanism.* A Dynamic App collection is a set of JSON docs (≤64 KB
each, LP-17) in the app doc store. Today, an agent answering "total
revenue by service this month" through the app's MCP must page the
docs out and aggregate in-context: N tool calls, the full payload in
the model's context, arithmetic done by the LLM. The accelerator
inserts a **materialiser** (the single writer for the collection's
columnar table, per the L4 write model): on doc write — or on a
short polling tail over `updated_at` — it projects each doc's
declared fields into columns (numbers → f64 columns; strings →
dictionary codes, the L1 design; timestamps → f64 epoch seconds).
The #7950 tool generator, which already derives MCP tools from the
collection schema, additionally emits an `aggregate_<collection>`
tool — `{filters:[{field,op,value}], group_by, measures:[count,
sum(f), avg(f)…]}` — which compiles to the existing frame shapes
(FilterAgg / GroupAgg / SumAll, dict-equality for strings). Fields
not materialised return `UNSUPPORTED` (the roadmap rule), never a
silent slow fallback. Agents get one tool call, exact arithmetic,
and no payload in context.

*Why it fits:* app data is append-mostly and read-heavy; the
materialiser *is* the single writer; the callers are agents, i.e.
the frame API's native audience; aggregates over app collections
are exactly Q2/Q5 shapes. Integration sketch and pilot: B.2.

### C4 — Fleet / agent telemetry store (per Fleet computer)

*Mechanism.* Each Fleet computer (e.g. "Rumi Muse VM") runs agents
that emit telemetry: tool calls, latencies, token counts, task
outcomes, costs. Today that is log files and grep. A small local
daemon appends events to per-table columnar snapshots (one writer —
the daemon — per table: `tool_calls`, `task_runs`, `llm_usage`),
and agents query their own history through frames: "cost by model
today", "p95 latency by tool this week", "failure rate by task
type". RAM-resident, no network, no SQL string-building by agents.

*Why it fits:* the purest fit of all five — single machine, single
writer, numeric, agent caller. Strategic bonus: Turso is publicly
pitching per-agent databases [9][10]; this is our working
counter-artefact on the analytics side. Impact is capped at 3
because the current alternative works, just slowly.

### C2 — Studio platform analytics

*Mechanism.* Usage events, ARCADE scores, PR/CI metrics from
lumilink-be/lumilink-fe, and opportunity-tracker data are exported
from D1/Sheets on a schedule into append-only columnar tables
(single ingester = single writer per table) on a Fleet computer;
internal dashboards and agent briefings query frames instead of
SQL against production D1.

*Why it fits / honest limit:* shapes are textbook (append-mostly,
numeric, time-series). But today's volumes are small and D1/SQLite
answers these queries fine — Impact 3 is dogfooding value and a
proving ground for the materialiser, not a performance rescue.
Saying so plainly matters for credibility of the whole program.

### C3 — WASM in Dynamic Apps (browser-side analytics)

*Mechanism.* The WASM build is **proven, not hypothetical**
(`docs/parallel_and_wasm_2026-12-09.md`): a 372 KB raw / 114 KB
gzip zero-import module runs Q1/Q5 at ~native speed in Node 24,
after an ~82-line cfg patch to rul's Tier-0 layer (kernel untouched;
`Instant` shim required). A Dynamic App ships a versioned column
snapshot of its (materialised) collection data to the browser; the
app's own dashboard widgets aggregate locally — offline-capable,
zero server query cost, data never leaves the device.

*Dependencies / remaining work (from the spike):* wasm-bindgen API
+ TypeScript types (M), in-memory column loading from fetched
snapshots (M), hosting inside a Dynamic App (M); browser threads
(Web Workers + SharedArrayBuffer + COOP/COEP) optional (M–L) —
single-thread is already ~native. Fit is 4, not 5: it depends on
C1's materialiser to turn docs into columns, and browser memory
caps practical snapshots (tens of MB, not GB).

### C5 — Edge pre-aggregation for the public catalog (#7897)

*Mechanism.* The no-auth public catalog (skills/templates/agents
with ratings) is read-heavy and aggregate-shaped: counts by
category, top-rated lists, rating histograms. Pre-aggregate from
the catalog's source data into columnar snapshots; serve the
aggregate endpoints from the WASM module inside the Worker isolate
(columns loaded from an R2 snapshot), keeping D1 out of the public
read path entirely.

*Why scored lower:* real fit, but the catalog is still blocked on
seed content (prod has 0 public skills — see issue #7897), so the
accelerator would have nothing to accelerate yet. Revisit after
seeding; reuses C1's materialiser + C3's WASM hosting.

## B.2 Top candidate (C1) — integration sketch & pilot

**Where it runs.** Cloudflare Workers cannot run native Rust
binaries, so there are two honest options, in sequence:

- *Phase 1 (pilot): sidecar.* The engine runs as a small native
  service on a Fleet computer. lumilink-be's dynamic MCP endpoint
  for the app (#7950) proxies the generated `aggregate_*` tools to
  the sidecar over HTTPS. Snapshots live in the sidecar's RAM,
  rebuilt from the doc store on boot and kept current by the
  materialiser. This keeps the pilot debuggable and off the
  Worker's 128 MB isolate memory budget while volumes are small.
- *Phase 2 (product): WASM in the Worker.* The proven WASM module
  is embedded in the Worker; per-app column snapshots (KBs–MBs for
  realistic app collections) are stored in R2, versioned by commit
  epoch, and loaded into the isolate on version change. No sidecar,
  no extra hop, scales with Workers. The Phase-1 frame/MCP contract
  is identical — only the hosting moves.

**Data flow.**

```
agent ──MCP──▶ lumilink-be (Worker) ──▶ dynamic MCP tools (#7950)
                                            │ aggregate_* tools
                                            ▼
                              rul-sqlite (sidecar → WASM in Worker)
                                            ▲ snapshots (versioned)
app writes ──▶ doc store / D1 (SOURCE OF TRUTH) ──▶ materialiser
               (single writer per collection table; projects
                numeric fields → f64 cols, strings → dict codes)
```

**Frame schema from collection schema.** #7950 already generates
tools from each collection's JSON Schema. The extension is
mechanical: fields typed `number`/`integer` in the schema become
f64 columns; `string` fields with an `enum` (or low observed
cardinality) become dictionary-code columns; `created_at`-style
timestamps become f64 epoch columns. The generated
`aggregate_<collection>` tool's parameter schema is derived from
the same field list, so an app developer does nothing new — the
tool appears when the collection is materialised, and the app's
access/consent rules from #7730 gate it like every other generated
tool.

**Pilot: the booking app (per #7950).** Materialise the bookings
collection — fields: `status` (dict), `service_id` (dict),
`price_cents` (numeric), `duration_min` (numeric), `created_at`
(numeric). Pilot questions: revenue by service by month; bookings
by status; average duration by service. Money stays in integer
cents, so f64 sums are exact — the same trick the benchmark uses.

**Success criteria (all measurable, estimates labelled):**

1. *Correctness:* aggregate results exactly equal to a brute-force
   oracle that aggregates the raw docs, over the full pilot corpus
   (the project's standing exact-equality gate).
2. *Latency:* p95 end-to-end for an `aggregate_*` call < 300 ms at
   100k docs. Engine time at that scale is an ESTIMATE from the
   measured shapes (Q2/Q5 at 100k rows ≈ 0.1–0.3 ms) — the budget
   is nearly all MCP/HTTP overhead, which is the point: the
   baseline to beat is the doc-paging path, measured on the same
   corpus during the pilot (expected: tens of tool calls and
   seconds of wall time; to be measured, not asserted).
3. *Agent cost:* tokens consumed per analytics question down
   ≥10× vs the doc-paging baseline (ESTIMATE — follows from
   removing doc payloads from context; measure on the pilot's
   question set).
4. *Freshness:* materialisation lag from doc write to queryable
   snapshot < 5 s (a polling-interval choice in Phase 1; a
   write-path hook removes the lag in Phase 2).

## B.3 What NOT to use it for

- **OLTP source of truth** (accounts, billing, permissions, booking
  state itself): needs transactions, durability, and multi-writer
  semantics that are roadmap items (L4), not shipped features. D1 /
  SQLite is the right tool there — this is SQLite's home terrain,
  and A.2's own table shows it winning there.
- **Multi-writer collaborative state** (real-time co-editing, chat,
  presence): excluded by the write model by design, not by
  temporary limitation.
- **Anything that needs SQL today** — human ad-hoc BI, existing
  SQL tooling, partner integrations: no parser until L3. The
  correct recommendation for that seat today is DuckDB, and saying
  so costs us nothing.
- **Larger-than-RAM data or out-of-core joins/sorts:** no spilling
  exists; that is DuckDB/ClickHouse terrain.
- **The only copy of anything.** No WAL/durability story exists
  yet. Every deployment above holds *derived* snapshots under the
  B.0 rule; if a use case cannot tolerate "rebuild from source",
  it is disqualified until L4 lands and is proven.

## B.4 Suggested sequence

1. **C4 + C2 dogfood** (cheap, immediate): one Fleet computer's
   telemetry + the platform-analytics export. Hardens the
   materialiser and the snapshot/version machinery against real
   data with zero product risk.
2. **A.4 test #1 (scale & shape matrix)** in parallel — it prices
   the risk in every ESTIMATE above.
3. **C1 pilot on the booking app** under #7950, against the B.2
   success criteria; Phase 2 (WASM in Worker) only after the pilot
   passes.
4. **C3** for one Dynamic App dashboard; **C5** after the catalog
   is seeded. L1 (dictionary TEXT) lands with C1's materialiser —
   it is the same code — which also unlocks A.4 tests #2/#5.

---

## Appendix — today's head-to-head methodology (measured)

- DuckDB 2.0.1 (official CLI, `~/.duckdb/cli/latest`), Polars 2.2.0
  (pip venv). Dataset regenerated from the `src/main.rs` splitmix64
  generator; replication verified by exact result equality on all
  five queries (values in A.2 method note).
- DuckDB configs: native in-memory table (id BIGINT, category
  INTEGER, amount DOUBLE — matching the SQLite schema's REAL
  amount) and Parquet (6.77 MB file, DuckDB-exported). `.timer`
  medians of 15 reps (first 2 dropped); Q1/Q3/Q4 refined by batch
  timing (200–300 reps/session, control session subtracted) and
  reported from the batch method. Parquet/native Q2/Q5 from
  `.timer` medians (ms resolution is adequate at 2–19 ms).
- Polars: lazy `scan_parquet`, medians of 15 after 3 warmups;
  numbers include Python-API dispatch (~ms at this scale) and are
  labelled as through-the-API costs, like DuckDB's SQL costs.
- Caveats: this VM is shared and throttled (~1.5 effective vCPUs);
  DuckDB `threads=4` gains are therefore understated vs a dedicated
  4-core box. All ratios should be re-based by A.4 test #1 before
  any external use.

## Sources

1. ClickBench result-file analysis (SQLite vs DuckDB, c6a.4xlarge):
   https://meghraj.dev/posts/duckdb-vs-sqlite-row-store-vs-column-store-when-to-use-which
2. ClickBench leaderboard summary (ClickHouse/DuckDB medians):
   https://clickhouse.com/resources/engineering/fastest-olap-databases
3. Browser-engine benchmark (DuckDB-WASM vs SQLite-WASM, TPC-H):
   https://www.zro7.com/blog/sqlite-vs-duckdb-vs-postgres-browser/
4. Independent measured DuckDB vs SQLite split (100k rows):
   https://nrtechstudio.com/benchmarks/duckdb-vs-sqlite/
5. Abadi, Madden & Hachem, SIGMOD 2008:
   https://15721.courses.cs.cmu.edu/spring2020/papers/08-storage/p967-abadi.pdf
6. SQLite, "Appropriate Uses" (competes with fopen()):
   https://github.com/jlevy/practical-prose/blob/HEAD/example-texts/sqlite-appropriate-uses.md
   (mirror of https://www.sqlite.org/whentouse.html)
7. DuckCon 7, "State of the Duck" (adoption: ~39k stars, DB-Engines #42, Jun 2026):
   https://blobs.duckdb.org/events/duckcon7/hannes-muehleisen-mark-raasveldt-duckcon7-state-of-the-duck.pdf
8. DuckDB 2.0.1 LTS / Scales / Athena announcement coverage:
   https://codebumble.net/insights/duckdb-2-0-1-lts-scales-sirius-gpu
9. Turso, "We are a year into rewriting SQLite":
   https://turso.tech/blog/we-are-a-year-into-rewriting-sqlite
10. Turso status, benchmarks, Supabase acquisition:
    https://cloudparts.dev/technologies/turso/
11. Official SQLite WASM + OPFS (Chrome Developers):
    https://developer.chrome.google.cn/blog/sqlite-wasm-in-the-browser-backed-by-the-origin-private-file-system?hl=en&authuser=6
12. ClickBench context, DuckDB open-source #1 on hot runs (Oct 2025):
    https://motherduck.com/learn/fastest-olap-databases-compared/
