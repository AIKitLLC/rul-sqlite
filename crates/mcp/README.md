# rulite-mcp

mcp-name: io.github.aikitllc/rulite-mcp

## Bootstrap an agent offline

**Why** — Use the prompt shipped with the installed binary to match its Rul revision.
**What** — [SKILL.md](SKILL.md) is the single source for the schema, topics and tested query.
**How** — Run `rulite-mcp skill --full` before writing a query. Run
`rulite-mcp skills` to list topics and `rulite-mcp skill program` for one slice.
These commands need neither a server nor a pack.

## Server

A stdio JSON-RPC 2.0 MCP server that exposes rulite snapshots to
agents through exactly two meta-tools (owner decision 2026-12-10 —
one MCP tool shape across AI Kit):

- `rulite.search` — ranked search over the operation catalog
  (an empty query returns the full catalog).
- `rulite.execute` — run one catalog operation by name with
  schema-validated arguments (strict F5 validation: unknown /
  missing / mistyped arguments are explicit errors).

Built-in operations cover the core frame engine (`describe`,
`run_frame`, `run_rul`) and the SQL / vector / graph (`rust` / `ts` / `jvm` / `python` / `go` / `c` / `cpp` / `php` / `alien` / `scip` / `auto`) / doc
(`doc_ingest`, `doc_search`, `bp_search`, `bp_upsert`, `bp_template`) channels over in-process snapshots and ingested handles. Issue #141 adds the **external
snapshot loader**: verified rulite-store snapshots the server did
not create — the Offline WASM data packs — served read-only
through the same two meta-tools.

## Vitals Best Practices & External Overlay

`rulite-mcp` embeds 15 built-in 20-vital 7-axis best practices (`crates/mcp/best-practices.builtin.json`) and merges them with an external, human-editable JSON overlay template (`integrations/rulite-codegraph-plugin/best-practices.template.json`):

```sh
rulite-mcp --best-practices ~/.config/rulite-mcp/best-practices.json
# or via env:
RULITE_BEST_PRACTICES=/path/to/best-practices.json rulite-mcp
```

- `bp_search` — hybrid RRF (`bm25` + `F9 FTS` + `F2 vector`) search over merged built-in + user/override rules; hot-reloads on external file edit without restart and never writes to disk.
- `bp_upsert` — atomically add custom user rules, partially override built-in rules, toggle `disabled`, or record `applied_delta`/`success_delta` outcome feedback with fail-closed safety filtering.
- `bp_template` — inspect or initialize (`init: true`) the starter overlay JSON without overwriting existing user changes.

## Running

Demo mode (generated dataset, the bench size by default):

```sh
rulite-mcp [--rows N]
```

External snapshot mode:

```sh
rulite-mcp --pack path/to/pack.json [--pack other/pack.json …]
# or, equivalently:
RULITE_MCP_PACKS=a/pack.json,b/pack.json rulite-mcp
```

When packs are configured and `--rows` is not given, the demo
dataset is empty (pack-only serving). Pass `--rows N` explicitly
to serve the demo alongside the packs. A pack that fails
verification refuses the whole start (exit code 2, reason on
stderr) — a half-verified snapshot is never served.

## The pack format

A pack is a directory holding a rulite-store snapshot plus a
`pack.json` manifest next to it:

```
my-pack/
  pack.json        # the manifest below
  catalog.json     # optional: the pack's WHY/WHAT/HOW document
  store/           # a rulite-store directory (MANIFEST + .ccol/.dict files)
```

```json
{
  "name": "dev-reference",
  "version": "1.54.0",
  "source": "mime-db 1.54.0; public_suffix_list 2026-12-11 (upstream URLs in the pack repo)",
  "license": "MIT (mime-db); MPL-2.0 (Public Suffix List)",
  "store": "store",
  "manifest_sha256": "<sha256 of store/MANIFEST, hex>",
  "tables": { "mime_types": 2601, "public_suffixes": 10590 },
  "catalog": "catalog.json"
}
```

Required: `name` (the snapshot namespace; ASCII letters/digits
plus `. _ -`), `version`, `source`, `license`, `store` (path of
the store directory, relative to the manifest), `manifest_sha256`,
and `tables` (every table name → exact row count). Optional:
`description`, `catalog` (path to catalog.json, relative to the
manifest).

