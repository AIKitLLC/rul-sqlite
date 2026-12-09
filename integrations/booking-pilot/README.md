# booking-pilot — Dynamic App collection analytics prototype

Measured prototype for integration path C1 (see
`docs/integrations_2026-12-09.md`): a simulated booking-app collection
of 100,000 JSON docs (LP-17 doc-store shape, JSONL on disk) answered
two ways — the baseline agent path (page docs, parse JSON, aggregate
in JS) and the integrated path (materialise once into columns, answer
by rul-sqlite WASM frame calls via `wasm/pkg-node`).

```bash
node bench.mjs   # regenerates data/bookings.jsonl, runs both paths,
                 # asserts exact equality, writes results_2026-12-09.json
```

Requires the pkg-node build in `../../wasm/` (see `wasm/build.sh`).
`data/` is generated and gitignored; `results_2026-12-09.json` is the
committed run the integrations doc cites.
