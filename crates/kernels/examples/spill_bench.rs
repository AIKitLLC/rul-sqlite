//! Reproducible benchmark comparing disk-spilling HashAgg and Grace Hash Join
//! against unbounded in-memory baselines on 1M-row high-cardinality workloads.
//!
//! Run with:
//! ```sh
//! cargo run --locked --release -p rulite-kernels --example spill_bench
//! ```
//!
//! Each scenario executes in an isolated subprocess measured by
//! `/usr/bin/time -l` (macOS) or `/usr/bin/time -v` (Linux) so peak RSS
//! (`ru_maxrss`) is never polluted by earlier scenarios.

#[cfg(not(target_arch = "wasm32"))]
mod bench {
    use std::collections::HashMap;
    use std::hint::black_box;
    use std::process::Command;
    use std::time::Instant;

    use rulite_kernels::{
        hash_join_pairs, spill_group_by_sum_count, spill_hash_join_pairs, SpillConfig,
    };

    const N_ROWS: usize = 1_000_000;
    const MIB: usize = 1024 * 1024;

    struct ModeSpec {
        name: &'static str,
        workload: &'static str,
        budget_label: &'static str,
    }

    const MODES: &[ModeSpec] = &[
        ModeSpec {
            name: "agg-inmem",
            workload: "HashAgg (1M rows / 1M groups)",
            budget_label: "unbounded",
        },
        ModeSpec {
            name: "agg-spill-16m",
            workload: "HashAgg (1M rows / 1M groups)",
            budget_label: "16 MiB",
        },
        ModeSpec {
            name: "agg-spill-4m",
            workload: "HashAgg (1M rows / 1M groups)",
            budget_label: "4 MiB",
        },
        ModeSpec {
            name: "agg-spill-1m",
            workload: "HashAgg (1M rows / 1M groups)",
            budget_label: "1 MiB",
        },
        ModeSpec {
            name: "join-inmem",
            workload: "HashJoin (1M x 1M unique)",
            budget_label: "unbounded",
        },
        ModeSpec {
            name: "join-spill-16m",
            workload: "HashJoin (1M x 1M unique)",
            budget_label: "16 MiB",
        },
        ModeSpec {
            name: "join-spill-4m",
            workload: "HashJoin (1M x 1M unique)",
            budget_label: "4 MiB",
        },
        ModeSpec {
            name: "join-spill-1m",
            workload: "HashJoin (1M x 1M unique)",
            budget_label: "1 MiB",
        },
    ];

    /// Deterministic permutation over `0..n` so keys have high cardinality and
    /// poor sequential locality without pulling in an RNG crate.
    fn make_agg_data(n: usize) -> (Vec<f64>, Vec<f64>) {
        let mut keys = Vec::with_capacity(n);
        let mut vals = Vec::with_capacity(n);
        for i in 0..n {
            // Bijection mod 1_000_000 (gcd(2654435761, 10^6) == 1? Even simpler:
            // use full 64-bit splitmix output mod n? No, LCG mod 2^20 or exact prime.)
            let k = ((i as u64).wrapping_mul(1_000_003).wrapping_add(17)) % 1_000_000;
            keys.push(k as f64);
            vals.push(((i * 13) % 1_000 + 1) as f64);
        }
        (keys, vals)
    }

    fn make_join_data(n: usize) -> (Vec<f64>, Vec<f64>) {
        let mut left = Vec::with_capacity(n);
        let mut right = Vec::with_capacity(n);
        for i in 0..n {
            let lk = ((i as u64).wrapping_mul(1_000_003).wrapping_add(17)) % (n as u64);
            let rk = ((i as u64).wrapping_mul(1_000_033).wrapping_add(29)) % (n as u64);
            left.push(lk as f64);
            right.push(rk as f64);
        }
        (left, right)
    }

    fn inmem_agg(keys: &[f64], vals: &[f64]) -> Vec<(f64, i64, f64)> {
        let mut map: HashMap<u64, (i64, f64)> = HashMap::new();
        for (&k, &v) in keys.iter().zip(vals.iter()) {
            let bits = if k == 0.0 {
                0.0f64.to_bits()
            } else {
                k.to_bits()
            };
            let entry = map.entry(bits).or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += v;
        }
        let mut out: Vec<(f64, i64, f64)> = map
            .into_iter()
            .map(|(bits, (cnt, sum))| (f64::from_bits(bits), cnt, sum))
            .collect();
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out
    }

