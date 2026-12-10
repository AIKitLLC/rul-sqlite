package xray.agent;

import java.util.ArrayList;
import java.util.Comparator;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantLock;

/**
 * Central deterministic scheduler — Slice 2 of the rul-test X-Ray
 * spec (issue #100, Layer 2).
 *
 * Model (CHESS-style, deliberately minimal):
 *
 * <ul>
 *   <li>Exactly one fixture thread holds the <em>turn</em> at a time
 *       and may execute woven (fixture) bytecode. Every woven
 *       synchronisation point is a <em>step</em>: the turn holder
 *       parks inside the scheduler and the coordinator chooses the
 *       next turn holder.</li>
 *   <li>The coordinator grants a new turn only at a
 *       <em>quiescent</em> state: no turn holder and every live
 *       thread parked in the scheduler, waiting in a virtual
 *       {@code wait()}, or finished. That quiescent state is the
 *       consistent cut the spec asks for — arrival order of threads
 *       at their step points therefore cannot influence the
 *       schedule.</li>
 *   <li>The choice among satisfiable candidates (sorted by thread
 *       id) is made by a SplitMix64 PRNG seeded from the run seed,
 *       so the grant order is a pure function of (seed, event
 *       history) and a run replays byte-identically from its seed
 *       alone.</li>
 *   <li>Fixture monitors are <em>virtual</em>: weaving rewrote
 *       {@code monitorenter}/{@code monitorexit} and
 *       {@code wait}/{@code notify} into scheduler calls, so fixture
 *       threads never block on a real JVM monitor. The only real
 *       blocking is on this scheduler's own condition, which the
 *       coordinator fully controls — no missed notifications, no
 *       physical monitor deadlock between fixture threads.</li>
 *   <li>Virtual time advances by exactly 1 per grant and by nothing
 *       else. {@code System.currentTimeMillis/nanoTime} call sites
 *       in woven classes read it.</li>
 * </ul>
 *
 * Events are emitted in grant order with {@code logical_seq}
 * assigned by emission order, in exactly the JSONL format the
 * Slice 1 crate ({@code crates/test-xray}) parses. Each event
 * carries a {@code vc_hash}: the emitting thread ticks its vector
 * clock for the event, after merging the clocks that the
 * synchronisation action publishes (lock release → acquire,
 * notify → waiter, thread start → child, join ← target). Full
 * happens-before <em>analysis</em> is Slice 3; Slice 2 only captures
 * the clocks faithfully.
 *
 * Deadlock (quiescent, unfinished threads, no satisfiable
 * candidate) is detected and aborts the run deterministically
 * instead of hanging; a wall-clock watchdog (failure path only)
 * aborts a run whose fixture threads never reach quiescence.
 */
public final class Scheduler {

    /** Thrown into parked fixture threads when a run aborts. */
    public static final class Abort extends RuntimeException {
        Abort(String msg) { super(msg); }
    }

    /** SplitMix64 — small, fast, fully deterministic PRNG. */
    static final class SplitMix64 {
        private long state;
        SplitMix64(long seed) { this.state = seed; }
        long next() {
            long z = (state += 0x9E3779B97F4A7C15L);
            z = (z ^ (z >>> 30)) * 0xBF58476D1CE4E5B9L;
            z = (z ^ (z >>> 27)) * 0x94D049BB133111EBL;
            return z ^ (z >>> 31);
        }
        int nextInt(int bound) { return (int) ((next() >>> 1) % bound); }
    }

    private enum Phase { REGISTERED, RUNNING, PARKED, WAITING, FINISHED }
    private enum Cond { CONTINUE, ACQUIRE, JOIN }