### Verification (all of it, before anything is served)

1. The store directory must already exist with a `MANIFEST`
   (checked before opening, so a typo'd path never silently
   becomes an empty store).
2. `sha256(store/MANIFEST)` must equal `manifest_sha256`. The
   store MANIFEST in turn pins every column file by row count +
   checksum, and `Store::read_snapshot` verifies those — pack-level
   integrity over store-level integrity.
3. The opened store's table set and row counts must match the
   manifest exactly.
4. Snapshot names must be unique across all `--pack` flags.

After loading, the `Store` is dropped: the server keeps only the
reader-pinned immutable tables, so pack serving is read-only by
construction — there is no write path left to reach.

### Operations a pack adds

For a pack named `N`:

- `N.describe` — schema (tables, columns, kinds), provenance
  (source / license / version / store epoch), and per-table
  WHY/WHAT/HOW when a catalog is present. The result states its
  `metadata_level`: `catalog` (pack documentation) or `schema`
  (derived from the schema alone).
- `N.lookup` — exact-equality lookup:
  `{table, column, value, limit?, version?}` → matching rows with TEXT
  resolved through the dictionary. TEXT matching is exact and
  case-sensitive (dictionary code equality); f64 columns parse
  `value` as a number. `count` always reports the full match
  count; `limit` (default 100, cap 1000) bounds the returned
  rows. Supply `version` to reject a mismatch before the scan.
  Every result echoes the snapshot name, version and
  store epoch — the request names its snapshot explicitly and
  calls are stateless.

If the pack ships a catalog.json, its declared `operations`
(the pack's own op list, e.g. NHTSA's `lookup_wmi`) also appear
in `rulite.search` results, marked with `snapshot` and
`served_by: "N.lookup"`. They are discovery entries: executing
one by name returns that guidance instead of a result, because
pack-specific semantics (a full VIN decode, a PSL
suffix-walk) belong to the pack's own server, not to this
generic one.

### Examples (search → execute)

dev-reference pack, mime-db lookup:

```json
{"name":"rulite.search","arguments":{"query":"mime"}}
{"name":"rulite.execute","arguments":{"op":"dev-reference.lookup",
  "arguments":{"table":"mime_types","column":"mime_type","value":"application/json"}}}
→ {"count":1,"rows":[{"mime_type":"application/json","source":"iana",
   "charset":"UTF-8","compressible":"true","extensions":"json,map"}], …}
```

NHTSA pack, WMI lookup (snapshot built by nhtsa-edge-api):

```json
{"name":"rulite.execute","arguments":{"op":"nhtsa.lookup",
  "arguments":{"table":"wmi","column":"wmi","value":"1HG"}}}
→ manufacturer_name "AMERICAN HONDA MOTOR CO., INC.", …
```

## Current limits

- Local paths only. The issue's "path / URL" is served for
  paths; a URL snapshot must be downloaded and unpacked first
  (no HTTP client is pulled in — this crate stays dependency-
  free beyond the workspace).
- `N.lookup` is an exact-equality scan over the pinned columns
  (no secondary index yet); it is the parity reference path —
  results are identical to reading the store directly by
  construction, and the integration tests gate exactly that.
- Snapshot open loads all columns into RAM (the store's
  current model) — the streaming/mmap work in #111 is what
  unblocks in-Worker use; server-side use is unaffected.
- Vector columns are described but not equality-searchable,
  and are rendered as `null` in lookup row objects.

## Explain a rejection offline

Read `result.structuredContent.code` when `isError` is true. Run
`rulite-mcp explain RUL-E022 --json` to inspect the cause and two example
states. Only `verified_repair` contains a tested source transformation.
A null repair means manual review. Never grant new capabilities to fix a query.

[The append-only catalog](../rul-adapter/errors.psv) stores code, name, cause,
invalid state and valid state. Keep the Rul assembler and verifier identifiers.
Allocate fresh RUL-R identifiers for runtime variants and RUL-H for host checks.
Never recycle retired identifiers.

A rejected tool call also says how to continue. `structuredContent.recovery`
holds what applies among `did_you_mean`, `expected`, `loaded_handles`,
`example` and `next`; the text block repeats it after the message.

