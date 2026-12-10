package xray.agent;

/**
 * Static callbacks that woven fixture bytecode calls. This class is
 * the entire surface between instrumented code and the scheduler:
 * weaving (see {@link XRayTransformer}) rewrites fixture
 * synchronisation into calls here, and every call is one scheduler
 * step in the active {@link Scheduler}.
 *
 * When no scheduler is active ({@link #current} == null) the fixture
 * is running uninstrumented in practice — but note the weaving only
 * happens when the agent is attached, so without the agent these
 * methods are only reachable through explicit fixture calls
 * ({@link #reportResult}, {@link #randomInt}); those degrade to
 * no-ops / a plain PRNG so fixtures can also run as a native
 * baseline for overhead measurement.
 */
public final class XRayRuntime {

    /** The scheduler of the run currently executing on this JVM, set by the launcher. */
    public static volatile Scheduler current;

    private static Scheduler req() {
        Scheduler s = current;
        if (s == null) throw new IllegalStateException("X-Ray scheduler is not active");
        return s;
    }

    private XRayRuntime() {}

    // -- virtual monitors -------------------------------------------------

    public static void lock(Object obj, String loc)   { req().lock(obj, loc); }
    public static void unlock(Object obj, String loc) { req().unlock(obj, loc); }

    public static void doWait(Object obj, String loc) { req().doWait(obj, loc); }

    /** Timed waits: v1 treats the timeout as absent (fixtures must not rely on it). */
    public static void doWait(Object obj, long timeout, String loc) { req().doWait(obj, loc); }
    /** Timed waits: v1 treats the timeout as absent (fixtures must not rely on it). */
    public static void doWait(Object obj, long timeout, int nanos, String loc) { req().doWait(obj, loc); }

    public static void doNotify(Object obj, String loc)    { req().doNotify(obj, false, loc); }
    public static void doNotifyAll(Object obj, String loc) { req().doNotify(obj, true, loc); }

    // -- threads ------------------------------------------------------------

    /**
     * Replaces a woven {@code Thread.start()} call site: registers
     * the child with the scheduler (THREAD_START event, deterministic
     * child id), starts the real thread, then parks the caller as its
     * step. The child's woven {@code run()} begins with
     * {@link #threadBegin()}, so it cannot pass its first step before
     * the scheduler grants it.
     */
    public static void threadStart(Thread t, String loc) {
        Scheduler s = req();
        s.beforeThreadStart(t, loc);
        t.start();
        s.parkContinue();
    }

    /**
     * Replaces a woven {@code Thread.join()} call site: parks until
     * the target is finished <em>in the schedule</em>, emits
     * THREAD_JOIN, then performs the real join (which returns
     * promptly — the target's {@code run()} has already exited its
     * woven body).
     */
    public static void threadJoin(Thread t, String loc) {
        req().threadJoin(t, loc);
        try { t.join(); }
        catch (InterruptedException ie) { Thread.currentThread().interrupt(); }
    }

    /** Woven {@code run()} entry. */
    public static void threadBegin() { Scheduler s = current; if (s != null) s.threadBegin(); }

    /** Woven {@code run()} exit (any opcode). */
    public static void threadEnd()   { Scheduler s = current; if (s != null) s.threadEnd(); }

    // -- virtualised nondeterminism ------------------------------------------

    /** Replaces a woven {@code System.currentTimeMillis()} call site. */
    public static long virtualTimeMillis(String loc) { return req().timeRead(loc); }

    /** Replaces a woven {@code System.nanoTime()} call site (virtual clock × 10^6). */
    public static long virtualNanoTime(String loc)   { return req().timeRead(loc) * 1_000_000L; }

    /**
     * Seeded randomness for fixtures (a scheduler step). Without an
     * active scheduler it falls back to a fixed-seed PRNG so the
     * fixture still runs natively.
     */
    public static int randomInt(int bound, String loc) {
        Scheduler s = current;
        if (s != null) return s.randomInt(bound, loc);
        return new Scheduler.SplitMix64(42L).nextInt(bound);
    }

    /** Fixture outcome reporting; a no-op without an active scheduler. */
    public static void reportResult(boolean passed) {
        Scheduler s = current;
        if (s != null) s.reportResult(passed);
    }
}