    private static final class TState {
        final int id;
        Thread thread;                 // real thread (main set at registration)
        Phase phase = Phase.REGISTERED;
        Cond cond = Cond.CONTINUE;     // pending condition while PARKED
        Object condObject;             // ACQUIRE: the lock object
        int condTarget;                // JOIN: target thread id
        long[] clock = new long[0];    // vector clock, grown on registration
        // wait() bookkeeping
        Object waitObject;
        int waitSavedCount;
        long[] notifyMergeClock;
        TState(int id) { this.id = id; }
    }

    private static final class LockState {
        int owner = -1;
        int count = 0;
        long[] lastReleaseClock = new long[0];
    }

    private final long seed;
    private final String runId;
    private final String testId;
    private final SplitMix64 choiceRng;
    private final SplitMix64 fixtureRng;

    private final ReentrantLock mu = new ReentrantLock();
    private final Condition changed = mu.newCondition();

    private final List<TState> threads = new ArrayList<>();      // index = thread id
    private final Map<Thread, TState> byThread = new IdentityHashMap<>();
    private final Map<Object, LockState> locks = new IdentityHashMap<>();
    private final Map<Object, List<Integer>> waiters = new IdentityHashMap<>();
    private final Map<Object, Integer> objectIds = new IdentityHashMap<>();
    private int nextObjectId = 1;

    private int turnHolder = -1;
    private long virtualClock = 0;
    private long seq = 0;
    private final StringBuilder trace = new StringBuilder();
    private int eventCount = 0;

    private Boolean outcome;           // null until reportResult
    private boolean aborted;
    private String abortReason;
    private boolean done;
    private final Thread coordinator;
    private final long startNanos = System.nanoTime();
    private static final long WATCHDOG_NANOS = 120_000_000_000L; // 120 s, failure path only

    public Scheduler(long seed, String runId, String testId) {
        this.seed = seed;
        this.runId = runId;
        this.testId = testId;
        this.choiceRng = new SplitMix64(seed);
        this.fixtureRng = new SplitMix64(seed ^ 0x5DEECE66DL);
        this.coordinator = new Thread(this::coordinate, "xray-coordinator");
        this.coordinator.setDaemon(true);
    }

    public void start() { coordinator.start(); }

    // ------------------------------------------------------------------
    // Registration
    // ------------------------------------------------------------------

    private TState newThread(Thread real) {
        TState t = new TState(threads.size());
        t.thread = real;
        threads.add(t);
        if (real != null) byThread.put(real, t);
        // Grow every vector clock so index t.id exists everywhere.
        for (TState o : threads) {
            if (o.clock.length < threads.size()) {
                long[] bigger = new long[threads.size()];
                System.arraycopy(o.clock, 0, bigger, 0, o.clock.length);
                o.clock = bigger;
            }
        }
        return t;
    }

    /** Register the thread that will run the fixture's main (id 0, starts with the turn). */
    public void registerMain(Thread real) {
        mu.lock();
        try {
            TState t = newThread(real);
            t.phase = Phase.RUNNING;
            turnHolder = t.id;
            changed.signalAll();
        } finally { mu.unlock(); }
    }

    private TState me() {
        TState t = byThread.get(Thread.currentThread());
        if (t == null) {
            throw new IllegalStateException(
                "X-Ray: unregistered thread " + Thread.currentThread().getName()
                + " hit a scheduler point (thread bodies must be woven run() methods in v1)");
        }
        return t;
    }

    // ------------------------------------------------------------------
    // Coordinator
    // ------------------------------------------------------------------

    private boolean allFinished() {
        for (TState t : threads) if (t.phase != Phase.FINISHED) return false;
        return !threads.isEmpty();
    }

    private boolean quiescent() {
        if (turnHolder != -1) return false;
        for (TState t : threads) {
            if (t.phase == Phase.RUNNING || t.phase == Phase.REGISTERED) return false;
        }
        return true;
    }

