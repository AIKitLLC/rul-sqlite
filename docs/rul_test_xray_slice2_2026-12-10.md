# rul-test X-Ray — Slice 2 design (issue #100)

Date: 2026-12-10. Status: implemented in `jvm/xray-agent/` (plus
one read-only verifier example in `crates/test-xray/examples/`),
Draft PR, **stacked on the Slice 1 PR #115**, Refs #100. This is
Slice 2 of 4 — **deterministic scheduler spike (JVM). No race
detector yet (Slice 3), no PIT bridge (Slice 4).**

## What Slice 2 is

The spec's Layer 2, as a spike: a Java agent that makes a test
execution a pure function of a seed.

- **Agent + weaving** (`XRayAgent`, `XRayTransformer`, ASM):
  in the configured packages only, `monitorenter`/`monitorexit`
  become virtual-lock calls, `synchronized` methods lose their
  flag and are wrapped in the same calls, `wait`/`notify`/
  `notifyAll`, `Thread.start`/`join` and
  `System.currentTimeMillis`/`nanoTime` call sites are rewritten
  to the scheduler, and `run()` bodies get begin/end hooks.
- **Scheduler** (`Scheduler`): one thread holds the turn at a
  time; every rewritten point is a step that parks the holder;
  a coordinator grants the next turn only at quiescence (see
  decision 2), choosing among satisfiable candidates with a
  SplitMix64 PRNG seeded by the run seed.
- **Trace out**: events in grant order, `logical_seq` = emission
  order, exactly the Slice 1 JSONL format — the scheduler is a
  pure *writer* for the Slice 1 processor; nothing in the Rust
  crate changed except the added `xray_verify` example.
- **Launcher**: runs a fixture's `main` under a fresh scheduler
  per repetition, in-process, printing the SHA-256 of each rep's
  trace bytes — the replay gate compares raw bytes.

Toolchain, honestly: the sandbox had **no JDK** when this slice
started. An apt-installed OpenJDK 21 was lost when the VM was
replaced mid-task; the gates below were run with **Temurin
21.0.13** (installed under `~/workspace/tools`). ASM 9.7.1
(core + commons) is the only dependency, fetched from Maven
Central by `build.sh` and verified against pinned SHA-256
digests (cross-checked against Central's published SHA-1 when
pinned). There is no Maven/Gradle in the sandbox; the build is
`javac` + `jar` from a shell script, deliberately.

## Design decisions

1. **Fixture monitors are virtual; nothing blocks on a real JVM
   monitor.** Weaving replaces the primitives instead of layering
   on them (the CHESS approach). A thread whose next step is a
   lock acquisition is simply not a grant candidate until the
   virtual lock is free, `wait()` releases the virtual lock and
   sleeps inside the scheduler, and `notify` marks waiters
   re-acquirable. Consequences: no missed notifications (the
   notifier cannot fire before the waiter is registered — both
   are scheduler states, not monitor races), and no physical
   monitor deadlock between fixture threads. A quiescent state
   with no satisfiable candidate is a genuine schedule deadlock
   and aborts the run with a full state dump.
2. **Grants happen only at quiescence** — no turn holder, and
   every live thread parked in the scheduler, in a virtual
   `wait()`, or finished. That state is the spec's consistent
   cut, and it is what makes the schedule independent of the
   physical order in which threads happen to arrive at their
   step points (a just-started child that has not reached its
   `run()` hook yet blocks the grant, not the determinism).
3. **Choice is a pure function of (seed, history).** Candidates
   are sorted by deterministic thread id (main = 0, children
   numbered at their `start()` call site, in the caller's
   scheduled order) and picked by SplitMix64(seed). Where Java
   leaves a choice to the JVM — which waiter `notify` wakes —
   we pick the lowest thread id, deterministically, and say so.
4. **Virtual time advances by 1 per grant and by nothing
   else.** Woven `currentTimeMillis` returns the grant count;
   `nanoTime` returns it × 10⁶. Seeded randomness is a scheduler
   step (`XRayRuntime.randomInt`, from a second SplitMix64
   stream) rather than a woven `java.util.Random` — see limits.
5. **`vc_hash` is captured now, analysed in Slice 3.** Each
   thread ticks its vector clock per event and merges at the
   happens-before edges the scheduler mediates (lock
   release→acquire, notify→waiter, start→child, target→join).
   Object ids are scheduler-assigned in first-encounter order
   (grant order), never `identityHashCode` — a trace must not
   contain anything a second JVM run cannot reproduce.
6. **The 1,000-replay gate runs in-process.** One JVM, one
   class-load (weaving applied once), 1,000 fresh schedulers
   and fixture instances, one run id shared by all reps so the
   hashed bytes are directly comparable. Fixtures therefore
   keep all state in instances created by their `main`.
