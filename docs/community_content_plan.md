# Community content plan — articles that carry only verified claims

Status: **PLAN ONLY.** Nothing in this document is published, and
nothing gets published from it without (a) Tony's explicit GO for that
specific article and (b) a final claim re-verification run (below)
immediately before posting. The plan exists so that when a milestone
lands, the writing is ready — and so the accuracy rules are written
down before anyone is excited about a headline.

## The global accuracy checklist (applies to EVERY article)

1. **Every number is scoped at the point of use**: dataset size/shape,
   machine class, engine versions, and a link to the bench_compare doc
   that produced it. No bare "× faster" anywhere — not in titles, not
   in social copy, not in charts.
2. **The shared-VM caveat is disclosed** in every article that quotes
   our numbers: measurements were made on a shared VM (~1.5 effective
   vCPUs, AMD EPYC 9D25); absolutes move ±20–50% between runs; ratios
   are within-run comparisons.
3. **† rows stay †.** Q3/Q4 (overhead-dominated) may be shown only with
   their caveat: they measure fixed per-statement cost, not kernel
   speed.
4. **Losses are printed next to wins.** SQLite wins on generality,
   `.db` compatibility, tooling and maturity; DuckDB/Polars are
   expected to narrow or reverse the gap at 100M rows / wide tables /
   string-heavy shapes (estimate until the scale-matrix issue in the
   pool is measured). ANN does not exist yet — vector search is exact
   brute force, 9.86 q/s at 1M×128, and articles must say so.
5. **Upstream rul's own numbers are cited as self-reported** (51.53
   GB/s "logical" bandwidth, 1.24× vs hand-written C single-core) —
   never as verified by this project; what this project verified is
   listed in the README verdict section.
6. **Retired figures never come back**: the "80 ns / ~150×" Q4 headline
   (repeated warm key) is dead; the publishable form is the mixed-key
   diagnostic (0.334 µs, ~48× vs SQLite prepared).
7. **Final claim re-verification run**: before posting, re-run
   `scripts/bench_compare/run_bench_compare.py`, confirm the article's
   numbers match the fresh doc within the variance band, and link that
   doc in the article. If a number moved materially, the article is
   edited or the post waits.

## Claim sets (the only numbers any article may use)

- **Set A — core bench** (`docs/bench_compare_2026-12-10_phase6-f2.md`, 1M rows,
  shared VM): Q1 0.399 ms (~150× SQLite, ~2.5× best competitor),
  Q2 0.831 ms (~62× / ~2.4×), Q5 1.23 ms (~347× / ~4.1×);
  Q3 2 µs †, Q4-diag 0.334 µs †.
- **Set B — parity & safety** (roadmap coverage table): SQL subset
  228/228 statements exact vs SQLite + 24/24 UNSUPPORTED; kill -9
  mid-commit 20/20 (store), 20/20 (compressed), 12/12 (with maintained
  aggregates).
- **Set C — storage** (F1): events columns at 0.27–25.24% of raw size;
  query cost 1.00–1.08× vs uncompressed.