    private boolean satisfiable(TState t) {
        switch (t.cond) {
            case CONTINUE: return true;
            case ACQUIRE: {
                LockState ls = locks.get(t.condObject);
                return ls == null || ls.owner == -1 || ls.owner == t.id;
            }
            case JOIN: {
                return t.condTarget < threads.size()
                    && threads.get(t.condTarget).phase == Phase.FINISHED;
            }
            default: return false;
        }
    }

    private void coordinate() {
        mu.lock();
        try {
            while (!done) {
                if (allFinished()) { done = true; changed.signalAll(); break; }
                if (System.nanoTime() - startNanos > WATCHDOG_NANOS) {
                    abortLocked("watchdog timeout (fixture threads never reached quiescence)");
                    break;
                }
                // The !threads.isEmpty() guard matters: before the
                // launcher registers main, an empty thread list is
                // vacuously "quiescent" with no candidates — treating
                // that as deadlock was a real startup race (the
                // coordinator can run before registerMain).
                if (!threads.isEmpty() && quiescent()) {
                    List<TState> cands = new ArrayList<>();
                    for (TState t : threads) {
                        if (t.phase == Phase.PARKED && satisfiable(t)) cands.add(t);
                    }
                    if (cands.isEmpty()) {
                        // Unfinished threads exist (allFinished was false)
                        // but nobody can move: a genuine schedule deadlock.
                        abortLocked("deadlock: quiescent with no satisfiable candidate");
                        break;
                    }
                    cands.sort(Comparator.comparingInt(t -> t.id));
                    TState next = cands.get(choiceRng.nextInt(cands.size()));
                    virtualClock++;
                    next.phase = Phase.RUNNING;
                    turnHolder = next.id;
                    changed.signalAll();
                }
                try {
                    changed.awaitNanos(10_000_000L); // 10 ms poll also serves the watchdog
                } catch (InterruptedException ie) {
                    Thread.currentThread().interrupt();
                    abortLocked("coordinator interrupted");
                    break;
                }
            }
        } finally { mu.unlock(); }
    }

    private void abortLocked(String reason) {
        // Include a full state dump: a deadlock report that cannot say
        // who was parked on what is not actionable (this dump is what
        // diagnosed the seed-2 false deadlock during development).
        StringBuilder dump = new StringBuilder(reason).append(" | turnHolder=").append(turnHolder);
        for (TState t : threads) {
            dump.append(" | t").append(t.id).append('=').append(t.phase);
            if (t.phase == Phase.PARKED) {
                dump.append('/').append(t.cond);
                if (t.cond == Cond.ACQUIRE) {
                    LockState ls = locks.get(t.condObject);
                    dump.append("(owner=").append(ls == null ? -2 : ls.owner).append(')');
                }
                if (t.cond == Cond.JOIN) dump.append("(target=").append(t.condTarget).append(')');
            }
        }
        aborted = true;
        abortReason = dump.toString();
        done = true;
        changed.signalAll();
    }

    /** Block until the coordinator finishes (all fixture threads FINISHED or abort). */
    public void awaitDone() {
        mu.lock();
        try {
            while (!done) {
                try { changed.await(); }
                catch (InterruptedException ie) { Thread.currentThread().interrupt(); return; }
            }
        } finally { mu.unlock(); }
        try { coordinator.join(5_000); } catch (InterruptedException ie) { Thread.currentThread().interrupt(); }
    }

    // ------------------------------------------------------------------
    // Parking primitive. Caller must hold mu. Releases the turn,
    // records the pending condition, waits until granted (RUNNING).
    // ------------------------------------------------------------------

    private void parkLocked(TState me, Cond cond, Object obj, int target) {
        me.cond = cond;
        me.condObject = obj;
        me.condTarget = target;
        me.phase = Phase.PARKED;
        if (turnHolder == me.id) turnHolder = -1;
        changed.signalAll();
        while (me.phase != Phase.RUNNING) {
            if (aborted) throw new Abort(abortReason);
            try { changed.await(); }
            catch (InterruptedException ie) {
                Thread.currentThread().interrupt();
                throw new Abort("interrupted while parked");
            }
        }
    }

