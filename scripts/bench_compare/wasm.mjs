import {readFile} from "node:fs/promises";
import init, {Engine} from "../../docs/wasm/rul_sqlite_wasm.js";
import {runWasm} from "../../docs/workload.mjs";
const file = new URL("../../docs/wasm/rul_sqlite_wasm_bg.wasm", import.meta.url);
await init({module_or_path: await readFile(file)});
console.log(JSON.stringify(runWasm(Engine, process.hrtime.bigint)));
