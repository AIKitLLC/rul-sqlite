#!/usr/bin/env bash
# Slice 2 gates (issue #100). Every gate is hard: any failure makes
# the script exit non-zero and the PR stays Draft.
#
#   A  replay identity: RacyCounter, seed 42, 1000 in-process reps
#      -> exactly 1 distinct trace hash, no deadlock/error outcomes
#   B  replay identity: WaitNotifyBuffer, seed 7, 200 reps
#      -> 1 distinct hash, all outcomes pass (content is determined)
#   C  replay identity: ClockRandom, seed 9, 200 reps
#      -> 1 distinct hash, all outcomes pass
#   D  seed divergence: scan seeds 1..60 of RacyCounter for a pass
#      seed and a fail seed (the planted race flipping), write both
#      traces, and check that Slice 1's first_divergence (frame
#      path, via the xray_verify example) reports exactly the
#      position a naive line diff of the two files reports
#   E  no regression: cargo test -p rulite-test-xray (Slice 1 gates)
#   F  overhead (REPORTED, not gated): SpinWork wall time, agent vs
#      native, median of 5
#
# Requires: JDK 21+ (JAVA_HOME or PATH), cargo, python3, curl.
set -uo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
JAVA=java
[ -n "${JAVA_HOME:-}" ] && JAVA="$JAVA_HOME/bin/java"
REPO_ROOT=$(cd ../.. && pwd)
WORK=traces
mkdir -p "$WORK"
FAILURES=0

note()  { echo; echo "== $* =="; }
fail()  { echo "GATE FAIL: $*"; FAILURES=$((FAILURES + 1)); }
pass()  { echo "gate ok: $*"; }

./build.sh || { echo "build failed"; exit 1; }
CP="build/classes:build/xray-agent.jar:.deps/asm-9.7.1.jar:.deps/asm-commons-9.7.1.jar"
run_launcher() { timeout 900 "$JAVA" -javaagent:build/xray-agent.jar=pkgs=xray.fixture -cp "$CP" xray.agent.Launcher "$@"; }

# --- Gate A -------------------------------------------------------------
note "A: RacyCounter seed 42, 1000 reps, byte-identical traces"
OUT=$(run_launcher --fixture xray.fixture.RacyCounter --seed 42 --reps 1000 --run-id replay)
UNIQ=$(echo "$OUT" | grep -o 'sha256=[0-9a-f]*' | sort -u | wc -l)
BAD=$(echo "$OUT" | grep -c 'outcome=\(deadlock\|error\)' || true)
REPS=$(echo "$OUT" | grep -c '^rep ')
echo "reps=$REPS distinct_hashes=$UNIQ bad_outcomes=$BAD"
[ "$REPS" = 1000 ] && [ "$UNIQ" = 1 ] && [ "$BAD" = 0 ] \
    && pass "A" || fail "A (reps=$REPS uniq=$UNIQ bad=$BAD)"

# --- Gate B -------------------------------------------------------------
note "B: WaitNotifyBuffer seed 7, 200 reps, identical + all pass"
OUT=$(run_launcher --fixture xray.fixture.WaitNotifyBuffer --seed 7 --reps 200 --run-id replay)
UNIQ=$(echo "$OUT" | grep -o 'sha256=[0-9a-f]*' | sort -u | wc -l)
PASSES=$(echo "$OUT" | grep -c 'outcome=pass' || true)
echo "distinct_hashes=$UNIQ passes=$PASSES/200"
[ "$UNIQ" = 1 ] && [ "$PASSES" = 200 ] && pass "B" || fail "B (uniq=$UNIQ passes=$PASSES)"

# --- Gate C -------------------------------------------------------------
note "C: ClockRandom seed 9, 200 reps, identical + all pass"
OUT=$(run_launcher --fixture xray.fixture.ClockRandom --seed 9 --reps 200 --run-id replay)
UNIQ=$(echo "$OUT" | grep -o 'sha256=[0-9a-f]*' | sort -u | wc -l)
PASSES=$(echo "$OUT" | grep -c 'outcome=pass' || true)
echo "distinct_hashes=$UNIQ passes=$PASSES/200"
[ "$UNIQ" = 1 ] && [ "$PASSES" = 200 ] && pass "C" || fail "C (uniq=$UNIQ passes=$PASSES)"

# --- Gate D -------------------------------------------------------------
note "D: seed scan for the planted race flip + Slice 1 first-divergence cross-check"
PASS_SEED=""; FAIL_SEED=""
for s in $(seq 1 60); do
    LINE=$(run_launcher --fixture xray.fixture.RacyCounter --seed "$s" --reps 1 --run-id "seed-$s")
    case "$LINE" in
        *"outcome=pass"*) [ -z "$PASS_SEED" ] && PASS_SEED=$s ;;
        *"outcome=fail"*) [ -z "$FAIL_SEED" ] && FAIL_SEED=$s ;;
        *) fail "D (seed $s gave unexpected outcome: $LINE)"; break ;;
    esac
    [ -n "$PASS_SEED" ] && [ -n "$FAIL_SEED" ] && break