    private void park(TState me, Cond cond, Object obj, int target) {
        mu.lock();
        try { parkLocked(me, cond, obj, target); }
        finally { mu.unlock(); }
    }

    // ------------------------------------------------------------------
    // Vector clocks + event emission. Callers hold mu (via the public
    // entry points below) and are the turn holder or a woken grantee,
    // so emission order == grant order.
    // ------------------------------------------------------------------

    private static void mergeInto(long[] dst, long[] src) {
        int n = Math.min(dst.length, src.length);
        for (int i = 0; i < n; i++) if (src[i] > dst[i]) dst[i] = src[i];
    }

    private static long hashClock(long[] clock) {
        SplitMix64 h = new SplitMix64(0x243F6A8885A308D3L);
        for (long v : clock) { h.state ^= v + 0x9E3779B97F4A7C15L; h.next(); }
        return h.next();
    }

    private int objectId(Object o) {
        Integer id = objectIds.get(o);
        if (id == null) { id = nextObjectId++; objectIds.put(o, id); }
        return id;
    }

    private void emitLocked(TState t, String kind, int objectId, long payload, String loc) {
        t.clock[t.id]++; // tick for this event
        long vc = hashClock(t.clock);
        trace.append("{\"run\":\"").append(esc(runId))
             .append("\",\"test\":\"").append(esc(testId))
             .append("\",\"thread\":").append(t.id)
             .append(",\"seq\":").append(seq++)
             .append(",\"kind\":\"").append(kind)
             .append("\",\"object\":").append(objectId)
             .append(",\"field\":0")
             .append(",\"loc\":\"").append(esc(loc))
             .append("\",\"vc\":").append(Long.toUnsignedString(vc))
             .append(",\"payload\":").append(payload)
             .append("}\n");
        eventCount++;
    }

