import init, { Engine } from "./wasm/rul_sqlite_wasm.js";
import { runWasm } from "./workload.mjs";

self.onmessage = async ({ data }) => {
  try {
    const url = new URL("./wasm/rul_sqlite_wasm_bg.wasm", import.meta.url);
    const bytes = await (await fetch(url)).arrayBuffer();
    const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
    const digest = Array.from(hash, (b) => b.toString(16).padStart(2, "0")).join("");
    if (digest !== data.wasmSHA256) throw Error("WASM version changed. Reload this page.");
    await init({ module_or_path: bytes });
    const rows = runWasm(
      Engine,
      () => Math.round(performance.now() * 1e6),
      data,
      (index) => self.postMessage({ index }),
    );
    const samples = {},
      batches = {};
    rows.forEach(({ ns, results }, i) => {
      const q = "Q" + (i + 1),
        want = data.expected[q];
      if (
        results.length !== 15 ||
        results.some((result, j) => JSON.stringify(result) !== JSON.stringify(i === 3 ? [want[j]] : want))
      ) {
        throw Error(q + " result mismatch");
      }
      samples[q] = ns;
      const { calls, elapsedNS } = rows[i];
      if (calls) batches[q] = { callsPerSample: calls, elapsedNS };
    });
    const report = {
      runtime: "WebAssembly in browser",
      revision: data.revision,
      wasmSHA256: digest,
      measuredUTC: new Date().toISOString(),
      rows: data.rows,
      seed: data.seed,
      keys: data.keys,
      warmups: data.warmups,
      expected: data.expected,
      samplesNS: samples,
      batches,
      method:
        "Q3 and Q4 use elapsedNS / callsPerSample. Q4 cycles all 15 keys, rotating by one key per sample.",
      timer: "performance.now() rounded to ns. Zero means below clock resolution.",
    };

    self.postMessage({ report });
  } catch (error) {
    self.postMessage({ error: error.message });
  }
};
