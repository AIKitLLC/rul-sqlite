export type FilterPredicate = "gt" | "lt" | "eq" | "ge" | "le" | "ne";

export interface GroupByResult {
  keys: Float64Array;
  counts: Float64Array;
  sums: Float64Array;
}

export class Engine {
  constructor();
  free(): void;
  [Symbol.dispose](): void;
  create_table(name: string): void;
  add_column(table: string, data: Float64Array): void;
  build_pk_index(table: string, key_col: number): void;
  plan_builds(table: string): number;
  row_count(table: string): number;
  column_count(table: string): number;
  count(table: string): number;
  sum(table: string, value_col: number): number;
  count_sum(table: string, value_col: number): Float64Array;
  filter_count_sum(
    table: string,
    filter_col: number,
    pred: FilterPredicate,
    thr: number,
    value_col: number,
  ): Float64Array;
  range_count_sum(
    table: string,
    lo: number,
    hi: number,
    value_col: number,
  ): Float64Array;
  point(table: string, key: number, value_col: number): number;
  group_by(table: string, group_col: number, value_col: number): GroupByResult;
}

export function start(): void;

export type InitInput =
  | RequestInfo
  | URL
  | Response
  | BufferSource
  | WebAssembly.Module;

export type SyncInitInput = BufferSource | WebAssembly.Module;

export interface InitOutput {
  readonly memory: WebAssembly.Memory;
  readonly [key: string]: unknown;
}

export function initSync(
  module: { module: SyncInitInput } | SyncInitInput,
): InitOutput;

export default function init(
  module_or_path?:
    | { module_or_path: InitInput | Promise<InitInput> }
    | InitInput
    | Promise<InitInput>,
): Promise<InitOutput>;