    private static String esc(String s) {
        StringBuilder b = new StringBuilder(s.length() + 8);
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c == '"' || c == '\\') b.append('\\');
            b.append(c);
        }
        return b.toString();
    }

    // ------------------------------------------------------------------
    // Scheduler points (called from XRayRuntime, i.e. from woven code)
    // ------------------------------------------------------------------

    /** Woven {@code run()} entry: arrive and park until first granted. No event. */
    public void threadBegin() {
        mu.lock();
        try {
            TState me = me();
            parkLocked(me, Cond.CONTINUE, null, -1);
        } finally { mu.unlock(); }
    }

    /** Woven {@code run()} exit (normal or abrupt): the thread is finished. */
    public void threadEnd() {
        mu.lock();
        try {
            TState me = me();
            emitLocked(me, "THREAD_END", 0, 0, "");
            me.phase = Phase.FINISHED;
            if (turnHolder == me.id) turnHolder = -1;
            changed.signalAll();
        } finally { mu.unlock(); }
    }

    /** Launcher-side: the fixture main returned; thread 0 is finished. */
    public void finishMain() {
        mu.lock();
        try {
            TState main = threads.get(0);
            main.phase = Phase.FINISHED;
            if (turnHolder == main.id) turnHolder = -1;
            changed.signalAll();
        } finally { mu.unlock(); }
    }

    /**
     * Woven {@code Thread.start()} call site. Registration + the
     * THREAD_START event happen at arrival (the caller holds the
     * turn, so arrival order is grant order); the real start and the
     * caller's park happen in {@link XRayRuntime} right after.
     */
    public int beforeThreadStart(Thread child, String loc) {
        mu.lock();
        try {
            TState parent = me();
            TState c = newThread(child);
            // The child inherits the parent's clock at the start edge.
            System.arraycopy(parent.clock, 0, c.clock, 0, Math.min(parent.clock.length, c.clock.length));
            emitLocked(parent, "THREAD_START", objectId(child), c.id, loc);
            return c.id;
        } finally { mu.unlock(); }
    }

    /** Park the current (turn-holding) thread with an always-satisfiable condition. */
    public void parkContinue() {
        park(me(), Cond.CONTINUE, null, -1);
    }

    /** Woven {@code Thread.join()} call site: park until the target is FINISHED. */
    public void threadJoin(Thread target, String loc) {
        TState me = me();
        TState tgt = byThread.get(target);
        int targetId = (tgt == null) ? -1 : tgt.id;
        if (targetId == -1) return; // never started under the scheduler: real join() decides
        park(me, Cond.JOIN, null, targetId);
        mu.lock();
        try {
            mergeInto(me.clock, threads.get(targetId).clock);
            emitLocked(me, "THREAD_JOIN", objectId(target), targetId, loc);
        } finally { mu.unlock(); }
    }

    /** Virtual monitor enter (rewritten monitorenter / synchronized method entry). */
    public void lock(Object obj, String loc) {
        TState me = me();
        park(me, Cond.ACQUIRE, obj, -1);
        mu.lock();
        try {
            LockState ls = locks.computeIfAbsent(obj, k -> new LockState());
            if (ls.owner != -1 && ls.owner != me.id) {
                throw new AssertionError("coordinator granted ACQUIRE on a held lock");
            }
            if (ls.owner == -1) { ls.owner = me.id; ls.count = 1; }
            else { ls.count++; }
            mergeInto(me.clock, ls.lastReleaseClock);
            emitLocked(me, "MONITOR_ENTER", objectId(obj), ls.count, loc);
        } finally { mu.unlock(); }
    }

    /** Virtual monitor exit (rewritten monitorexit / synchronized method exit). */
    public void unlock(Object obj, String loc) {
        mu.lock();
        try {
            TState me = me();
            LockState ls = locks.get(obj);
            if (ls == null || ls.owner != me.id) {
                throw new IllegalMonitorStateException("unlock by non-owner at " + loc);
            }
            ls.count--;
            int after = ls.count;
            if (after == 0) {
                ls.owner = -1;
                ls.lastReleaseClock = me.clock.clone();
            }
            emitLocked(me, "MONITOR_EXIT", objectId(obj), after, loc);
            parkLocked(me, Cond.CONTINUE, null, -1);
        } finally { mu.unlock(); }
    }

    /** Virtual {@code Object.wait()}: release the lock, sleep until notified, re-acquire. */
    public void doWait(Object obj, String loc) {
        mu.lock();
        try {
            TState me = me();
            LockState ls = locks.get(obj);
            if (ls == null || ls.owner != me.id) {
                throw new IllegalMonitorStateException("wait by non-owner at " + loc);
            }
            int saved = ls.count;
            ls.count = 0;
            ls.owner = -1;
            ls.lastReleaseClock = me.clock.clone();
            emitLocked(me, "WAIT", objectId(obj), saved, loc);
            me.waitObject = obj;
            me.waitSavedCount = saved;
            me.notifyMergeClock = null;
            me.phase = Phase.WAITING;
            if (turnHolder == me.id) turnHolder = -1;
            waiters.computeIfAbsent(obj, k -> new ArrayList<>()).add(me.id);
            changed.signalAll();
            // Sleep until the coordinator flips us to RUNNING (via a
            // notify making us PARKED/ACQUIRE, then a grant).
            while (me.phase != Phase.RUNNING) {
                if (aborted) throw new Abort(abortReason);
                try { changed.await(); }
                catch (InterruptedException ie) {
                    Thread.currentThread().interrupt();
                    throw new Abort("interrupted while waiting");
                }
            }
            // Granted with the lock free (coordinator's ACQUIRE check):
            // re-acquire with the saved hold count.
            LockState ls2 = locks.computeIfAbsent(obj, k -> new LockState());
            if (ls2.owner != -1 && ls2.owner != me.id) {
                throw new AssertionError("coordinator granted WAIT re-acquire on a held lock");
            }
            ls2.owner = me.id;
            ls2.count = saved;
            mergeInto(me.clock, ls2.lastReleaseClock);
            if (me.notifyMergeClock != null) mergeInto(me.clock, me.notifyMergeClock);
            emitLocked(me, "WAIT_RETURN", objectId(obj), saved, loc);
        } finally { mu.unlock(); }
    }

    /** Virtual {@code Object.notify()/notifyAll()}. */
    public void doNotify(Object obj, boolean all, String loc) {
        mu.lock();
        try {
            TState me = me();
            LockState ls = locks.get(obj);
            if (ls == null || ls.owner != me.id) {
                throw new IllegalMonitorStateException("notify by non-owner at " + loc);
            }
            List<Integer> ws = waiters.get(obj);
            int woken = 0;
            if (ws != null && !ws.isEmpty()) {
                List<Integer> targets = new ArrayList<>();
                if (all) { targets.addAll(ws); ws.clear(); }
                else {
                    // Java leaves the choice to the JVM; we pick the
                    // lowest thread id so the schedule stays a pure
                    // function of the seed.
                    int lowest = Integer.MAX_VALUE;
                    for (int id : ws) lowest = Math.min(lowest, id);
                    targets.add(lowest);
                    ws.remove(Integer.valueOf(lowest));
                }
                for (int id : targets) {
                    TState w = threads.get(id);
                    w.phase = Phase.PARKED;
                    w.cond = Cond.ACQUIRE;
                    w.condObject = obj;
                    w.notifyMergeClock = me.clock.clone();
                    woken++;
                }
            }
            emitLocked(me, all ? "NOTIFY_ALL" : "NOTIFY", objectId(obj), woken, loc);
            parkLocked(me, Cond.CONTINUE, null, -1);
        } finally { mu.unlock(); }
    }

    /** Woven {@code System.currentTimeMillis()} call site: a step that reads virtual time. */
    public long timeRead(String loc) {
        mu.lock();
        try {
            TState me = me();
            long now = virtualClock;
            emitLocked(me, "TIME_READ", 0, now, loc);
            parkLocked(me, Cond.CONTINUE, null, -1);
            return now;
        } finally { mu.unlock(); }
    }

    /** Seeded fixture randomness: a step that draws from the run's fixture PRNG. */
    public int randomInt(int bound, String loc) {
        if (bound <= 0) throw new IllegalArgumentException("bound must be positive");
        mu.lock();
        try {
            TState me = me();
            int v = fixtureRng.nextInt(bound);
            emitLocked(me, "RANDOM_DRAW", 0, v, loc);
            parkLocked(me, Cond.CONTINUE, null, -1);
            return v;
        } finally { mu.unlock(); }
    }

    /** Called by the fixture main (via XRayRuntime) to record its outcome. */
    public void reportResult(boolean passed) {
        mu.lock();
        try { outcome = passed; }
        finally { mu.unlock(); }
    }

    // ------------------------------------------------------------------
    // Results for the launcher
    // ------------------------------------------------------------------

    public boolean isAborted() { return aborted; }
    public String abortReason() { return abortReason; }
    public int eventCount() { return eventCount; }

    /** "pass" / "fail" / "deadlock" / "error" (no outcome reported). */
    public String outcome() {
        if (aborted) return "deadlock";
        if (outcome == null) return "error";
        return outcome ? "pass" : "fail";
    }

    /** The full JSONL trace: event lines plus the result line, exactly as Slice 1 parses. */
    public String traceJsonl() {
        StringBuilder b = new StringBuilder(trace);
        b.append("{\"type\":\"result\",\"run\":\"").append(esc(runId))
         .append("\",\"test\":\"").append(esc(testId))
         .append("\",\"outcome\":\"").append("pass".equals(outcome()) ? "pass" : "fail")
         .append("\"}\n");
        return b.toString();
    }
}
