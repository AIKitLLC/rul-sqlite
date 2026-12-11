# Bench — rulite-mcp re-measurement (PR #105 debt)

Date: 2026-12-11. Tool: `crates/mcp/src/bin/mcp_bench.rs`
(`cargo run --release -p rulite-mcp --bin mcp_bench [-- --rows N]`).

Purpose: the PR #105 MCP numbers were measured on a heavily
loaded VM; their **ratios** were trusted, their **absolute
values were explicitly not citable**. This re-measurement closes
that debt, and extends the bench from two paths to three:
direct engine, `run_frame` over stdio, and `run_rul` over stdio
(the `.rls` source is authored once — decompiled from the same
frame-built program, as a real client would write it once and
resend — and the server pays assemble + verify + run per call).

## Conditions (read before quoting any number)

- Shared sandbox VM, 4 vCPU visible (AMD EPYC 9D25), 8 GB RAM,
  cgroup-limited — absolute numbers carry this VM's usual
  ±20–50% noise; **ratios within one run are the citable
  signal**, absolutes remain session-bound (see the run-to-run
  spread below, which is reported, not hidden).
- rustc/cargo 1.100.1, release profile.
- Every figure is the **median of 15 rounds** after 3 warmup
  rounds; the three paths are interleaved within each round.
  Min–max spreads are printed by the bench and reproduced here.
- Machine load during the session (1/5/15-min averages):
  an earlier preparation pass saw 0.40/0.76/0.51, but by
  measurement time parallel jobs were active on the VM
  (a T1-harness build and an unrelated test suite). Run 1
  started at 1.57/4.52/4.43, run 2 at 1.01/4.10/4.30, run 3 at
  0.87/3.67/4.14 — the 1-min load fell below 1.0 by run 3, so
  run 3 is the quietest and the one the conclusions rest on.
- **Correctness gate before any timing is trusted:** every
  program's `run_frame` and `run_rul` results are asserted
  bit-exact against the direct result inside the bench, and the
  crate's `exact_gate_run_frame_q1_q2_q5` /
  `exact_gate_run_rul_q1_q2_q5` unit tests were re-run and pass.
  The gate printed PASS on every run below.

## Results — 1,000,000 rows (the PR #105 dataset)

### Run 3 (quietest, load 0.87/3.67/4.14 at start)

| Query | direct (ms) med [min–max] | run_frame (ms) med [min–max] | run_rul (ms) med [min–max] | overhead frame | overhead rul |
|---|---|---|---|---:|---:|
| Q1 COUNT+SUM(amount) | 2.245 [2.150–34.445] | 2.536 [2.321–3.394] | 2.426 [2.248–34.903] | 1.13× | 1.08× |
| Q2 amount>9900 COUNT+SUM | 1.808 [1.756–2.847] | 2.072 [1.839–37.310] | 1.972 [1.801–2.868] | 1.15× | 1.09× |
| Q5 GROUP BY category (32 programs) | 93.393 [81.437–175.082] | 106.369 [89.399–188.957] | 101.435 [60.164–191.926] | 1.14× | 1.09× |

### Runs 1–2 (same session, higher load — stability check)

| Run | Query | direct med | frame overhead | rul overhead |
|---|---|---:|---:|---:|
| 1 (load 1.57/4.52) | Q1 | 3.227 | 1.25× | 1.59× |
| 1 | Q2 | 2.373 | 1.68× | 1.65× |
| 1 | Q5 | 90.728 | 1.08× | 1.04× |
| 2 (load 1.01/4.10) | Q1 | 2.330 | 1.48× | 1.33× |
| 2 | Q2 | 2.522 | 1.20× | 1.15× |
| 2 | Q5 | 114.907 | 1.03× | 0.99× |

Absolute medians move between runs (Q5 direct: 90.7 / 114.9 /
93.4 ms; Q1 direct: 3.23 / 2.33 / 2.25 ms) — up to ~25% on this
shared VM. The overhead ratio is the stable quantity for the
long Q5 set (1.03–1.14× across all runs); for the short Q1/Q2
sets the ratio itself is noise-sensitive under load (up to
1.68× in run 1) and settles to 1.13–1.15× in the quiet run.

## Results — 100,000 rows (new second point)

| Query | direct (ms) med [min–max] | run_frame (ms) med [min–max] | run_rul (ms) med [min–max] | overhead frame | overhead rul |
|---|---|---|---|---:|---:|
| Q1 COUNT+SUM(amount) | 0.183 [0.173–0.227] | 0.393 [0.273–0.484] | 0.390 [0.275–0.462] | 2.15× | 2.13× |
| Q2 amount>9900 COUNT+SUM | 0.173 [0.163–0.201] | 0.307 [0.233–0.355] | 0.307 [0.261–0.409] | 1.77× | 1.77× |
| Q5 GROUP BY category (32 programs) | 5.045 [4.905–38.791] | 8.114 [6.335–41.236] | 7.637 [6.681–36.272] | 1.61× | 1.51× |

At 100k rows the per-call fixed cost (JSON + pipe round-trip,
plus base64/decode or assemble/verify) is the same order as the
engine work itself, so the relative overhead is structurally
higher. This is a fixed-cost floor, not a regression: the
absolute MCP penalty is ~0.1–0.2 ms per program at this size.

## Comparison with PR #105 (old, load-inflated)

| Query | old direct | old MCP (run_frame) | old overhead | new direct (run 3) | new run_frame | new overhead |
|---|---:|---:|---:|---:|---:|---:|
| Q1 | 2.579 | 2.945 | 1.14× | 2.245 | 2.536 | 1.13× |
| Q2 | 1.842 | 2.127 | 1.15× | 1.808 | 2.072 | 1.15× |
| Q5 | 195.0 | 218.3 | 1.12× | 93.393 | 106.369 | 1.14× |

## Conclusions

1. **The PR #105 overhead claim holds at 1M rows.** In the
   quietest run, `run_frame` overhead is 1.13× / 1.15× / 1.14×
   (Q1/Q2/Q5) — inside the claimed ~1.1–1.2× band, and the
   ratios reproduce the old ones almost exactly. The old Q5
   absolutes (195.0/218.3 ms) were indeed load-inflated: the
   same set now medians at 93.4/106.4 ms.
2. **`run_rul` is not slower than `run_frame`** at 1M rows
   (1.08–1.09× in run 3): server-side assemble + verify of a
   small resent source costs about what base64 + frame decode
   costs. (Under load its ratio is noisier — 1.59×/1.65× in
   run 1 — same caveat as Q1/Q2 for `run_frame`.)
3. **The ≤1.2× overhead line is a 1M-row statement.** At 100k
   rows the fixed per-call cost dominates and overhead is
   1.5–2.2×. Any future citation of the overhead figure must
   name the dataset size.
4. Absolute medians still vary up to ~25% run-to-run on this
   shared VM even within one session, so — as before — cite
   ratios from a single run, not absolutes across sessions.
   The difference from PR #105 is that these absolutes were
   measured with the load recorded and the quietest run
   identified, rather than under unrecorded heavy load.