done
echo "pass_seed=$PASS_SEED fail_seed=$FAIL_SEED"
if [ -n "$PASS_SEED" ] && [ -n "$FAIL_SEED" ]; then
    run_launcher --fixture xray.fixture.RacyCounter --seed "$PASS_SEED" --reps 1 \
        --run-id "seed-$PASS_SEED" --write-rep 0 --write-file "$WORK/pass.jsonl" >/dev/null
    run_launcher --fixture xray.fixture.RacyCounter --seed "$FAIL_SEED" --reps 1 \
        --run-id "seed-$FAIL_SEED" --write-rep 0 --write-file "$WORK/fail.jsonl" >/dev/null
    NAIVE=$(python3 - "$WORK/pass.jsonl" "$WORK/fail.jsonl" <<'PY'
import re, sys
def events(path):
    out = []
    for line in open(path):
        line = line.strip()
        if not line or '"type":"result"' in line:
            continue
        out.append(re.sub(r'"run":"[^"]*",', '', line))
    return out
a, b = events(sys.argv[1]), events(sys.argv[2])
n = min(len(a), len(b))
pos = next((i for i in range(n) if a[i] != b[i]), n)
print(pos)
PY
)
    (cd "$REPO_ROOT" && cargo build -q -p rulite-test-xray --example xray_verify) \
        || fail "D (cargo build of xray_verify failed)"
    VERIFIER_OUT=$("$REPO_ROOT/target/debug/examples/xray_verify" \
        "$WORK/pass.jsonl" "$WORK/fail.jsonl" xray.fixture.RacyCounter "seed-$PASS_SEED" "seed-$FAIL_SEED")
    echo "naive_diff_position=$NAIVE"
    echo "verifier: $VERIFIER_OUT"
    VPOS=$(echo "$VERIFIER_OUT" | head -1 | grep -o 'position=[0-9]*' | cut -d= -f2)
    VKIND=$(echo "$VERIFIER_OUT" | head -1 | grep -o 'kind=[A-Za-z]*' | cut -d= -f2)
    [ "$VPOS" = "$NAIVE" ] && [ "$VKIND" = "EventMismatch" ] \
        && pass "D" || fail "D (verifier position=$VPOS kind=$VKIND, naive=$NAIVE)"
else
    fail "D (no pass/fail seed pair found in 1..60)"
fi

# --- Gate E -------------------------------------------------------------
note "E: cargo test -p rulite-test-xray (Slice 1 regression)"
if (cd "$REPO_ROOT" && cargo test -q -p rulite-test-xray 2>&1 | tail -5); then
    (cd "$REPO_ROOT" && cargo test -q -p rulite-test-xray >/dev/null 2>&1) \
        && pass "E" || fail "E (cargo test failed)"
else
    fail "E (cargo test failed)"
fi

# --- Gate F (reported only) ----------------------------------------------
note "F: SpinWork overhead (reported, not gated) — iters=20000, reps=10, median of 5 wall seconds"
median5() { python3 -c 'import sys; v=sorted(float(x) for x in sys.argv[1:]); print(v[len(v)//2])' "$@"; }
AGENT_TIMES=""; NATIVE_TIMES=""
for i in 1 2 3 4 5; do
    T0=$(date +%s.%N)
    timeout 900 "$JAVA" -Dxray.spin.iters=20000 -javaagent:build/xray-agent.jar=pkgs=xray.fixture \
        -cp "$CP" xray.agent.Launcher --fixture xray.fixture.SpinWork --seed 1 --reps 10 --run-id spin >/dev/null
    T1=$(date +%s.%N)
    AGENT_TIMES="$AGENT_TIMES $(python3 -c "print($T1 - $T0)")"
    T0=$(date +%s.%N)
    timeout 900 "$JAVA" -Dxray.spin.iters=20000 -Dxray.spin.reps=10 -cp "build/classes" xray.fixture.SpinWork
    T1=$(date +%s.%N)
    NATIVE_TIMES="$NATIVE_TIMES $(python3 -c "print($T1 - $T0)")"
done
AM=$(median5 $AGENT_TIMES); NM=$(median5 $NATIVE_TIMES)
echo "agent wall (5 runs):$AGENT_TIMES -> median ${AM}s"
echo "native wall (5 runs):$NATIVE_TIMES -> median ${NM}s"
python3 -c "print(f'overhead ratio (agent/native, includes JVM start on both sides): {$AM/$NM:.1f}x')"

echo
if [ "$FAILURES" = 0 ]; then echo "ALL GATES PASS"; else echo "$FAILURES GATE(S) FAILED"; exit 1; fi
