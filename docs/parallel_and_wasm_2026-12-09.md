# Parallel scaling + WASM spike — 2026-12-09

> **STALE — flagged 2026-12-26 (Refs #65).** Every number in this
> document is a 2026-12-09 run. It predates F2/F9, the plan-cache work
> (#45) and all later phases, so **no cell below may be quoted as
> current performance**. The full parallel/WASM matrix re-run required
> by #65 has not happened yet; until it does, these cells are flagged
> stale rather than silently kept as current, per the #65 acceptance
> criteria. For current native Q1/Q2/Q5 evidence use the latest
> `docs/bench_compare_*.md` run (2026-12-25 at the time of this flag);
> there is no current WASM-matrix evidence — that is exactly the gap
> #65 tracks.

For the later pkg-node cross-runtime test, see [Node, Deno and Bun](issue_checks.md).

Two questions from Tony: (1) has the parallel path of this SQLite rewrite
been measured against the original, and (2) is there a path to WASM?

Harnesses: `src/bin/parallel_bench.rs` (native) and `wasm-spike/`
(wasm). All numbers below are from runs executed on 2026-12-09 on this
machine. Nothing is extrapolated; expectations for bigger hardware are
labelled ESTIMATE.

## Machine — read every number against this

- `nproc` = 4, `std::thread::available_parallelism` = 4, but this is a
  **shared, throttled VM (~1.5 effective vCPUs)**; load average during
  the runs was 1.3–1.9 (other tenants active). 8 GB RAM.
- Consequence: run-to-run variance is large. Where a result mattered,
  the measurement was run twice and both runs are reported as ranges.
  Conclusions that flipped between runs are reported as "no reliable
  effect", not averaged away.

## Part A — intra-query parallelism (ONE query, many cores)

Medians, exact-equality correctness asserted for every variant.
Q1 = COUNT+SUM as two rul programs (the engine's native shape).
Q5 = GROUP BY over 16 groups.

### Q1 COUNT+SUM — single-core vs rul MultiCore

| rows | single-core (2 runs) | MultiCore (2 runs) | MC ÷ single |
|---:|---:|---:|---:|
| 1M | 1.257 ms / 0.984 ms | 910 µs / 888 µs | 0.72–0.90 |
| 4M | 7.650 ms / 5.562 ms | 2.942 ms / 2.645 ms | 0.38–0.48 |
| 16M | 22.271 ms / 22.652 ms | 11.724 ms / 15.755 ms | 0.53–0.70 |

**MultiCore wins Q1 at every size in both runs** — up to ~2.6× at 4M
rows. This *revises* the earlier audit finding ("MultiCore +29–39%
slower at 1M"): that audit timed the SUM-only program in isolation, and
re-running the product harness today reproduced the old direction for
that single small program (SUM-only: single 427 µs vs MC 555 µs). So
the honest statement is shape-dependent: for one small program at 1M
rows, thread spawn still costs more than it saves; for the two-program
Q1 and for anything ≥4M rows, MultiCore is a real win on this machine.
The v3 gate `mc_allowed(n >= 4M && cores >= 4)` remains a reasonable
default, slightly conservative at 1M for multi-program queries.

### Q5 group-by — rul 32-program path, single vs MultiCore

| rows | single-core (2 runs) | MultiCore (2 runs) | MC ÷ single |
|---:|---:|---:|---:|
| 1M | 26.6 ms / 30.2 ms | 22.3 ms / 21.4 ms | 0.71–0.84 |
| 4M | 129.5 ms / 135.1 ms | 113.2 ms / 176.2 ms | 0.87–1.30 |
| 16M | 527.3 ms / 623.3 ms | 487.4 ms / 497.7 ms | 0.80–0.92 |

**No reliable MultiCore win for Q5.** 32 separate program executions
each pay verify + thread-spawn; the ratio straddles 1.0 and flipped
sign at 4M between runs. The 32-program shape is the problem, not the
parallelism.

### Q5 group-by — glue single-pass, chunked across std::thread (prototype)

Split columns into T contiguous chunks, private [16] accumulators per
thread, merge. Prototype measurement only, not production code.

| rows | 1 thread | 2 threads | 4 threads | 8 threads | 4T speedup (2 runs) |
|---:|---:|---:|---:|---:|---:|
| 1M | 1.64–1.66 ms | 0.74–0.78 ms | 0.69–0.90 ms | 0.86–0.87 ms | 1.85–2.37× |
| 4M | 6.63–6.65 ms | 2.73–3.11 ms | 2.31–2.95 ms | 2.53–2.68 ms | 2.25–2.87× |
| 16M | 26.3–26.6 ms | 10.7–15.0 ms | 8.9–9.0 ms | 8.0–8.9 ms | 2.95–2.96× |

**This is the reliable parallel win**: ~2–3× at 4 threads at every
size, saturating there (8 threads adds nothing) — the ceiling is
memory bandwidth plus this VM's CPU throttling, not the algorithm.
Parallelising the v3 single-pass group-by is worth more than anything
MultiCore does, and it is ~30 lines of glue.

## Part B — concurrency vs the original SQLite (the only fair axis)

**Stated plainly: stock SQLite has NO intra-query parallelism.** One
query on one connection runs on one thread, always. The original's
only parallelism is *many clients at once* — so that is what is
compared here: N independent clients, aggregate throughput, 3 s
windows, 1M rows. SQLite side: N read-only connections on one WAL-mode
DB file (its most favourable concurrent-read setup). rul-sqlite side:
N threads over shared in-memory columns + the v2 PK index. Correctness
spot-checked (SQLite and rul index agree on sampled keys; scan totals
exact).

### Point lookups — aggregate ops/s (2 runs)

| clients | SQLite | rul-sqlite (index) |
|---:|---:|---:|
| 1 | 99,016–100,820 | 1,856,600–2,559,966 |
| 2 | 157,328–180,052 | 4,050,634–4,088,283 |
| 4 | 105,874–114,608 | 3,840,918–4,032,204 |
| 8 | 83,237–90,433 | 3,861,835–3,889,255 |

- SQLite scales to 2 clients (~1.6–1.8×), then **declines below its
  1-client throughput at 8 clients** — page-cache and CPU contention
  on 4 throttled vCPUs.
- rul-sqlite saturates at 2 clients (~4.0M ops/s) and stays flat:
  binary search over a shared read-only array has almost no shared
  state to contend on.

### Full scans (COUNT+SUM) — aggregate ops/s (2 runs)

| clients | SQLite | rul-sqlite (Q1 SUM) |
|---:|---:|---:|
| 1 | 13.67–15.67 | 2,493–2,541 |
| 2 | 21.33–21.83 | 2,357–3,351 |
| 4 | 16.00–19.67 | 2,658–2,846 |
| 8 | 14.00–17.96 | 2,381–3,076 |

- rul-sqlite scan throughput is **flat in client count**: one scan
  already streams the 8 MB column at the kernel's ~21 GB/s; extra
  clients cannot add bandwidth that isn't there.
- SQLite peaks at 2 clients (+36–60%) and falls back — its scan is
  CPU-bound (row decoding), and the box has no spare CPU.

### What this does and doesn't prove

On this VM, concurrency is not where either engine gains much beyond
2 clients — both hit machine ceilings (bandwidth for rul-sqlite, CPU
for SQLite) almost immediately. On a many-core dedicated machine the
concurrency curves would be expected to keep rising to higher client
counts before saturating (ESTIMATE, not measured). The per-query gap
(~25–40× on point lookups, ~150× on scans at 1 client) is unchanged by
parallelism on either side.

## Part C — WASM spike

Question: can the engine core ship as WASM (browser / edge / Studio
dynamic apps)? Method: minimal cdylib crate in `wasm-spike/` exposing
Q1 + Q5 over in-memory generated columns behind a C ABI, driven by
Node 24. Engine = rul Tier-2 execute + our SoA glue. Harness-only
parts (rusqlite, std::fs column files, Instant timing) excluded by
construction.

### Blocker 1 (compile): pristine rul does not build for wasm32

`cargo build --target wasm32-unknown-unknown` on the pinned rul
(ca578a4) fails with **15 errors, all in `src/engine.rs`, all in the
Tier-0 OS-services layer**:

- `write_stat_fields`: `fields` defined only under `#[cfg(unix)]` /
  `#[cfg(windows)]` (1 error)
- `Tier0FdTable::resolve_path`: `os_path` / `is_abs` same pattern (5)
- `SysOpen` handler: `file` bound only under unix/windows cfgs (2)
- `Tier0FfiConn.stream`: field exists only as UnixStream/TcpStream
  under cfgs; method bodies use it unconditionally (5)
- `Tier0FfiBridge::spawn` / `connect`: only defined for unix/windows (2)

**None of the errors are in the Tier-2 columnar kernel, the verifier,
or the transpiler.** rul has **no cargo features** (no `[features]`
section), so MultiCore cannot be feature-gated off — it doesn't need
to be: MultiCore is a runtime `ScheduleHint` policy, and a wasm host
simply never requests it. (If a MultiCore program *were* executed on
wasm32-unknown-unknown it would panic — `std::thread` spawn is
unsupported there. The gate belongs on the host side.)

### Blocker 2 (runtime, found only by running it): Instant panics

After the compile fixes, the first `execute_tier2_fused` call trapped:
the Tier-1/Tier-2 entry points call `Instant::now()` unconditionally
for telemetry (`verify_ns`/`exec_ns`), and **`Instant::now()` panics
on wasm32-unknown-unknown** ("time not implemented on this platform").
Any host that cannot supply a clock hits this even though the engine
never otherwise needs time.

### The patch (committed as `wasm-spike/rul-wasm.patch`)

5 `#[cfg(not(any(unix, windows)))]` fallbacks (path resolution, stat
fields, SysOpen via plain std::fs, FFI-conn stream type, FFI bridge
spawn/connect returning `FfiBridgeFailed`) + a `spike_now()` shim that
is `Instant::now()` natively and a zero-elapsed stand-in on wasm.
**~82 added lines, `engine.rs` only.** Verified: applying the patch to
a pristine copy reproduces the exact tree that built and ran below.

### Results (patched build, Node 24 V8, this VM, 1M rows)

| build | .wasm raw | .wasm gzip |
|---|---:|---:|
| scalar | 373,967 B | 113,651 B |
| `+simd128` | 371,461 B | 114,524 B |

Zero imports — a self-contained module exporting its own memory.

| query | WASM scalar | WASM simd128 | native (same session) | WASM ÷ native |
|---|---:|---:|---:|---:|
| Q1 SUM (1 program) | 0.544 ms | 0.481–0.490 ms | 0.427 ms | 1.13–1.27× |
| Q5 glue single-pass | 1.70–1.91 ms | 1.73 ms | 1.659 ms | ~1.0–1.15× |
| Q5 rul 32 programs | 138–194 ms | 92–166 ms | 28.7 ms | ~3–7× (noisy) |

Exactness in wasm: Q1 sum = 5,005,159,729 (identical to native);
Q5 rul checksum = glue checksum = 5,006,159,729.

Notes:

- The scan/group-by shapes that define the frame path run at
  **essentially native speed in wasm**. The 32-program Q5 path is
  3–7× slower because every execute re-runs `verify_program`, and
  the verifier's branchy scalar code is relatively slower in wasm —
  one more argument for the already-planned plan-cache/pre-verified
  execute work, and for preferring glue kernels on wasm.
- SIMD: the Tier-2 kernel contains **no SIMD intrinsics and no
  portable_simd** — "f64x8" is scalar Rust with 8 independent
  accumulators, which LLVM auto-vectorises. `+simd128` therefore
  needs zero source changes and bought ~10% on Q1 (f64x2 lanes).
  (rul's AOT AVX2 codegen is native-ELF only and irrelevant here.)

### What's missing for production WASM

1. **Threads.** wasm32-unknown-unknown has none. Browser parallelism
   needs Web Workers + SharedArrayBuffer (requires COOP/COEP headers)
   or wasi-threads. Part A caps the prize at ~2–3× on 4 cores anyway.
2. **IO.** Column files must become in-memory buffers: host passes an
   ArrayBuffer / fetches a column file, or OPFS in the browser.
   Cloudflare Workers has no filesystem at all — in-memory is the
   only model, which matches the frame design.
3. **Clock.** The Instant shim (or a `performance.now` import via
   wasm-bindgen) needs to live upstream in rul, not in a patch file.
4. **Bindings.** The spike uses a raw C ABI; a real API wants
   wasm-bindgen + TypeScript types.
5. The SQLite side does not come along — the wasm artifact is the
   frame engine only. That is consistent with the frame-first product
   decision (SQL stays a native-side frontend concern).

### Verdict

**Viable, and closer than expected.** The blockers are entirely in
rul's OS-services layer, not the query kernel; ~82 lines of cfg
fallbacks + a clock shim take the engine to a 372 KB (114 KB gzip)
zero-import wasm module that answers Q1/Q5 at ~native speed in Node.
Effort: upstreaming the patch into rul **S** (patch exists; needs
review + CI target); an engine-only cargo feature in rul to slim the
build **S–M**; wasm-bindgen API + in-memory column loading **M**;
hosting in a Studio dynamic app / static page **M**; browser threads
(workers + SAB + COOP/COEP) **M–L** and optional. A WASI build is an
alternative (**S–M**) for wasmtime-style hosts — WASI provides clocks
and a sandboxed fs — but Cloudflare Workers is *not* WASI, so the
unknown-unknown path above is the one that matters for edge/Studio.

## Bottom line for the two questions

1. **Parallel vs original**: SQLite has no intra-query parallelism to
   compare against; on the concurrency axis both engines saturate by
   ~2 clients on this VM. Within our engine: rul MultiCore genuinely
   helps scan aggregates (up to ~2.6× at 4M rows) but not the
   32-program group-by; chunked glue group-by gives a reliable
   ~2–3× — parallelise the glue first.
2. **WASM**: yes — engine core compiles (with a small cfg patch),
   runs in Node at ~native speed for the frame-path query shapes,
   372 KB / 114 KB gzip, zero imports. Production gaps are threads,
   IO-as-memory, an upstream clock shim, and bindings — all known,
   none in the kernel.
