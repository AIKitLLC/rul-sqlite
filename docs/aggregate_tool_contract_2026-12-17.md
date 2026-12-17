# `aggregate_<collection>` MCP tool contract — SPEC (proposal, not an implemented API)

Issue #87 · Spec only. This document specifies the proposed contract for a
per-collection aggregate tool generated for a Dynamic App, as proposed in
lumilink-be #7950. **No server or lumilink-be code is changed by this spec,
and nothing here is an implemented API.** It is a proposal for #7950 to
adopt, reject, or amend.

Worked examples are taken verbatim from the booking pilot
(`integrations/booking-pilot/bench.mjs`, 100,000 generated booking docs,
fields: `id`, `service`, `status`, `amount_cents`, `duration_min`,
`created_at`).

## 1. Tool naming and discovery

- One tool per published collection: `aggregate_<collection>`, where
  `<collection>` is the collection's published name (e.g.
  `aggregate_bookings`).
- The tool is generated from the collection's published schema: field
  names, field types (number / dictionary-coded string / timestamp), and
  the materialised snapshot version. An agent must `search` the MCP
  catalog first and then `execute` (the standing two-step MCP rule); the
  tool description must list the fields and ops below, no others.

## 2. Materialisation mapping (precondition)

A single-writer materialiser projects docs into columns once per snapshot:

| Doc field kind | Column representation |
|---|---|
| number | f64 column |
| string | dictionary-code f64 column (code = dictionary index) |
| timestamp | f64 epoch-seconds column |
| generated | extra f64 column computed at materialise time (pilot: `month` = UTC month of `created_at`, `svcMonth` = `service_code*12 + month`, `amountCompleted` = `amount_cents` when `status = completed`, else 0) |

The snapshot is derived and reproducible; the doc store remains the
source of truth. Aggregates run against one snapshot version only; the
version is echoed in every response (§4).

## 3. Input shape

```json
{
  "filters": [
    { "field": "status", "op": "eq", "value": "completed" }
  ],
  "group_by": ["service", "month"],
  "aggregates": [
    { "op": "sum", "field": "amount_cents", "as": "revenue_cents" },
    { "op": "count", "as": "n" }
  ],
  "snapshot": "optional: pin a snapshot version; default = latest"
}
```

- `filters[]`: `{field, op, value}`; `op ∈ eq | ne | gt | ge | lt | le`.
  String values are resolved through the field's dictionary; numeric and
  timestamp values compare as f64. Filters combine with AND only.
- `group_by[]`: zero or more field names. At most one composite generated
  column may stand in for a pair of fields (pilot: `svcMonth` for
  `service × month`); the response decodes composite keys back to the
  requested fields.
- `aggregates[]`: at least one of
  `count` (no field), `sum(field)`, `avg(field)` (returned as
  `{count, sum, avg}` components, never a bare float — see Q3),
  `min(field)`, `max(field)`.
- No raw expressions, no joins, no nested queries: anything outside this
  shape is an error (§5), not a fallback to doc paging.

## 4. Output shape

```json
{
  "snapshot": "<snapshot version>",
  "rows": [
    { "service": "haircut", "month": 3, "revenue_cents": 1234500, "n": 812 }
  ],
  "row_count": 1
}
```

- `rows` contains aggregates only — never doc payloads. (In the pilot the
  integrated path returns 1 call and aggregate-sized bytes per question,
  versus 1,000 paged calls and the full JSONL payload per question on the
  baseline path; numbers are in `integrations/booking-pilot/results_2026-12-09.json`
  and are dataset/machine-scoped per the claim rules in §7.)
- Group keys are decoded: dictionary codes back to strings, composite
  keys back to their component fields.
- Groups whose aggregate is an all-zero `sum` over a generated
  zero-filled column (pilot Q1 behaviour) are omitted.
- Empty result (no rows pass the filters) is `rows: []`, `row_count: 0` —
  not an error.

## 5. Error cases (exact shape)

All errors use one shape and never return partial rows:

```json
{ "error": { "code": "<code>", "message": "<human-readable>", "field": "<field or null>" } }
```

| Case | `code` | Notes |
|---|---|---|
| Unknown collection (no such tool / unpublished collection) | `unknown_collection` | `field: null`; the tool itself would not exist in the catalog, so this applies to a stale cached tool name |
| Unknown field in `filters`, `group_by`, or `aggregates` | `unknown_field` | `field` = the offending name |
| Unsupported filter or aggregate op | `unsupported_op` | `field` = the field the op was applied to (`null` for `count` misuse) |
| Value type does not match the field's published type | `type_mismatch` | `field` = the field name |
| Pinned snapshot no longer retained | `snapshot_expired` | `field: null`; caller retries without `snapshot` |
| Empty/missing `aggregates` | `invalid_request` | `field: null` |

## 6. Worked examples — pilot queries mapped to frame operations

Pilot source: `integrations/booking-pilot/bench.mjs`. Column indices are
the pilot's materialised layout (0 id, 1 service, 2 status, 3 amount,
4 duration, 5 created, 6 month, 7 svcMonth, 8 amountCompleted).

### Q1 — Revenue (completed only) by service by month

```json
{ "filters": [{ "field": "status", "op": "eq", "value": "completed" }],
  "group_by": ["service", "month"],
  "aggregates": [{ "op": "sum", "field": "amount_cents", "as": "revenue_cents" }] }
```

Frame mapping: the filter is folded into the generated `amountCompleted`
column at materialise time, and the `service × month` group-by uses the
generated composite key — one frame call:
`group_by(table, key_col=7 /* svcMonth */, sum_col=8 /* amountCompleted */)`,
keys decoded as `service = floor(key/12)`, `month = key % 12`, zero-sum
groups omitted. Exact-equal to the baseline paged-JSON answer in the
pilot (`q1_exact: true`).

### Q2 — Bookings by status

```json
{ "filters": [],
  "group_by": ["status"],
  "aggregates": [{ "op": "count", "as": "n" }] }
```

Frame mapping: `group_by(table, key_col=2 /* status */, sum_col=3)`,
taking each group's `counts` (the summed column is irrelevant to the
count), keys decoded through the status dictionary.
Exact-equal in the pilot (`q2_exact: true`).

### Q3 — Average amount for completed bookings

```json
{ "filters": [{ "field": "status", "op": "eq", "value": "completed" }],
  "group_by": [],
  "aggregates": [{ "op": "avg", "field": "amount_cents", "as": "avg_amount_cents" }] }
```

Frame mapping: one filtered scan —
`filter_count_sum(table, col=2 /* status */, op="eq", value=<code of "completed">, sum_col=3 /* amount */)`
returning `(count, sum)`; the tool returns `{count, sum, avg: sum/count}`
so the average is reproducible from exact components (all money is
integer cents, so f64 sums are exact). Exact-equal in the pilot
(`q3_exact: true`).

## 7. Claim scope

No unscoped claims. Any number published from this contract's
implementations must carry dataset, machine class, versions, and a link
to the bench doc that produced it (see `docs/benchmark_protocol.md`).
This spec itself publishes no new performance numbers.

## 8. Explicit non-goals

- No server, hosting, or lumilink-be changes; adoption is lumilink-be
  #7950's decision.
- No write/mutation tools, no per-doc retrieval tools — aggregates only.
- No guarantee that #7950 adopts this shape unchanged.
