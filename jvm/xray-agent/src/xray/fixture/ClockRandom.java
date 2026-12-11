package xray.fixture;

import xray.agent.XRayRuntime;

/**
 * Exercises the virtualised nondeterminism sources of Slice 2:
 * {@code System.currentTimeMillis()} call sites (woven to the
 * virtual clock) and {@link XRayRuntime#randomInt} (the seeded
 * fixture PRNG). Three threads read both; the values themselves are
 * schedule-dependent, so the fixture only asserts sanity — the
 * determinism claim is the replay gate's job (same seed ⇒ identical
 * TIME_READ / RANDOM_DRAW payloads in the trace, byte for byte).
 */
public class ClockRandom {

    static final class Reader implements Runnable {
        @Override
        public void run() {
            long t = System.currentTimeMillis();
            int r = XRayRuntime.randomInt(1000, "ClockRandom.java:reader");
            if (t < 0 || r < 0 || r >= 1000) throw new AssertionError("t=" + t + " r=" + r);
        }
    }

    public static void main(String[] args) throws Exception {
        Thread a = new Thread(new Reader());
        Thread b = new Thread(new Reader());
        long t0 = System.currentTimeMillis();
        int r0 = XRayRuntime.randomInt(1000, "ClockRandom.java:main");
        a.start();
        b.start();
        a.join();
        b.join();
        XRayRuntime.reportResult(t0 >= 0 && r0 >= 0 && r0 < 1000);
    }
}
