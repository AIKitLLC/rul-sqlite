//! Parse a sorted file list in chunks, on several threads where there are any.

/// Files per chunk: small enough to balance load, large enough to keep merging cheap.
#[cfg(not(target_arch = "wasm32"))]
const CHUNK: usize = 8;

/// `parse` applied to consecutive chunks of `files`, results in file order.
///
/// Files with the same path stay in one chunk, so the order of the results is all a
/// caller needs to get what parsing the whole list at once gives.
pub(crate) fn parse_chunks<P: Send>(
    files: &[(String, &str)],
    parse: impl Fn(&[(String, &str)]) -> P + Sync,
) -> Vec<P> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8);
        if files.len() >= 2 * CHUNK && workers > 1 {
            let ranges = chunk_ranges(files);
            let slots: Vec<Mutex<Option<P>>> = ranges.iter().map(|_| Mutex::new(None)).collect();
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..workers.min(ranges.len()) {
                    s.spawn(|| loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        let Some(range) = ranges.get(idx) else {
                            break;
                        };
                        let part = parse(&files[range.clone()]);
                        *slots[idx].lock().unwrap() = Some(part);
                    });
                }
            });
            return slots
                .into_iter()
                .map(|slot| slot.into_inner().unwrap().expect("chunk parsed"))
                .collect();
        }
    }
    vec![parse(files)]
}

#[cfg(not(target_arch = "wasm32"))]
fn chunk_ranges(files: &[(String, &str)]) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < files.len() {
        let mut end = (start + CHUNK).min(files.len());
        while end < files.len() && files[end].0 == files[end - 1].0 {
            end += 1;
        }
        ranges.push(start..end);
        start = end;
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_keep_file_order_and_same_paths_together() {
        let files: Vec<(String, &str)> = (0..50)
            .map(|i| {
                (
                    format!("{:02}.py", if (6..12).contains(&i) { 6 } else { i }),
                    "",
                )
            })
            .collect();
        let paths = |part: &[(String, &str)]| part.iter().map(|f| f.0.clone()).collect::<Vec<_>>();
        let parts = parse_chunks(&files, paths);
        for pair in parts.windows(2) {
            assert_ne!(pair[0].last(), pair[1].first());
        }
        assert_eq!(parts.concat(), paths(&files));
        assert_eq!(parse_chunks(&[], |part| part.len()), [0]);
    }
}
