// ---------------- dataset generation: identical to the native harness ----
// splitmix64, seed 0xA17_5EED_0000_0001; per row: id = index (no RNG draw),
// category = next % 16, amount = 1 + next % 10000.
const MASK = (1n << 64n) - 1n;
export function genColumns(n) {
  let state = 0xA175EED00000001n;
  const next = () => {
    state = (state + 0x9E3779B97F4A7C15n) & MASK;
    let z = state;
    z = ((z ^ (z >> 30n)) * 0xBF58476D1CE4E5B9n) & MASK;
    z = ((z ^ (z >> 27n)) * 0x94D049BB133111EBn) & MASK;
    return z ^ (z >> 31n);
  };
  const id = new Float64Array(n), category = new Float64Array(n), amount = new Float64Array(n);
  for (let i = 0; i < n; i++) {
    id[i] = i;
    category[i] = Number(next() % 16n);
    amount[i] = Number(1n + (next() % 10000n));
  }
  return { id, category, amount };
}

// Each call measures the actual WASM API, including its JS bindings.
// The browser may round very short calls to zero. Never invent a duration.
export function runWasm(Engine, nowNS) {
  const data = genColumns(1_000_000);
  const db = new Engine();
  try {
    db.create_table("events");
    for (const col of [data.id, data.category, data.amount]) db.add_column("events", col);
    db.build_pk_index("events", 0);
    const queries = [
      () => db.count_sum("events", 2),
      () => db.filter_count_sum("events", 2, "gt", 9900, 2),
      () => db.range_count_sum("events", 500000, 501000, 2),
      key => db.point("events", key, 2),
      () => db.group_by("events", 1, 2),
    ];
    return queries.map((fn, q) => {
      const ns = [], results = [];
      for (let i = 0; i < 18; i++) {
        const key = (731947 + i * 104729) % 1_000_000;
        const t = nowNS();
        const row = fn(key);
        const elapsed = Number(nowNS() - t);
        if (i < 3) continue;
        ns.push(elapsed);
        if (q === 4) {
          results.push(Array.from(row.keys, (k, j) => [k, row.counts[j], row.sums[j]]).flat());
        } else results.push(q === 3 ? [row] : Array.from(row));
      }
      return {ns, results};
    });
  } finally {
    db.free();
  }
}
