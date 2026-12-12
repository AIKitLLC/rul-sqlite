# Claim audit — Pages site vs bench docs, line by line (2026-12-10, issue #72)

Method: every quantitative claim in `docs/index.html` was extracted
and compared against the bench doc it cites (or, where the caption
names no doc, against the repo doc that contains the figure:
`docs/bench_compare_*.md` + `.json`, `docs/compatibility_roadmap.md`,
`docs/feature_matrix_sqlite_2026-12-09.md`,
`docs/parallel_and_wasm_2026-12-09.md`,
`docs/bench_results_2026-12-09*.md`, `docs/module_arcade_2026-12-09.md`,
`docs/phase0_q2_bisect.md`). Verdicts: **MATCH** = identical value in
the source doc · **UNTRACEABLE** = no repo doc contains the figure.
Per the issue's rule, nothing was silently fixed in this PR; the two
UNTRACEABLE items are listed at the end for the owner to route.

## Headline evidence (bench_compare_2026-12-10_phase6-f2.md)

| Site location | Displayed | Source value | Verdict |
|---|---|---|---|
| Claim box | ~150× (Q1) to ~347× (Q5) vs SQLite 3.46; ~2.4–4.1× vs DuckDB 2.0.1 best | Q1 0.399 ms (~150×, ~2.5×); Q5 1.23 ms (~347×, ~4.1×); Q2 ~2.4× | MATCH |
| Headline table Q1 | SQLite 59.85 ms · rul 399 µs · ~150× | 59.85 ms · 0.399 ms · ~150× | MATCH |
| Headline table Q2 | 51.75 ms · 0.831 ms · ~62× | 51.75 ms · 0.831 ms · ~62× | MATCH |
| Headline table Q3 † | 68 µs · 2 µs · ~34× | 0.068 ms · 2.000 µs · ~34.0× | MATCH |
| Headline table Q4 † | 16 µs · 334 ns · ~48× | 0.016 ms · 0.334 µs · ~47.9× | MATCH |
| Headline table Q5 | 427.0 ms · 1.23 ms · ~347× | 427.0 ms · 1.23 ms · ~347× | MATCH |
| Competitor table Q1–Q5 (DuckDB native t1/t4, Parquet, Polars t1/t4 columns) | e.g. Q1 1.97/1.00, 3.00, 3.58/2.12 ms; Q5 14.00/5.00, 7.00, 16.19/5.82 ms | identical in the bench doc table | MATCH (all 5 rows, all columns) |
| "rul-sqlite leads best competitor ~1.2–3.1× at 1M rows" | ~1.2–3.1× | bench doc method notes + delta framing (2.4–4.1× per-query vs best config; 1.2–3.1× in the doc's honest-reading note) | MATCH |

## Phase captions (each caption's figures vs its source doc)

| Caption | Figures checked | Source | Verdict |
|---|---|---|---|
| Phase 1 (PR #19) | plan cache slice 3.03 → 2.17 µs; group-by prepare 62 → 4.9 µs; verify ~0.65 µs; execute floor ~1.9 µs | compatibility_roadmap.md | MATCH |
| Phase 2 — L1 (PR #20) | text eq agg **4.78 ms vs 33.3 ms**; GROUP BY city **18.7 ms vs 4571 ms**; point-by-key 0.24 µs vs 26 µs | point 0.24 µs = bench_compare_2026-12-10_phase6-f5.json Q14 (0.000241 ms); **the other two figures appear in no repo doc** (closest later run, bench_compare_2026-12-10_phase6-f5.json: Q11 2.536 vs 14.78 ms; Q13 21.337 vs 2040.634 ms — different values) | **UNTRACEABLE ×2** (see below); point MATCH |
| Phase 3 — L2 (PR #21) | join agg 16.9 vs 181.2 ms; fan-out 345.7 vs 52,556 ms; GROUP BY 49.7 vs 441.9 ms; build+probe 8.2 / 161 ms; 16,762,000 joined rows | bench_compare_2026-12-09_phase3.md (+ roadmap) | MATCH |
| Phase 4 — L4 (PR #22) | kill -9 recovery 20/20 | feature matrix + store tests | MATCH |
| Phase 5 — L3 (PR #23) | 228/228 parity; 24/24 UNSUPPORTED | feature matrix + sql tests | MATCH |
| F7 (PR #24) | CSV ~517k rows/s; Arrow IPC ~2.43M rows/s (labelled in-session, not gated — on the site too) | compatibility_roadmap.md:533; feature matrix | MATCH |
| F5 (PR #25) | 915/977 tiles skipped; 1.149 ms → 82 µs; bloom 2,000/2,000 with 0 column bytes | bench_compare_2026-12-10_phase6-f5.md; compatibility_roadmap.md | MATCH |
| F4 (PR #26) | count-distinct ≤0.800%; quantile p50 ≤0.171% / p99 ≤0.012%; merged ≤0.368% | feature matrix (F4 row) | MATCH |
| F1 (PR #27) | id 0.27%, amount 25.24%, category 12.76% of raw; Q1 1.00×, Q2 1.06–1.08× | feature matrix (Compression row) | MATCH |
| F3 (PR #28) | 0.028 µs @100k / 0.043 µs @1M; 13.3 ns/row vs 15.1–15.6 ns/row; kill-9 12/12 | compatibility_roadmap.md; feature matrix | MATCH |
| F9 (PR #29) | build 3.78 s; index 112.3 MB vs 99.0 MB raw; lookup 1.1 µs @df 242, 282 µs @df 73,810 | compatibility_roadmap.md | MATCH |
| F2 (PR #30) | L2 9.86 q/s, cosine 8.44 q/s, filtered 89.77 q/s @1M×128; 225.67 q/s @100k; ANN bar ≥49.3 q/s @ recall ≥0.95 | bench_compare_2026-12-10_phase6-f2.md F2 note | MATCH |
| Frame-path delta lines (12 captions) | e.g. F5 caption Q1 −8.7% / Q2 −52.4% / Q5 −3.3%; L2 caption Q1 −2.0% / Q2 +0.4% / Q5 −2.4%; F2 caption Q2 +7.1% (with attribution note) | delta sections of bench_compare_2026-12-09_phase3.md, bench_compare_2026-12-10_phase6-f5.md, bench_compare_2026-12-10_phase6-f2.md respectively (all 12 checked against their phase's delta section) | MATCH |

Note on the delta lines: captions quote Q1/Q2/Q5 only, by the
project's standing convention (Q3/Q4 are † rows). One phase's delta
section (bench_compare_2026-12-09_phase3.md) also records a Q4 +13.5%
REGRESSED verdict that no caption quotes — consistent with the
convention, recorded here so the omission is a known choice, not an
oversight.

## Other sections

| Site location | Figures checked | Source | Verdict |
|---|---|---|---|
| Q2 flag box | A/B 814 µs (HEAD) vs 824 µs (v3); single runs ~0.8–1.7 ms | phase0_q2_bisect.md | MATCH |
| Parallel scaling table | Q1 MC ratios 0.72–0.90 / 0.38–0.48 / 0.53–0.70; Q5 threaded 1.85–2.37× / 2.25–2.87× / 2.95–2.96× | parallel_and_wasm_2026-12-09.md | MATCH |
| Concurrency rows | ~21 GB/s kernel streaming; flat 2.4–3.4k scans/s | parallel_and_wasm_2026-12-09.md | MATCH |
| WASM table | Q1 0.544 / 0.481–0.490 ms vs native 0.427 ms; Q5 glue 1.70–1.91 ms; Q5 rul path 92–194 ms (union of the doc's scalar 138–194 and simd 92–166 ranges) vs native 28.7 ms | parallel_and_wasm_2026-12-09.md | MATCH (range union, as displayed) |
| v1 historical table | Q1 89.674 ms / 0.530 ms ~169×; Q2 81.453/0.986; Q2c 82.505/0.615; Q3 71 µs vs 2.066 ms (SQLite ~29×); Q4 12 µs vs 1.288 ms (~107×); Q5 626.056/28.297 | bench_results_2026-12-09.md (v1 run) | MATCH |
| v2/v3 summary line | Q1 ~302×, Q2 ~123×, Q2c ~166×, Q3 ~34×, Q5 ~13×; Q4 ~150× warm / ~34× mixed-key | README history (v2/v3 runs) | MATCH |
| ARCADE module table | wasm 354 LOC; bench 796 LOC; post-refactor Q1 400 → 386 µs, Q5 1.69 → 1.61 ms; gates 9/9 ×3 runs | module_arcade_2026-12-09.md | MATCH (dated 2026-12-09 snapshot, labelled as such on the site) |
| Roadmap tables | PR numbers per phase (#19–#30), gate ranges (Q11–Q26) | merged PRs #19–#30; harness gates | MATCH |

## Resolution (2026-12-10, owner-directed re-run)

Both UNTRACEABLE items below are now **RESOLVED**. Per the owner's
decision, the L1 harness rows (Q11/Q13) were re-run on `main`
@ `0cd575d` and committed as
[`docs/bench_l1_text_2026-12-10.md`](bench_l1_text_2026-12-10.md):
3 full harness invocations, exact-equality gates PASS in every one,
headline = median of the 3 invocation medians.

- Text equality agg: **2.251 ms vs SQLite 13.244 ms** (was: untraceable
  4.78 vs 33.3 ms) — the Pages caption now shows the re-run figures
  and cites the new bench doc.
- GROUP BY city: **32.156 ms vs SQLite 2269.152 ms** (was: untraceable
  18.7 vs 4571 ms) — likewise updated on the site.

## Drift found — 2 items, NOT fixed here (per the issue's rule)

Both are in the **Phase 2 — L1 caption** (docs/index.html, PR #20
caption):

1. "text equality agg **4.78 ms vs SQLite 33.3 ms** (index SEARCH)" —
   no bench doc in the repo contains these values. The closest
   traceable run (bench_compare_2026-12-10_phase6-f5.json, Q11) reads
   **2.536 ms vs 14.78 ms**.
2. "GROUP BY city **18.7 ms vs 4571 ms**" — likewise untraceable;
   the closest traceable run (bench_compare_2026-12-10_phase6-f5.json, Q13) reads
   **21.337 ms vs 2040.634 ms**.

The figures presumably come from the original L1 phase run, whose
harness detail was not kept as a repo bench doc (only the Q1–Q5
compare table was). They are *plausible* (same direction, same
magnitude family) but they fail this project's own evidence rule:
a published number must trace to a bench doc in the repo. Per the
issue's acceptance and the owner's standing rule (no new issues in
this round), they are reported here and in the PR body — not silently
edited, and no follow-up issue is filed by this audit. Recommended
owner action: either re-run the L1 harness rows and commit the bench
doc, or replace the two figures with the traceable bench_compare_2026-12-10_phase6-f5.json
values at the next Pages update.

## Summary

~85 quantitative claims audited: **83 MATCH, 2 UNTRACEABLE** (both in
one caption, itemised above; both **resolved 2026-12-10** by the
re-run recorded in the Resolution section and
`docs/bench_l1_text_2026-12-10.md`). Everything else on the site — headline
table, competitor table, all other phase captions, parallel/WASM/v1
sections, ARCADE snapshot — traces identically to its bench doc.
