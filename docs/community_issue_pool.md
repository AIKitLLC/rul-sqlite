# Community issue pool — themes for the rolling 2-hourly batches

The master issue (*“Community contribution program — rolling issue
batches”*) draws each batch of ~10 from this pool. Every line is one
future issue, written tightly enough to expand mechanically into the
LLM-friendly format (Context / Task / Files / Acceptance tests /
Benchmark requirement / Claim scope — see `CONTRIBUTING.md`).
**Dedupe rule: before expanding any line, search open AND closed
issues for its keywords; if it exists, strike the line and note the
issue number.** Related existing issues are noted per line.

**Status 2026-12-10: POOL EXHAUSTED — all 48 themes used (batches 1–6, issues #34–#54, #59–#90). Do not create further batches from this pool; a new pool needs an owner refill.**

## Performance

1. Plan-cache the WASM build's per-call program rebuild (native cache shipped in Phase 1; wasm crate still rebuilds) — relates #8. *(batch 2, #45)*
2. SIMD scan for the glue group-by over u8/i32 category widths (audit DO-LATER item) — new. *(batch 2, #46)*
3. Radix-partitioned PK index build to cut the 65 ms / 1M-row argsort build — new. *(batch 2, #47)*
4. Zone-map COUNT histogram: answer COUNT-only zone-mapped queries from tile metadata without touching rows (audit item) — relates #7 (closed, F5). *(batch 2, #48)*
5. Bulk column IO: single-syscall read/write for `.col` files; measure load time at 16M rows (audit DO-LATER) — new. *(batch 2, #49)*
6. Pre-verified execute path prototype *in the fork* of rul (downstream patch only; upstream API is Discussion #68) — relates #8. *(batch 2, #50)*
7. Parallel exact NearestK: chunked-thread search is exact-merged today; measure and tune chunk size at 1M×768 — relates #9. *(batch 2, #51)*
8. FTS posting decode: the df≈74k term lookup is decode-bound (282 µs); lazy/partial decode prototype — relates #12 (closed, F9). *(batch 2, #52)*

## Ecosystem examples

9. ~~sqlite-vec comparison example: same embedding workload, sqlite-vec vs rulite exact NearestK, both configured per their docs — relates #9. *(batch 1)*~~ — DONE: `examples/sqlite-vec-compare/` (#39).
10. ~~DuckDB VSS comparison example: same workload vs DuckDB + VSS extension — relates #9. *(batch 1)*~~ — DONE: `examples/duckdb-vss-compare/` (#40).
11. “rulite as an MCP aggregate tool” runnable example from `integrations/booking-pilot` — relates integrations doc. *(batch 1)*
12. ~~LanceDB comparison example: embedded vector search + filter, same dataset — relates #9. *(batch 2, #53)*~~ — DONE: `examples/lancedb-compare/` (#53).
13. ~~Turso/libSQL example: run the Q1–Q5 shapes against libSQL and print the same table — new. *(batch 2, #54)*~~ — DONE: `examples/libsql-compare/` (#54).
14. DuckDB full-shape example: the SQL subset's 228 statements against DuckDB, parity + timing — relates #3 (closed, L3). *(batch 3, #59)*
15. Polars streaming example: Q5 group-by at 10M rows via Polars streaming vs rulite glue — new. *(batch 3, #60)*
16. ~~“SQLite is enough” example: a workload where SQLite plainly wins (mixed OLTP writes) documented as an example with numbers — honesty series, new. *(batch 3, #61)*~~ — DONE: `examples/sqlite-oltp/` (#61).

## Benchmarks

17. Scale matrix: 1M / 10M / 100M rows × Q1/Q2/Q5 vs DuckDB (the market doc's proposed test #1) — new. *(batch 1)*
18. NYC-taxi real-data bench: real-world distribution vs the synthetic splitmix64 dataset — new. *(batch 1)*
19. ClickBench expressible-subset run on the hits dataset via the F7 loader path — relates public-benchmarks doc. *(batch 1, runner issue)*
20. Wide-table bench: 30 and 100 columns — where does the frame path's advantage narrow? — new. *(batch 3, #62)*
21. String-heavy bench: L1 dictionary TEXT shapes vs SQLite/DuckDB on a text-skewed dataset — relates #1 (closed, L1). *(batch 3, #63)*
22. Cold-start bench: process start → first query, rulite vs SQLite vs DuckDB (agent tool-call regime) — new. *(batch 3, #64)*
23. WASM-vs-native bench refresh: re-run the parallel/WASM matrix on current main — relates parallel_and_wasm doc. *(batch 3, #65)*
24. Concurrent-reader bench on the L4 store: pinned-epoch readers during commits, throughput curve — relates #4 (closed, L4). *(batch 3, #66)*

## Claim verification

25. Independent re-run of the Pages headline table on a different machine class (bare-metal or ARM) — new. *(batch 1)*
26. Verify the F1 compression ratios + query-cost band on a second dataset shape (clustered + random) — relates #5 (closed, F1). *(batch 3, #67)*
27. Verify the kill -9 claim independently: script the crash loop against the store from a clean checkout, 20 rounds — relates #4 (closed, L4). *(batch 3, #68)*
28. Verify F4 error bounds on adversarial distributions (Zipf, near-duplicate-heavy) vs the 5 measured ones — relates #6 (closed, F4). *(batch 4, #70)*
29. Verify the booking-pilot multiples with real network round-trips in the loop (the published ones are a local simulation, lower bounds) — relates integrations doc. *(batch 4, #71)*
30. Audit every number on the Pages site against its bench doc, line by line, and file claim-check issues for any drift — recurring, relates WS1 audit. *(batch 4, #72)*

## Documentation

31. A “concepts” page: frames, arenas, epochs, dictionaries — the mental model in one document — new. *(batch 4, #73)*
32. API reference pass over `rulite-engine` public surface with runnable doc examples — new. *(batch 4, #74)*
33. Translate the Pages claim box + claim rules into a “benchmarks, honestly” standalone page — new. *(batch 4, #75)*
34. Onboarding walkthrough: from `git clone` to first gated benchmark in <15 minutes, timed and verified by a fresh contributor — new. *(batch 4, #76)*
35. Glossary of rul terms for database people (arena ≈ column batch, proof ≈ verified plan…) — new. *(batch 4, #77)*
36. Keep the feature matrix current: add a “last verified” stamp per row tied to a bench doc — relates feature matrix. *(batch 4, #78)*

## WASM / edge

37. Browser threaded bench: Web Workers + SharedArrayBuffer build of the demo; measure the parallel prize in-browser — relates parallel_and_wasm doc. *(batch 4, #79)*
38. Cloudflare Workers example refresh against current wrangler + the production wasm crate (local workerd only; real deploy is a separate owner decision) — relates wasm README. *(batch 5, #80)*
39. Bundle-size budget CI check for the wasm pkg (raw/gzip thresholds as a PR gate) — new. *(batch 5, #81)*
40. Deno + Bun smoke runs of the pkg-node build with timings vs Node — new. *(batch 5, #82)*
41. IndexedDB snapshot save/load for the *store* format (not just demo columns) in the browser demo — relates #4 (closed, L4). *(batch 5, #83)*

## Integrations

42. Fleet telemetry dogfood: materialise one real agent-telemetry extract into rulite and publish the measured delta — relates integrations doc path 2. *(batch 5, #84)*
43. Sheets snapshot example: export a business-sheet-shaped table to rulite and answer its 5 standard questions by frame — relates integrations doc path 4. *(batch 5, #85)*
44. nexus-crm reporting snapshot: read-only projection example with exact-equality oracle against the source — relates integrations doc path 6. *(batch 5, #86)*
45. Dynamic-app aggregate contract: spec the `aggregate_<collection>` MCP tool shape against the booking pilot (spec only, no server changes) — relates lumilink-be #7950. *(batch 5, #87)*
46. Streaming ingest example: append batches into the L4 store while readers pin epochs; measured lag + correctness — relates #4/#10 (closed). *(batch 5, #88)*
47. rulite + NEBULA data-galaxy refresh: re-run the movies pipeline on current crates and republish the aggregates — relates NEBULA integration spike. *(batch 5, #89)*
48. A `cargo` example binary: “ask a CSV anything” — ingest a CSV via F7, run frame aggregates from CLI flags — relates #11 (closed, F7). *(batch 6, #90 — final theme; pool exhausted 2026-12-10)*
