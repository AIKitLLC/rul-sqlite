# xray-agent — rul-test X-Ray, JVM side (issue #100, Slice 2)

The deterministic scheduler spike: a Java agent that weaves a
fixture's synchronisation points into calls to a central
deterministic scheduler, so a test execution becomes a pure
function of a seed and emits a trace in exactly the JSONL format
the Rust processor (`crates/test-xray`, Slice 1) consumes.

Layout (one module, kept separate from the Rust workspace — the
scheduler is a pure <em>writer</em> of Slice 1 traces):

```
src/xray/agent/     Scheduler, XRayRuntime (weaving callbacks),
                    XRayTransformer (ASM), XRayAgent, Launcher
src/xray/fixture/   RacyCounter (planted race), WaitNotifyBuffer,
                    ClockRandom, SpinWork (overhead workload)
build.sh            javac + pinned-ASM build (no Maven/Gradle)
run_gates.sh        the Slice 2 gate suite (see the design doc)
```

Build & gates:

```
./build.sh        # needs JDK 21+ (JAVA_HOME or PATH), curl
./run_gates.sh    # needs cargo + python3 as well
```

Design, measured overhead and v1 limits:
`docs/rul_test_xray_slice2_2026-12-10.md` in the repo root.
