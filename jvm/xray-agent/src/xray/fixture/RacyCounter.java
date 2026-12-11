package xray.fixture;

import xray.agent.XRayRuntime;

/**
 * The planted-race fixture for the Slice 2 gate (issue #100).
 *
 * Two threads each perform a read-modify-write of {@code shared}
 * with NO synchronisation around the pair — a textbook lost-update
 * race. The empty {@code synchronized (step)} block between the read
 * and the write is only a scheduler step boundary (weaving turns it
 * into virtual lock/unlock steps); it does not protect
 * {@code shared}, which is read before it and written after it, in
 * different segments.
 *
 * Under the deterministic scheduler the interleaving of the two
 * segments is a pure function of the seed: some seeds serialise the
 * pair (final value 2, pass), others interleave read/read before
 * either write (final value 1, the lost update — fail). Same seed ⇒
 * byte-identical trace, so the flip is reproducible from the seed
 * alone and the two traces' first divergence is the exact event
 * where the schedules part.
 */
public class RacyCounter {

    private final Object step = new Object();
    private int shared;

    static final class Writer implements Runnable {
        private final RacyCounter c;
        Writer(RacyCounter c) { this.c = c; }

        @Override
        public void run() {
            int t = c.shared;              // racy read (segment 1)
            synchronized (c.step) {        // step boundary only — not protection
            }
            c.shared = t + 1;              // racy write (segment 2)
        }
    }

    public static void main(String[] args) throws Exception {
        RacyCounter c = new RacyCounter();
        Thread a = new Thread(new Writer(c));
        Thread b = new Thread(new Writer(c));
        a.start();
        b.start();
        a.join();
        b.join();
        XRayRuntime.reportResult(c.shared == 2);
    }
}