- **Set D — vectors** (F2 exact stage): exact NearestK identical to
  reference brute force at 100k×128 (gated) and 1M×128; 9.86 q/s L2 /
  8.44 q/s cosine at 1M×128; ANN not built (bar: recall@10 ≥0.95 at
  ≥49.3 q/s, issue #9).
- **Set E — integration** (`docs/integrations_2026-12-09.md`): booking
  pilot, 100k docs — agent questions answered with ~57–475× lower
  latency and ~6,300–205,300× fewer bytes into context vs paging a
  document API; baseline is a local simulation without network
  round-trips, so the multiples are lower bounds (the article must
  carry this caveat verbatim in substance).

## Per-platform plan

### 1. Show HN — “Show HN: rulite — a frame-first columnar engine on a verified agent IR, benchmarked honestly against SQLite/DuckDB”
- **Angle**: the honesty is the story — exact-equality gates, scoped
  claims, published losses, retired headlines.
- **Claim set**: A + B. Link the Pages site and bench_compare doc in
  the first comment.
- **Outline**: what a frame is (16 bytes, no SQL parse) → the table →
  what SQLite still wins → what rul couldn't express (upstream gaps,
  Discussion #68) → how to re-run everything.
- **Sequencing**: FIRST external post, and only after the community
  program's first batch is visible on GitHub (issues + CONTRIBUTING),
  so arrivals find work to pick up.
- **Checklist**: global + title contains no unscoped multiplier.

### 2. dev.to — long-form technical series (3 posts)
- **Post 1** = the appendix outline below (the flagship deep-dive).
- **Post 2**: “Killing our own headline: how a 150× claim became 48×,
  and why the repo is better for it” — the Q4 80 ns → mixed-key
  diagnostic story; claim sets A + the perf-audit history.
- **Post 3**: “Single writer per table: the L4 write model, and the
  kill -9 test that guards it” — claim set B; epoch commits, lock
  ordering, FK-at-commit; what was deliberately not built (rollback
  API, `.db` compat).
- **Sequencing**: Post 1 with/just after Show HN; Posts 2–3 spaced
  ≥1 week apart, each re-verified before posting.

### 3. Hashnode — mirror of the dev.to series
- Same text, canonical link to dev.to; claim checklist identical.
  Sequencing: mirror 2–3 days after each dev.to post.

### 4. Medium — one condensed narrative
- **Angle**: “What we learned rebuilding SQLite's analytics path from
  first principles” — the v1 losses (SQLite won point lookups 107×)
  through the parity program; claim sets A + B, written for a broader
  engineering audience, all caveats intact.
- **Sequencing**: after dev.to Post 1 has survived community scrutiny
  (comments are the review round).

### 5. Lobsters — the flagship deep-dive, database/systems tag
- Same outline as the appendix; Lobsters' audience will audit the
  methodology first — lead with the exact-equality gate and the
  variance disclosure. Sequencing: with Show HN or one week after.

### 6. r/rust — implementation-focused post
- **Angle**: workspace architecture (10 small crates, 0 cycles, the
  one-crate-depends-on-rul rule), the ~82-line WASM patch to upstream
  rul, `target-cpu=native` as a 2× footgun (the Q2 “regression” that
  was a build flag).
- **Claim set**: A (methodology emphasis) + module/ARCADE doc.
- **Sequencing**: after the first ANN or scale-matrix result lands, so
  the post can link fresh community-visible work.

### 7. This Week in Rust / Rust Bytes — project-of-the-week style note
- **Angle**: 3–4 sentence submission: what it is, the honest-bench
  protocol as the interesting artefact, link to Pages + the community
  master issue.
- **Claim set**: one scoped sentence from Set A only.
- **Sequencing**: any week after Show HN; resubmission not more than
  once per major milestone.

### 8. Console.dev — tool listing / newsletter pitch
- **Angle**: rulite as an agent-facing analytics tool (frame API, MCP
  aggregate-tool example from the booking pilot); claim set E with its
  lower-bound caveat.
- **Sequencing**: after the “rulite as MCP aggregate tool” ecosystem
  example (batch 1) is merged and runnable.

### 9. Hacker News (non-Show front-page submission of the flagship article)
- Only if the dev.to/Lobsters version draws sustained technical
  discussion; same text, no new claims. Sequencing: opportunistic,
  Tony's GO required separately.

## Milestone → article sequencing summary

| Milestone | Unlocks |
|---|---|
| Community program live (master issue + batch 1 + CONTRIBUTING) | Show HN, dev.to Post 1, Lobsters, TWiR note |
| Batch-1 claim-verification result posted (independent machine) | dev.to Post 2 (the honesty story, now with outside evidence) |
| ANN stage (issue #9) or 100M scale matrix lands | r/rust post; dev.to Post 3 may swap to the ANN story |
| MCP aggregate-tool example merged | Console.dev pitch |
| Any number materially moves | Everything pauses for a claim re-audit (WS1 repeat) |

---

## Appendix — Article 1 full outline

**Title**: “We rebuilt SQLite's analytics path on a verified agent IR —
what was actually faster, and what wasn't”

1. **The premise.** Agents don't need SQL text; they need typed,
   verifiable query plans. rul's thesis (artifact = algorithm +
   schedule + proof) and the 16-byte frame. What we set out to check:
   rul's self-reported claims, independently.
2. **v1: the kernel is fast and it is not a database.** Scan aggregates
   83–169× vs SQLite; point lookup **lost 107×**, range **lost 29×**
   (Set: v1 history table, labelled as history). The missing layers —
   index, storage, semantics — are the database.
3. **The index from first principles.** A sorted array + binary search
   is the RAM form of a B-tree; 65 ms build at 1M rows, reported not
   hidden. The 80 ns mistake: how a repeated warm key produced a
   headline we later retired for the mixed-key diagnostic (0.334 µs).
4. **The parity program.** L1 dictionary TEXT (strings as codes; LIKE
   = typed UNSUPPORTED, never a wrong answer), L2 hash join, L3 SQL
   subset compiling *down* to frames (228/228 parity), L4 epoch-commit
   store (kill -9 20/20). Each landed as a PR with before/after
   benchmarks; the >3% frame-path gate blocked nothing because it was
   allowed to.
5. **The current table.** Set A in full, with the † footnote printed,
   the shared-VM caveat, and the within-run rule. Where DuckDB/Polars
   stand (2.4–4.1× behind on these shapes; expected to narrow/reverse
   at 100M rows — estimate, labelled).
6. **What the language couldn't say.** Seven gaps filed upstream
   (Discussion #68 addendum): no general `Select`, no `CmpGe`/`CmpLe`,
   no IN node, no codec decode hook, no mergeable approx state, no
   dot-product reduction, verify-inside-execute (the F8 ≤1 µs floor).
7. **Vectors, honestly.** Exact search only: 9.86 q/s at 1M×128,
   bit-identical to brute force; ANN is an open issue with a measured
   bar, not a promise.
8. **Reproduce it.** One-command bench_compare; the claim rules in
   CONTRIBUTING; the community issue batches — including the ones
   labelled “prove us wrong” (`claim-check`).
9. **What we still don't claim.** `.db` compatibility, arbitrary SQL,
   out-of-core data, ANN, production maturity. SQLite remains the
   right default for almost everything; rulite is the frame-first
   exception for agent analytics over derived snapshots.
