export * from "./index.js";
export { default } from "./index.js";

export type VectorMetric = "l2" | "l2_squared" | "cosine";
export type VectorCodec = "exact" | "sq8" | "bq1";

export interface SearchResult {
  rows: Uint32Array;
  distances: Float64Array;
}

export class VectorIndex {
  constructor(dim: number, metric: VectorMetric);
  free(): void;
  [Symbol.dispose](): void;
  /**
   * Append row-major `f32` vectors (`data.length` must be a multiple of `dim`).
   * Invalidates any previously built `sq8` or `bq1` index.
   */
  add_vectors(data: Float32Array): void;
  len(): number;
  is_empty(): boolean;
  dim(): number;
  metric(): string;
  sq8_bytes(): number;
  bq1_bytes(): number;
  build_sq8(): void;
  build_bq1(): void;
  search_exact(
    query: Float32Array,
    k: number,
    filter_rows?: Uint32Array | null,
  ): SearchResult;
  search_sq8(
    query: Float32Array,
    k: number,
    rerank_k: number,
    filter_rows?: Uint32Array | null,
  ): SearchResult;
  search_bq1(
    query: Float32Array,
    k: number,
    rerank_k: number,
    filter_rows?: Uint32Array | null,
  ): SearchResult;
  search(
    query: Float32Array,
    k: number,
    codec: VectorCodec,
    rerank_k: number,
    filter_rows?: Uint32Array | null,
  ): SearchResult;
}