7. **A startup race was found and fixed during this slice.**
   The coordinator could run before the launcher registered
   the main thread, see an empty thread list — vacuously
   quiescent, no candidates — and abort the run as a false
   deadlock (observed intermittently on one seed, ~1 in 12
   fresh-JVM runs, never in-process). Fix: the deadlock branch
   requires a non-empty thread list, registration precedes
   coordinator start, and deadlock reports now carry a full
   per-thread state dump. Verified by 30/30 clean fresh-JVM
   runs of the previously failing seed after the fix.

## Gates (all green at the Slice 2 PR; `jvm/xray-agent/run_gates.sh`)

| gate | result |
|---|---|
| A — replay identity, planted race | RacyCounter seed 42, **1,000/1,000 reps, exactly 1 distinct trace hash**, 0 deadlock/error outcomes |
| B — replay identity, wait/notify | WaitNotifyBuffer seed 7, 200/200 reps 1 hash, 200/200 pass |
| C — replay identity, clock/random | ClockRandom seed 9, 200/200 reps 1 hash, 200/200 pass |
| D — race flip + divergence cross-check | seed scan found pass seed 2 / fail seed 1; Slice 1 `first_divergence` (via `xray_verify`) reports **EventMismatch at position 1**, exactly the position a naive line diff of the two trace files reports (run seed-2 has thread 1 entering the step lock at seq 1; run seed-1 has thread 0 starting thread 2 there) |
| E — no Slice 1 regression | `cargo test -p rulite-test-xray`: 10 passed, 0 failed |

## Overhead (measured, not gated)

SpinWork — two threads × 20,000 empty `synchronized` increments
× 10 reps, the most step-dense workload possible (every operation
is a scheduler step, ~800k steps per run set), median of 5 wall
runs on the shared sandbox VM (~1.5 vCPU, noisy neighbours; agent
runs ranged 38–84 s):

| mode | median wall |
|---|---|
| native (no agent) | 0.31 s |
| agent + scheduler | 42.41 s |

≈ **136× on this adversarial micro-workload** (≈53 µs per
scheduler step under load). This is reported, not spun: the
spec's own estimate for full instrumentation was 5–50×, and this
spike's park/coordinator round-trip per step is the dominant
cost. Real tests do actual work between synchronisation points,
which amortises the step cost; optimising the step path
(batching, lock-free handoff) is future work, not a Slice 2
claim. The counter result was exact (400,000/400,000 increments)
in both modes.

## Known limits of Slice 2 (honest list)

- **Interception set is the spec's Slice 2 scope only:**
  `synchronized` (blocks and methods), `wait`/`notify`,
  `Thread.start`/`join`. No `java.util.concurrent` locks, no
  `park`/`unpark`, no volatile or field-access weaving — field
  events and the vector-clock race detector are Slice 3.
- **Thread bodies must be named `Runnable`/`Thread` classes**
  in the woven packages: their `run()` gets the begin/end hooks
  that make a child's first step scheduler-controlled. A lambda
  body's synthetic method gets its sync points woven but has no
  hooks; code it runs before its first sync point is outside
  the determinism model. (All fixtures use named classes.)
- **Timed variants lose their timeouts:** `wait(ms)`,
  `wait(ms, ns)`, `join(ms)`, `join(ms, ns)` are treated as
  untimed. A test that *relies* on a wait timeout expiring is
  timing-dependent by construction and out of v1 scope.
- **`java.util.Random` is not call-site woven.** Fixtures draw
  from `XRayRuntime.randomInt` (a seeded step). Weaving
  `Random`/`ThreadLocalRandom` construction and draw sites is
  mechanical future work; `System.currentTimeMillis/nanoTime`
  call sites *are* woven.
- **One fixture class per launcher invocation**, outcomes via
  `XRayRuntime.reportResult` from the fixture's `main` — this
  is a spike harness, not the JUnit extension of the spec's
  integration section.
- **Deadlock = abort, not exploration.** The bounded
  schedule-exploration/fuel question from the spec's open
  questions is still open; a deadlocking schedule is reported
  with its state dump and the run ends.
- The Slice 1 note about per-(run, test) row ranges in the
  snapshot loader is untouched by this slice and still open.

## How Slice 3 plugs in

Slice 3 consumes what this slice already emits: traces carry
`vc_hash` per event plus the full synchronisation event stream,
so the vector-clock race detector and the polluter/victim
runner are pure additions on the Slice 1 processor side, gated
against the fixtures built here (the planted race in
RacyCounter is the detector's first target: Slice 2 proves the
flip is schedule-controlled; Slice 3 must *name* it from the
trace alone).
