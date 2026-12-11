package xray.fixture;

import xray.agent.XRayRuntime;

/**
 * Synchronisation-heavy workload for the instrumentation overhead
 * measurement (reported, not gated): two threads hammering one
 * monitor with an empty critical section, so nearly all wall time
 * is step/scheduler machinery under the agent and raw monitor cost
 * without it.
 *
 * Runs in two modes:
 * <ul>
 *   <li>Under the launcher (agent attached): one scheduler run per
 *       launcher repetition; {@code xray.spin.reps} must stay 1.</li>
 *   <li>Natively (no agent, no weaving): {@code main} loops
 *       {@code xray.spin.reps} times in-process, giving a same-JVM
 *       baseline with identical bytecode and no scheduler.</li>
 * </ul>
 * The counter is checked exactly in both modes — the virtual
 * monitor must not lose or duplicate a single increment.
 */
public class SpinWork {

    private final Object lockObj = new Object();
    private long count;

    static final class Spinner implements Runnable {
        private final SpinWork w;
        private final int iters;
        Spinner(SpinWork w, int iters) { this.w = w; this.iters = iters; }

        @Override
        public void run() {
            for (int i = 0; i < iters; i++) {
                synchronized (w.lockObj) {
                    w.count++;
                }
            }
        }
    }

    static void runOnce(int iters) throws Exception {
        SpinWork w = new SpinWork();
        Thread a = new Thread(new Spinner(w, iters));
        Thread b = new Thread(new Spinner(w, iters));
        a.start();
        b.start();
        a.join();
        b.join();
        if (w.count != 2L * iters) throw new AssertionError("count=" + w.count + " expected=" + (2L * iters));
        XRayRuntime.reportResult(true);
    }

    public static void main(String[] args) throws Exception {
        int iters = Integer.getInteger("xray.spin.iters", 2000);
        int reps = Integer.getInteger("xray.spin.reps", 1);
        for (int i = 0; i < reps; i++) runOnce(iters);
    }
}
