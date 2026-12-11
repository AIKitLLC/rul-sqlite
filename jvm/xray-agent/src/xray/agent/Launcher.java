package xray.agent;

import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;

/**
 * Runs a fixture's {@code public static void main(String[])} under a
 * fresh {@link Scheduler} per repetition, in-process, and prints one
 * summary line per repetition:
 *
 * <pre>rep &lt;i&gt; sha256=&lt;hex of the trace bytes&gt; events=&lt;n&gt; outcome=&lt;pass|fail|deadlock|error&gt;</pre>
 *
 * All repetitions of a seed use the same run id, so byte-identical
 * traces are directly comparable by hash — that is the Slice 2
 * replay gate. A chosen repetition's full trace can be written out
 * ({@code --write-rep}/{@code --write-file}) for the Slice 1
 * processor to verify (first-divergence via the crate's
 * {@code xray_verify} example).
 *
 * <pre>
 *   --fixture &lt;fqcn&gt;   fixture class with a main method (required)
 *   --seed &lt;n&gt;         scheduler seed (default 1)
 *   --reps &lt;n&gt;         repetitions (default 1)
 *   --run-id &lt;id&gt;      run id written into the trace (default "replay")
 *   --write-rep &lt;i&gt;    repetition index whose trace is written out
 *   --write-file &lt;path&gt; where to write it
 * </pre>
 */
public final class Launcher {

    private Launcher() {}

    public static void main(String[] args) throws Exception {
        String fixture = null;
        long seed = 1;
        int reps = 1;
        String runId = "replay";
        int writeRep = -1;
        Path writeFile = null;
        for (int i = 0; i < args.length; i++) {
            switch (args[i]) {
                case "--fixture":    fixture = args[++i]; break;
                case "--seed":       seed = Long.parseLong(args[++i]); break;
                case "--reps":       reps = Integer.parseInt(args[++i]); break;
                case "--run-id":     runId = args[++i]; break;
                case "--write-rep":  writeRep = Integer.parseInt(args[++i]); break;
                case "--write-file": writeFile = Path.of(args[++i]); break;
                default: throw new IllegalArgumentException("unknown arg " + args[i]);
            }
        }
        if (fixture == null) throw new IllegalArgumentException("--fixture is required");

        Class<?> cls = Class.forName(fixture);
        Method fixtureMain = cls.getMethod("main", String[].class);
        String testId = fixture;

        for (int rep = 0; rep < reps; rep++) {
            Scheduler sched = new Scheduler(seed, runId, testId);
            XRayRuntime.current = sched;
            sched.registerMain(Thread.currentThread());
            sched.start();
            Throwable error = null;
            try {
                fixtureMain.invoke(null, (Object) new String[0]);
            } catch (InvocationTargetException ite) {
                error = ite.getCause();
            } finally {
                sched.finishMain();
            }
            sched.awaitDone();
            XRayRuntime.current = null;

            String trace = sched.traceJsonl();
            String sha = sha256(trace);
            String outcome = sched.outcome();
            if (error != null && outcome.equals("pass")) outcome = "error";
            System.out.println("rep " + rep + " sha256=" + sha
                + " events=" + sched.eventCount() + " outcome=" + outcome
                + (sched.isAborted() ? " abort=\"" + sched.abortReason() + "\"" : "")
                + (error != null ? " error=\"" + error + "\"" : ""));
            if (rep == writeRep && writeFile != null) {
                Files.writeString(writeFile, trace, StandardCharsets.UTF_8);
            }
        }
    }

    private static String sha256(String s) throws Exception {
        byte[] digest = MessageDigest.getInstance("SHA-256")
            .digest(s.getBytes(StandardCharsets.UTF_8));
        StringBuilder hex = new StringBuilder(digest.length * 2);
        for (byte b : digest) {
            hex.append(Character.forDigit((b >> 4) & 0xF, 16));
            hex.append(Character.forDigit(b & 0xF, 16));
        }
        return hex.toString();
    }
}