    fn run_single_mode(mode: &str) {
        let (elapsed_ms, rows_processed, out_len, checksum) = match mode {
            "agg-inmem" => {
                let (keys, vals) = make_agg_data(N_ROWS);
                let t0 = Instant::now();
                let out = inmem_agg(&keys, &vals);
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                let sum: f64 = out.iter().map(|r| r.2).sum();
                (dt, N_ROWS, out.len(), sum)
            }
            "agg-spill-16m" | "agg-spill-4m" | "agg-spill-1m" => {
                let (budget, parts) = match mode {
                    "agg-spill-16m" => (16 * MIB, 32),
                    "agg-spill-4m" => (4 * MIB, 32),
                    _ => (MIB, 64),
                };
                let (keys, vals) = make_agg_data(N_ROWS);
                let cfg = SpillConfig {
                    memory_limit_bytes: budget,
                    max_partitions: parts,
                    spill_dir: None,
                };
                let t0 = Instant::now();
                let out = spill_group_by_sum_count(&keys, &vals, cfg).expect("spill agg");
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                let sum: f64 = out.iter().map(|r| r.2).sum();
                (dt, N_ROWS, out.len(), sum)
            }
            "join-inmem" => {
                let (left, right) = make_join_data(N_ROWS);
                let t0 = Instant::now();
                let pairs = hash_join_pairs(&left, &right);
                let mut out: Vec<(u32, u32)> = pairs.left.into_iter().zip(pairs.right).collect();
                out.sort_unstable();
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                let sum: f64 = out.iter().map(|&(l, r)| (l ^ r) as f64).sum();
                (dt, N_ROWS * 2, out.len(), sum)
            }
            "join-spill-16m" | "join-spill-4m" | "join-spill-1m" => {
                let (budget, parts) = match mode {
                    "join-spill-16m" => (16 * MIB, 32),
                    "join-spill-4m" => (4 * MIB, 32),
                    _ => (MIB, 64),
                };
                let (left, right) = make_join_data(N_ROWS);
                let cfg = SpillConfig {
                    memory_limit_bytes: budget,
                    max_partitions: parts,
                    spill_dir: None,
                };
                let t0 = Instant::now();
                let out = spill_hash_join_pairs(&left, &right, cfg).expect("spill join");
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                let sum: f64 = out.iter().map(|&(l, r)| (l ^ r) as f64).sum();
                (dt, N_ROWS * 2, out.len(), sum)
            }
            other => panic!("unknown mode: {other}"),
        };
        black_box(checksum);
        let rows_per_s = rows_processed as f64 / (elapsed_ms / 1000.0);
        println!(
            "RESULT mode={mode} elapsed_ms={elapsed_ms:.2} rows_per_s={rows_per_s:.0} out_len={out_len} checksum={checksum:.0}"
        );
    }

    fn parse_peak_rss_mib(stderr: &str) -> Option<f64> {
        // macOS `/usr/bin/time -l`: "12345678  maximum resident set size" (bytes)
        for line in stderr.lines() {
            let trimmed = line.trim();
            if trimmed.ends_with("maximum resident set size") {
                let bytes: f64 = trimmed.split_whitespace().next()?.parse().ok()?;
                return Some(bytes / (1024.0 * 1024.0));
            }
            // Linux `/usr/bin/time -v`: "Maximum resident set size (kbytes): 12345"
            if let Some(rest) = trimmed.strip_prefix("Maximum resident set size (kbytes):") {
                let kb: f64 = rest.trim().parse().ok()?;
                return Some(kb / 1024.0);
            }
        }
        None
    }

    fn parse_kv(stdout: &str, key: &str) -> Option<String> {
        for line in stdout.lines() {
            if !line.starts_with("RESULT ") {
                continue;
            }
            for tok in line.split_whitespace().skip(1) {
                if let Some((k, v)) = tok.split_once('=') {
                    if k == key {
                        return Some(v.to_string());
                    }
                }
            }
        }
        None
    }

    pub fn run() {
        let args: Vec<String> = std::env::args().collect();
        if args.len() == 3 && args[1] == "--mode" {
            run_single_mode(&args[2]);
            return;
        }

        let exe = std::env::current_exe().expect("current_exe");
        let time_flag = if cfg!(target_os = "macos") {
            "-l"
        } else {
            "-v"
        };

        println!("| Workload | Mode | Budget | Elapsed (ms) | Throughput (rows/s) | Output rows | Peak RSS (MiB) | Checksum |");
        println!("|---|---|---|---:|---:|---:|---:|---:|");

        for spec in MODES {
            let output = Command::new("/usr/bin/time")
                .arg(time_flag)
                .arg(&exe)
                .arg("--mode")
                .arg(spec.name)
                .output()
                .expect("run /usr/bin/time");
            if !output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                panic!(
                    "mode {} failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                    spec.name, output.status
                );
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);

            let elapsed = parse_kv(&stdout, "elapsed_ms").unwrap_or_else(|| "n/a".into());
            let rps = parse_kv(&stdout, "rows_per_s").unwrap_or_else(|| "n/a".into());
            let out_len = parse_kv(&stdout, "out_len").unwrap_or_else(|| "n/a".into());
            let checksum = parse_kv(&stdout, "checksum").unwrap_or_else(|| "n/a".into());
            let rss = parse_peak_rss_mib(&stderr)
                .map(|m| format!("{m:.2}"))
                .unwrap_or_else(|| "n/a".into());

            println!(
                "| {} | `{}` | {} | {} | {} | {} | {} | {} |",
                spec.workload, spec.name, spec.budget_label, elapsed, rps, out_len, rss, checksum
            );
        }

        println!();
        println!(
            "Note: Peak RSS is total isolated subprocess RSS (includes ~16 MiB input slices + output Vec)."
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    bench::run();
}

#[cfg(target_arch = "wasm32")]
fn main() {}
