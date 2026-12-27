# Integration paths with AI Kit products — map, prototype, measured verdict

2026-12-09. Companion to `docs/market_and_studio_application_2026-12-09.md`
(which scored the Studio candidates); this doc maps **all** realistic
integration paths, then **prototypes the #1 path and measures it**
(`integrations/booking-pilot/`). Governing rule throughout:
**rul-sqlite holds derived, rebuildable snapshots only — D1 / the
doc store stays the source of truth.** Scores: Impact / Effort / Fit
(1–5), Priority = I + F − E (same convention as the market report).

## Part 1 — Integration map

| # | Path | Data flow | Host | I/E/F | Priority |
|---|---|---|---|---|---|
| 1 | **Dynamic App collection analytics via per-app dynamic MCP** (lumilink-be #7950) | App doc store (LP-17 JSON docs) → materialiser (single writer per collection table; numbers→f64, strings→dict codes, timestamps→epoch, + generated columns) → frame queries → `aggregate_<collection>` MCP tool → agents | Phase 1 sidecar on a Fleet computer; Phase 2 WASM inside the Worker | 5/4/5 | **6** |
| 2 | **Fleet / agent telemetry store** (per Fleet computer) | Agent daemon appends tool-call / latency / token / outcome events → per-table column snapshots (one writer) → agents query own history by frames | Fleet native | 3/2/5 | 6 |
| 3 | **Studio platform analytics** (usage events, ARCADE, PR/CI metrics) | Scheduled export from D1 → append-only column tables → dashboards/briefings query frames, prod D1 untouched | Fleet sidecar | 3/2/5 | 6 |
| 4 | **Business-data snapshots from Google Sheets** (Ops Board, CFO Ledger, trackers) | Sheets export (scheduled/manual) → materialise tabs into columns → agents answer revenue-by-channel / deadline / pipeline questions from aggregates instead of pulling whole tabs into context | Fleet native | 3/2/4 | 5 |
| 5 | **Browser WASM analytics inside Dynamic Apps** (C3) | Materialised collection snapshot (versioned) shipped to the browser → app dashboard widgets aggregate locally via the WASM module; offline, zero server query cost | Browser WASM | 4/3/4 | 5 |
| 6 | **nexus-crm reporting snapshots** | D1 export (read-only) → columns → pipeline/revenue reporting frames. CRM OLTP stays in D1 — only derived reporting crosses over | Fleet sidecar | 3/3/4 | 4 |
| 7 | **Public catalog pre-aggregation** (#7897) | Catalog source data → column snapshots in R2 → aggregate endpoints served by WASM in the Worker; D1 leaves the public read path | Worker WASM | 3/3/4 | 4 — **blocked**: catalog still has 0 public skills seeded |
| 8 | Grok Bot / Slack digest aggregation | Monitoring events → aggregate before digest composition | Fleet native | 2/3/3 | 2 — **deferred (weak fit)** |
| — | AGUL dynamic-app runtime | Not a separate path: AGUL-generated apps *are* Dynamic Apps — their agent-facing analytics is path 1, their in-app analytics is path 5 | — | — | folded into 1/5 |
| — | NEBULA / 3D WASM products | — | — | — | **REJECTED** |

**Why the weak fits are weak, plainly:**

- *Slack/Grok digests (#8):* the digest bottleneck is **data
  collection** (Slack is monitored indirectly via Gmail/Drive; there
  is no direct Slack API) — not aggregation compute. The engine would
  only speed the last mile of a pipeline whose cost sits elsewhere.
- *NEBULA (#rejected):* the 3D pipeline is procedural particle
  rendering; it has **no tabular query workload**. The only
  contrived hook (FPS/render telemetry) is already path 2. No real
  data path exists — do not force one.
- *nexus-crm (#6) is deliberately read-only:* CRM state is OLTP and
  multi-writer — exactly what rul-sqlite must not own today. Only
  exported, rebuildable reporting snapshots qualify.

**Ranking:** 1 (flagship — the only path that is a *product* feature
for other people's agents/apps, and the one measured below) → 2/3
(cheap dogfood that hardens the materialiser) → 4 → 5 → 6 → 7
(blocked on seeding) → 8 deferred; AGUL folded; NEBULA rejected.

**Measurable hypothesis for #1 (tested in Part 2):** today an agent
answering an analytics question over an app collection must page the
docs out (collection size ÷ page size tool calls), pull the full JSON
payload into context, and do arithmetic in-context. The integrated
path should cut **calls by ~1,000×**, **payload/tokens by
~10³–10⁵×**, and **latency by ~10²×** at 100k docs — if the measured
numbers land far below that, the path is marginal and should be
re-scored.

## Part 2 — Prototype: booking-app collection analytics (path 1)

Prototype: `integrations/booking-pilot/bench.mjs` (Node 24, this VM).
Raw results: `integrations/booking-pilot/results_2026-12-09.json`.

**Corpus.** 100,000 booking docs (deterministic splitmix64 generator),
JSONL on disk = the LP-17 doc-store shape:
`{id, service (8 values), status (completed/cancelled/pending/no_show),
amount_cents, duration_min, created_at (epoch, spread over 2026)}`.
File size **11,497,068 bytes**. Money is integer cents → all sums
exact in f64.

**Baseline (today's agent path).** For *each* question the agent
pages the whole collection at 100 docs/call (**1,000 calls**), parses
every JSON doc, aggregates in JS. Latency = median of 3 full passes.
Bytes = the full JSONL payload per question; token proxy =
bytes/4 (**ESTIMATE** — a proxy for what the payload would cost in an
LLM context, not a tokenizer count).

**Integrated path.** A materialiser pass (single writer) projects
the docs once into 9 columns: numbers→f64, `service`/`status`→
dictionary codes, `created_at`→epoch f64, plus generated columns
`month`, `svcMonth = service*12 + month` (composite group key), and
`amount_completed` (amount if completed else 0 — the standard
generated-column trick that turns "revenue by service by month" into
one group-by frame). Columns load into the **pkg-node WASM build**
(the production shape for Workers/browser), PK index on `id`.
Questions are single frame calls; latency = median of 20.

**Questions.** Q1 revenue by service by month (completed only);
Q2 bookings by status; Q3 average `amount_cents` for
status=completed.

### Measured results

| Metric | Q1 | Q2 | Q3 |
|---|---|---|---|
| Baseline latency (paged JSON, median of 3) | 108.37 ms | 75.71 ms | 73.95 ms |
| Integrated latency (1 frame call, median of 20) | 0.228 ms | 0.430 ms | 1.292 ms |
| **Latency improvement** | **~475×** | **~176×** | **~57×** |
| Baseline tool calls | 1,000 | 1,000 | 1,000 |
| Integrated tool calls | 1 | 1 | 1 |
| Baseline bytes into agent context | 11,497,068 | 11,497,068 | 11,497,068 |
| Integrated bytes returned | 1,817 | 67 | 56 |
| **Payload reduction** | **~6,300×** | **~171,600×** | **~205,300×** |
| Token proxy (bytes/4, ESTIMATE) | 2,874,267 → ~454 | 2,874,267 → ~17 | 2,874,267 → ~14 |

Repeat runs put integrated Q3 at 0.79–1.29 ms (it pays the per-call
program build+verify cost — the headroom the F8 plan cache, issue
#8, removes) and materialisation at 116–240 ms. Baseline latencies
varied 74–116 ms across runs. Multiples above use the committed run
and are conservative within those ranges.

**Correctness gate:** all three answers are **exact-equal** between
the two paths (integer cents; Q3 compared on count, sum, and the
derived average). The bench exits non-zero on any mismatch.

**One-time cost & break-even.** Materialisation (parse + project +
load + index) = **116–240 ms once per snapshot** for 100k docs. Each
question then saves ~73–108 ms of latency versus the baseline pass,
so the latency break-even is **~2–4 questions**. On the agent-facing
metrics there is no break-even to wait for: the *first* question
already avoids 999 calls and ~2.87M proxy tokens. In production the
materialiser is incremental (append per doc write), so the one-time
cost is a boot/rebuild cost, not a per-question tax.

### Verdict

**The improvement is STRONG — order-of-magnitude or better on every
agent-facing metric:** calls 1,000→1 per question, payload
~6,300×–205,000× smaller, latency ~57×–475× faster, at 100k docs —
and the gap *widens* with collection size (baseline scales linearly
in docs and payload; frame latency scales in columns touched, and
the returned payload stays the size of the answer). This confirms
the market report's C1 scoring with measurements, not estimates:
the doc-paging path is not a slower version of the same thing, it is
a different cost regime — the payload *is* the cost for agents.

Caveats, plainly: the baseline is a local simulation (in-process
paging, no network/MCP round-trips — real doc-tool calls would make
the baseline *worse*, so these multiples are lower bounds on the
call/latency side); the token figure is a bytes/4 proxy; and the
prototype materialiser is a full rebuild — incremental append is
designed (L4 epoch model) but not yet built.

## Part 3 — Workers hosting path (refreshed 2026-12-27, issue #80; local workerd only)

The Phase-2 host for path 1 is the same WASM module inside a
Cloudflare Worker (`wasm/examples/workers/`). Re-verified **2026-12-27**
on Apple M1 Max (macOS arm64, Node `v24.19.0`) against `main` @ `d1a1b47`
with **`rul-sqlite-wasm 0.5.0`**, **`wasm-bindgen 0.2.130`**
(`+simd128`, `rul v1.3.3` @ `e63c76b5`), and **`wrangler 4.170.0`**:

- Core web binary (`pkg-web/rul_sqlite_wasm_bg.wasm`): **381,390 B raw /
  127,698 B gzip-9** (passes `wasm/check_size.py`: 419,000 / 133,000 max).
- `wrangler deploy --dry-run`: **393.24 KiB raw / 131.27 KiB gzip** total
  upload (vs 408.92 KiB raw / 130.19 KiB gzip on 2026-12-09 with
  wrangler 4.172.1: raw `-15.68 KiB`, gzip `+1.08 KiB`).
- `wrangler dev --local` (local `workerd`) served all routes on the 100k
  deterministic LCG demo table with **exact equality** vs a Node JS
  reference: `GET /` (`rows: 100000`, `sumAmount: 500595222`,
  `filterGt9900: { count: 1069, sum: 10637528 }`, `buildMs: 4`),
  `GET /point?id=42000` (`amount: 2806`, `buildMs: 5`),
  `GET /point?id=999999` (`amount: null`, `buildMs: 4`), and
  `GET /groupby` (16 keys, `sum(counts): 100000`, `sum(sums): 500595222`).

**Historical 2026-12-09 Node 1M-row note (not re-run here — see #65):**
warm frame timings in Node at 1M rows were Q1 0.814 ms and Q5 group-by
3.338 ms, with a 16.5 ms cold first call before the F8 plan cache.

**Scope:** verification is **local-workerd only**. No live Cloudflare
deploy was attempted (no Cloudflare account access authorised) — the
hosting risk for path 1 Phase 2 remains *deployment*, not local
bundling or correctness.

## Part 4 — Sheets snapshot example (path 4, issue #85, 2026-12-18)

Runnable example: `integrations/sheets-snapshot/` — a synthetic
business-sheet-shaped table (2,400 rows, fixed-seed LCG, integer
cents; no real business data) materialised into rulite and SQLite,
with the sheet's 5 standard questions (revenue by channel, monthly
trend, overdue pipeline by region, orders by region, pending due
≤15 days by channel) answered on both engines.

**Correctness gate:** 5/5 answers **exact-equal** (ordered
comparison). Medians of 15 on the shared sandbox VM put rulite at
0.24–0.43 ms vs SQLite 0.29–0.59 ms per question at this size —
recorded in `integrations/sheets-snapshot/results_2026-12-18.json`
with machine scope; the point of the example is the workflow
(materialise once, answer by frame), not a speed claim at 2.4k rows.

## Part 5 — CRM snapshot example (path 6, issue #86, 2026-12-18)

Runnable example: `integrations/crm-snapshot/` — a synthetic
nexus-crm-shaped reporting projection (3,000 deal rows, fixed-seed
LCG, integer cents; no real CRM data) built from a source-shaped
SQLite database and materialised into rulite. The source database
is re-opened `SQLITE_OPEN_READ_ONLY` as the oracle, and the example
asserts its file hash is unchanged after the run — the projection
is provably read-only. The 6 standard reporting questions (won
revenue by segment/region, open pipeline by stage, monthly won
trend, deal volume by segment, overdue open deals by region) are
answered on both engines.

**Correctness gate:** 6/6 answers **exact-equal** (ordered
comparison). One finding worth recording: the open-pipeline
question is written `stage != 'won' AND stage != 'lost'` because
the L3 subset composes WHERE with AND only (no OR). Medians of 15
on the shared sandbox VM put rulite at 0.30–0.81 ms vs SQLite
0.40–1.07 ms per question at this size — recorded in
`integrations/crm-snapshot/results_2026-12-18.json` with machine
scope; the point of the example is the read-only projection
workflow, not a speed claim at 3k rows.

## Part 6 — Fleet telemetry example (path 2, issue #84, 2026-12-18)

Runnable example: `integrations/fleet-telemetry/` — the first
integration example on **real** data: an anonymised extract of the
759 completed GitHub Actions runs of this repo itself
(2026-12-09 → 2026-12-18, via `gh run list`), keeping only
workflow, event, conclusion, whole-second duration, start date and
start hour; run id, actor, head SHA, branch and URL were stripped
before commit (regenerate with the crate's `extract.sh`). The
extract is materialised into rulite and a SQLite oracle, and the 6
standard fleet questions (duration by workflow, runs by
conclusion, failures by workflow, duration by event, runs by day,
slow runs ≥ 300 s by workflow) are answered on both engines.

**Correctness gate:** 6/6 answers **exact-equal** (ordered
comparison). Medians of 15 on the shared sandbox VM put rulite at
0.04–0.17 ms vs SQLite 0.05–0.20 ms per question — and SQLite won
Q3 (failed runs by workflow, 0.051 vs 0.057 ms), recorded in
`integrations/fleet-telemetry/results_2026-12-18.json` with
machine scope. At 759 rows per-query setup dominates; the point
of the example is that a real fleet extract now flows through the
materialise-once/answer-by-frame workflow with an equality proof,
not a speed claim.

## Recommended next integration step

1. **Specify path 1 into lumilink-be #7950**: the
   `aggregate_<collection>` tool contract proven here (filters →
   filter frames, group_by → group-by frames incl. composite keys,
   measures count/sum/avg; unmaterialised fields → `UNSUPPORTED`),
   Phase-1 hosting = sidecar on a Fleet computer, booking app as
   pilot, success criteria = the Part-2 metrics re-measured on the
   real collection.
2. **Dogfood path 2 (Fleet telemetry) in parallel** — cheapest way
   to harden the materialiser + incremental append before the pilot.
3. Land **F8 (plan cache)** early: it is the measured headroom on
   every filter-frame call (Q3 above) in both native and WASM paths.
