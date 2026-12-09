//! rulite-bench — shared helpers for the benchmark harness binaries.
//!
//! The harness binaries (`rul-sqlite`, `parallel_bench`) live in this
//! crate, the ONLY one that depends on rusqlite/SQLite: SQLite is the
//! reference opponent, never part of the engine.

use std::time::{Duration, Instant};

/// Median wall time of `reps` runs of `f`, after 3 warmup runs.
pub fn median_time<F: FnMut()>(reps: usize, mut f: F) -> Duration {
    for _ in 0..3 {
        f();
    }
    let mut times: Vec<Duration> = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t = Instant::now();
        f();
        times.push(t.elapsed());
    }
    times.sort();
    times[times.len() / 2]
}

/// Human format: ms when >= 1 ms, µs when >= 1 µs, else ns.
pub fn fmt_ms(d: Duration) -> String {
    if d.as_micros() >= 1000 {
        format!("{:.3} ms", d.as_secs_f64() * 1000.0)
    } else if d.as_nanos() >= 1000 {
        format!("{} µs", d.as_micros())
    } else {
        format!("{} ns", d.as_nanos())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_ms_units() {
        assert_eq!(fmt_ms(Duration::from_millis(2)), "2.000 ms");
        assert_eq!(fmt_ms(Duration::from_micros(500)), "500 µs");
        assert_eq!(fmt_ms(Duration::from_nanos(50)), "50 ns");
    }

    #[test]
    fn median_time_returns_a_measured_duration() {
        let d = median_time(3, || std::thread::sleep(Duration::from_micros(50)));
        assert!(d >= Duration::from_micros(50));
    }
}
