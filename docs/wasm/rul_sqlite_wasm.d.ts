/* tslint:disable */
/* eslint-disable */

export class Engine {
    free(): void;
    [Symbol.dispose](): void;
    /**
     * Append one column (copied out of the JS typed array) to a table.
     * All columns of a table must have equal length.
     */
    add_column(table: string, data: Float64Array): void;
    /**
     * Build the v2 PK index over `key_col`: sorts every column by the
     * key (one-time cost, like SQLite's index build at insert time).
     * Afterwards `point` and `range_count_sum` use binary search +
     * slice programs instead of scans.
     */
    build_pk_index(table: string, key_col: number): void;
    column_count(table: string): number;
    /**
     * Frame: COUNT(*) over the whole table.
     */
    count(table: string): number;
    /**
     * Frame: [COUNT(*), SUM(value_col)].
     */
    count_sum(table: string, value_col: number): Float64Array;
    /**
     * Create an empty table snapshot. Columns are appended in order
     * with `add_column`; column indices are positional (0, 1, 2, …),
     * exactly like the native frame layouts.
     */
    create_table(name: string): void;
    /**
     * Frame: [COUNT, SUM(value_col)] over rows where
     * filter_col (gt|lt|eq|ge|le|ne) thr. Native Q2 shape (two rul programs).
     */
    filter_count_sum(table: string, filter_col: number, pred: string, thr: number, value_col: number): Float64Array;
    /**
     * Frame: GROUP BY group_col over value_col — v3 single-pass glue
     * kernel (one pass, all groups). Group keys may be fractional. Both zeros are equal.
     * NaN keys return an error. Returns a JS object
     * `{ keys, counts, sums }` of Float64Arrays, keys ascending.
     */
    group_by(table: string, group_col: number, value_col: number): any;
    constructor();
    /**
     * Successful plan builds since table creation. Eviction never resets it.
     */
    plan_builds(table: string): number;
    /**
     * Frame: value_col of the row whose key == `key`. Uses the PK index
     * when present (binary search, native Q4-v2); otherwise a scan over
     * column 0 as key (unique keys only, native Q4 v1 caveat).
     * Returns NaN when the key is absent (index path).
     */
    point(table: string, key: number, value_col: number): number;
    /**
     * Frame: [COUNT, SUM(value_col)] over lo <= key < hi, where the key
     * is the PK-index column if an index exists, else column 0 (scan).
     * Native Q3 / Q3-v2 shapes.
     */
    range_count_sum(table: string, lo: number, hi: number, value_col: number): Float64Array;
    row_count(table: string): number;
    /**
     * Frame: SUM(value_col) via a rul Tier-2 program (native Q1 shape).
     */
    sum(table: string, value_col: number): number;
}

/**
 * Module start hook. Required by the current wasm-bindgen bundler/web
 * glue, which calls `__wbindgen_start` unconditionally — without a
 * `#[wasm_bindgen(start)]` function the export does not exist and
 * workerd fails at load with "__wbindgen_start is not a function"
 * (found by actually running the Workers example, 2026-12-09).
 */
export function start(): void;

export type InitInput = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;

export interface InitOutput {
    readonly memory: WebAssembly.Memory;
    readonly __wbg_engine_free: (a: number, b: number) => void;
    readonly engine_add_column: (a: number, b: number, c: number, d: any) => [number, number];
    readonly engine_build_pk_index: (a: number, b: number, c: number, d: number) => [number, number];
    readonly engine_column_count: (a: number, b: number, c: number) => [number, number, number];
    readonly engine_count: (a: number, b: number, c: number) => [number, number, number];
    readonly engine_count_sum: (a: number, b: number, c: number, d: number) => [number, number, number];
    readonly engine_create_table: (a: number, b: number, c: number) => void;
    readonly engine_filter_count_sum: (a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number) => [number, number, number];
    readonly engine_group_by: (a: number, b: number, c: number, d: number, e: number) => [number, number, number];
    readonly engine_new: () => number;
    readonly engine_plan_builds: (a: number, b: number, c: number) => [number, number, number];
    readonly engine_point: (a: number, b: number, c: number, d: number, e: number) => [number, number, number];
    readonly engine_range_count_sum: (a: number, b: number, c: number, d: number, e: number, f: number) => [number, number, number];
    readonly engine_row_count: (a: number, b: number, c: number) => [number, number, number];
    readonly engine_sum: (a: number, b: number, c: number, d: number) => [number, number, number];
    readonly start: () => void;
    readonly __wbindgen_malloc: (a: number, b: number) => number;
    readonly __wbindgen_realloc: (a: number, b: number, c: number, d: number) => number;
    readonly __wbindgen_free: (a: number, b: number, c: number) => void;
    readonly __wbindgen_exn_store: (a: number) => void;
    readonly __externref_table_alloc: () => number;
    readonly __wbindgen_externrefs: WebAssembly.Table;
    readonly __externref_table_dealloc: (a: number) => void;
    readonly __wbindgen_start: () => void;
}

export type SyncInitInput = BufferSource | WebAssembly.Module;

/**
 * Instantiates the given `module`, which can either be bytes or
 * a precompiled `WebAssembly.Module`.
 *
 * @param {{ module: SyncInitInput }} module - Passing `SyncInitInput` directly is deprecated.
 *
 * @returns {InitOutput}
 */
export function initSync(module: { module: SyncInitInput } | SyncInitInput): InitOutput;

/**
 * If `module_or_path` is {RequestInfo} or {URL}, makes a request and
 * for everything else, calls `WebAssembly.instantiate` directly.
 *
 * @param {{ module_or_path: InitInput | Promise<InitInput> }} module_or_path - Passing `InitInput` directly is deprecated.
 *
 * @returns {Promise<InitOutput>}
 */
export default function __wbg_init (module_or_path?: { module_or_path: InitInput | Promise<InitInput> } | InitInput | Promise<InitInput>): Promise<InitOutput>;
