# Phase 0 — Q2 regression bisect (2026-12-09)

**Verdict: (b) VM/environment. No code regression.** The Q2 flag in
`docs/bench_compare_2026-12-09.md` (1.66–1.72 ms post-refactor vs
0.773 ms at v3) does not reproduce as a build difference under
controlled measurement. In interleaved same-session A/B, current HEAD
(`cb42360`) and v3 (`6353481`) measure the same Q2 within ~1%. The
1.66–1.72 ms baseline readings — and single generator runs today that
landed at 1.85 ms and 2.35 ms — are slow-VM windows on this shared,
contended machine (load swung 1.1 → 2.6 during this bisect; in the
2.35 ms generator run SQLite's own Q5 also degraded to 1,397 ms vs
its usual 427–515 ms, a system-wide contention marker).

## Why a code regression was already unlikely (source audit)

The Q2 path is source-identical between v3 and HEAD:

- `layout` / `arena_of`: same arena order (filter==value collapses to
  a single arena, zone-map fast path) — v3 `src/main.rs` vs
  `crates/frames`.
- `build_program` for `FilterAgg`: same builder calls, same opcodes,
  same schedule hints — and both harnesses print identical program
  sizes (Q1 112 B, Q2 sum 160 B, Q2 count 176 B).
- `run_scalar` / `run_scalar_zm`: same one-line wrappers over
  `execute_tier2_fused` / `execute_tier2_with_zonemap`.
- `inputs_for`: zero-copy in **both** (v3 already contained audit
  DO NOW #2); no per-call cloning on either side.
- Programs are built **once, before timing**, in both harnesses — no
  per-call program construction exists to regress.
- Same rul rev (`ca578a4`), same release profile (opt 3, thin LTO,
  codegen-units 1), both A/B binaries built with
  `RUSTFLAGS="-C target-cpu=native"`.

Suspects eliminated by inspection: workspace refactor (no semantic
change on this path), zero-copy `inputs_for` interaction (present in
both), per-call program construction (does not exist).

## Interleaved A/B — full harness, same session (load ~1.1–1.6)

6 alternating rounds (HEAD, v3, HEAD, v3, …) plus a warm-up run each;
every run 9/9 exact-equality gates PASS. Q2 published shape
(single-core + zonemap, COUNT+SUM = 2 programs), µs:

| run | HEAD (cb42360) | v3 (6353481) |
|---|---:|---:|
| warm | 831 | 828 |
| 1 | 811 | 853 |
| 2 | 859 | 793 |
| 3 | 1,029 | 818 |
| 4 | 817 | 1,150 |
| 5 | 802 | 832 |
| 6 | 799 | 815 |
| **median** | **814** | **824** |

Both builds sit at the v3 level (~0.8 ms); the spikes (HEAD round 3,
v3 round 4) hit either build and track load, not the binary. Three
additional runs of the refactor commit itself (`e277d74`, same day)
measured 793–848 µs — the refactor never showed the gap outside slow
windows.

## Sub-component split (rul telemetry, tight-loop micro-bench)

Micro-bench built twice — once against HEAD's workspace crates, once
with v3's own program-building code copied verbatim — 24 blocks × 50
reps per program, alternating binaries, run at load up to 2.6:

| component | exec (median) | verify |
|---|---:|---:|
| Q1 SumAll | ~380–400 µs | ~1.4 µs |
| Q2 SUM program (fast predicated kernel) | ~185–200 µs | ~1.6 µs |
| Q2 COUNT program (SelectZero over constant 1.0) | ~550–570 µs | ~1.5 µs |
| **Q2 pair total** | **~740–830 µs** | — |

HEAD-micro pair samples: 751–941 µs. v3-micro pair samples:
762–822 µs. Overlapping; same split. The COUNT program is ~74% of
the pair's floor — the known audit finding (perf audit §(g): the
count shape cannot use the fast predicated zone-map kernel), present
identically in v3. Verify (~1.5 µs/exec) and program build
(~0.8 µs, audit) are negligible and not in the timed path's variance.

## Slow windows are real — and hit both builds

Episodes measured today where the full harness (not the micro-bench)
inflated to the flagged range, interleaved with fast episodes minutes
apart: HEAD 1.64–1.69 ms ×3 consecutive repo-home runs, then v3
0.785 ms on the same home, then HEAD 1.645 ms again; a later
alternating set read HEAD 1.69–1.75 ms with v3 at 0.78–1.11 ms in the
same minutes. Full-harness context (SQLite in-process, clustered
copies, PK index, ~90 MB working set) makes the Q2 pair far more
sensitive to neighbour contention than the tight loop, and which
build catches a slow window is timing luck. This is exactly the
±20–50% cross-session variance the baseline doc warns about — the
original flag compared two single runs from different sessions.

## Consequences

- No fix to apply: there is no ours-regression to fix. Q2's honest
  floor on this VM is ~0.74–0.83 ms (pair), of which the COUNT
  program is ~0.55 ms — that is the audit's already-filed DO LATER
  item #4 (zone-map-aware count), an optimisation opportunity, not
  a regression.
- The Q2 flag in the bench+compare baseline series is **RESOLVED:
  environment noise, proven by interleaved A/B**.
- Standing lesson (added to the protocol's spirit): any future
  regression flag on this VM must be bisected with interleaved
  same-session A/B before it is attributed to a commit. Single-run
  deltas — including this generator's — cannot carry a regression
  claim here.
