package xray.fixture;

import java.util.ArrayList;
import java.util.List;
import xray.agent.XRayRuntime;

/**
 * Producer/consumer over a one-slot buffer guarded by
 * {@code synchronized} + {@code wait}/{@code notify} — the classic
 * pattern Slice 2's virtual wait/notify must support.
 *
 * The content is fully determined (1..5 in order), so unlike
 * {@link RacyCounter} this fixture must pass under EVERY seed: any
 * failure or deadlock here is a scheduler bug, not a race in the
 * fixture. Its traces exercise MONITOR_ENTER/EXIT, WAIT,
 * WAIT_RETURN and NOTIFY events, and the replay gate requires them
 * byte-identical per seed.
 */
public class WaitNotifyBuffer {

    private int value;
    private boolean full;
    private final List<Integer> consumed = new ArrayList<>();

    static final class Producer implements Runnable {
        private final WaitNotifyBuffer b;
        Producer(WaitNotifyBuffer b) { this.b = b; }

        @Override
        public void run() {
            try {
                for (int i = 1; i <= 5; i++) {
                    synchronized (b) {
                        while (b.full) b.wait();
                        b.value = i;
                        b.full = true;
                        b.notify();
                    }
                }
            } catch (InterruptedException e) {
                throw new RuntimeException(e);
            }
        }
    }

    static final class Consumer implements Runnable {
        private final WaitNotifyBuffer b;
        Consumer(WaitNotifyBuffer b) { this.b = b; }

        @Override
        public void run() {
            try {
                for (int i = 1; i <= 5; i++) {
                    synchronized (b) {
                        while (!b.full) b.wait();
                        b.consumed.add(b.value);
                        b.full = false;
                        b.notify();
                    }
                }
            } catch (InterruptedException e) {
                throw new RuntimeException(e);
            }
        }
    }

    public static void main(String[] args) throws Exception {
        WaitNotifyBuffer b = new WaitNotifyBuffer();
        Thread p = new Thread(new Producer(b));
        Thread c = new Thread(new Consumer(b));
        p.start();
        c.start();
        p.join();
        c.join();
        XRayRuntime.reportResult(b.consumed.equals(List.of(1, 2, 3, 4, 5)));
    }
}