| Code | The call was rejected because |
| --- | --- |
| RUL-H013 | the operation name is missing or not in the catalog |
| RUL-H014 | the arguments do not match the operation schema |
| RUL-H015 | the graph or document handle is not loaded in this server |
| RUL-H010 | of any other host check; the message says all there is |

JSON-RPC protocol errors retain their standard numeric codes.

## CLI and MCP parity

Both CLI verbs call the server dispatcher and print the complete tool result.
Pass the same JSON arguments as MCP. Repeat verbs on one command line to
keep the graph in memory between ingestion and lookup. Use the same
`--rows`, `--pack` and environment settings. No MCP-only operations remain.

| MCP tool | CLI verb | Coverage |
| --- | --- | --- |
| rulite.search | search | All catalogs, channels, limits and pack discovery |
| rulite.execute | execute | describe, context, run_frame, run_rul |
| rulite.execute | execute | sql_query, vector_search |
| rulite.execute | execute | graph_ingest, graph_federate, graph_save, graph_load, graph_hotspots, graph_explore, graph_lookup, graph_expand, graph_blast_radius, graph_dep_impact, arcade_report, arcade_delta, arcade_analyze, arcade_guard, arcade_context, arcade_changelog |
| rulite.execute | execute | doc_ingest, doc_search |
| rulite.execute | execute | Dynamic pack operations with their discovered names and arguments |

`graph_explore` returns the same `matches` in the text block and in
`structuredContent`. `budget_bytes` is a hard cap on the text block only;
`structuredContent` adds a few counters, so a full response can be a little over
twice the budget plus the envelope.

```sh
rulite-mcp search '{"query":"context"}' execute '{"op":"context","arguments":{"budget":32}}'
rulite-mcp context --budget 128 --source query.rul
```

Omit the source to walk the demo table and its columns. For verified Rul
column programs, walk from the output in breadth-first order, visiting shared
nodes once. Unsupported opcodes return an error. The decoded digest uses at
most one UTF-8 byte per budget unit, a conservative bound for byte-based
tokenizers. The JSON envelope is separate. Whole lines only, so a tiny
budget can yield an empty digest with `truncated=true`. The range is 0–65536.

Run `./xtask check-dag` to validate workspace layers and the Rul adapter boundary.

## Startup and first data access

The demo snapshot is generated once on the first request for its columns.
Tool discovery, describe and external pack lookups can run without paying
for the demo index. Packs are still fully verified before serving anything.

Build with `cargo build --locked --release --bin rulite-mcp`. From the repo
root run `python3 scripts/bench_compare/cold.py target/release/rulite-mcp`.
Use `--before PATH` for a paired run. Add `--duckdb PATH` with the native
DuckDB 2.0.1 CLI and sqlite3 on PATH for the eight-row comparison.
Each sample starts a new process and ends at the first output line.
It includes loading and computing the result. This measures the one-shot
CLI with warm OS caches, without an MCP handshake. The SQL clients read
eight literal amounts. Rul generates the same eight amounts and builds the
demo snapshot. The million-row metadata and sum probes are separate.
Timing is diagnostic and every output is checked.

## Stdio client matrix

Legacy initialize calls continue to negotiate 2024-11-05. The stateless
tool path supports the [2026-07-28 request metadata](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning)
on server/discover, tools/list and tools/call. Send the version, clientInfo
and clientCapabilities on each modern request. Discovery and listing are
private with zero TTL. A version mismatch returns -32022 before dispatch.
This is limited to the advertised tools over stdio. There is no HTTP or
transport-session claim.

Run from the repo root with Node 24 and Python 3.12 in a virtual environment.

```sh
cargo build --locked --release --bin rulite-mcp
python -m pip install -r scripts/mcp_clients/requirements.txt
npm ci --prefix scripts/mcp_clients --ignore-scripts
python scripts/mcp_clients/client.py target/release/rulite-mcp
node scripts/mcp_clients/client.mjs target/release/rulite-mcp
```

Both SDKs exercise legacy tool listing, the verified Rul sum and a
CAP_NONE rejection. Python also exercises the stateless protocol.
The Rust wire test checks fields that SDKs may supply by default.
