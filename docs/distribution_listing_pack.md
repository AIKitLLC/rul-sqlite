# Distribution listing pack (prep only)

Prepared for issue #403 on 2026-12-24 from `main` @ `95ce3da`.
**Prep only.** Nothing in this pack authorises publishing to crates.io /
npm / PyPI, submitting to the MCP Registry or any awesome list, tagging, or
creating a GitHub Release. Each of those stays a separate Tony GO.

## Per-channel status

| Channel | Status | Why |
|---|---|---|
| crates.io | BLOCKED (2 blockers, see below) | `rulite-rul` cannot publish until upstream `rul` is on crates.io with a version requirement; the remaining crates publish only in leaf-first order because workspace deps are not on crates.io yet |
| MCP Registry | BLOCKED (depends on crates.io) + NEEDS-TONY-GO | `server.json` at repo root is drafted and schema-valid (below), and `crates/mcp/README.md` now carries `mcp-name: io.github.aikitllc/rulite-mcp`; the registry still verifies the cargo package, so `rulite-mcp` must exist on crates.io first |
| awesome-rust / awesome-wasm drafts | READY (drafts below) + NEEDS-TONY-GO to submit | Drafts use only numbers linked to bench docs on `main` |
| npm / PyPI | PRE-PUBLISH HARDENED + NEEDS-TONY-GO | `wasm/package.json` (`publishConfig.access: "public"`, `homepage`/`bugs`/`author`/`keywords`, `LICENSE-*` in `files`, `prepublishOnly` guard) and `bindings/python/` (`authors`/`keywords`/`Issues`/`Documentation`, `LICENSE-*` copied) are ready; no package is published yet (HTTP 404) |

## crates.io dry-run audit

Command per crate: `cargo publish --dry-run -p <crate>` (cargo 1.100.1,
clean tree at `95ce3da`). Workspace version is `0.4.0` for every crate.

| Crate | Dry-run result |
|---|---|
| `rulite-frames` | PASS — packaged 6 files, verify build OK, upload aborted by dry run |
| `rulite-columns` | PASS — packaged 10 files, upload aborted by dry run |
| `rulite-kernels` | PASS — packaged 12 files, upload aborted by dry run |
| `rulite-index` | BLOCKED (sequencing) — `no matching package named 'rulite-columns' found … required by package 'rulite-index v0.4.0'` |
| `rulite-store` | BLOCKED (sequencing) — first missing dep `rulite-columns` |
| `rulite-sql` | BLOCKED (sequencing) — first missing dep `rulite-columns` |
| `rulite-engine` | BLOCKED (sequencing) — first missing dep `rulite-columns` |
| `rulite-interchange` | BLOCKED (sequencing) — first missing dep `rulite-columns` |
| `rulite-vec` | BLOCKED (sequencing) — first missing dep `rulite-columns` |
| `rulite-codegraph` | BLOCKED (sequencing) — first missing dep `rulite-columns` |
| `rulite-test-xray` | BLOCKED (sequencing) — first missing dep `rulite-columns` |
| `rulite-bench` | BLOCKED (sequencing) — first missing dep `rulite-columns` |
| `rulite-mcp` | BLOCKED (sequencing) — first missing dep `rulite-codegraph` |
| `rulite-rul` | BLOCKED (hard) — `all dependencies must have a version requirement specified when publishing. dependency 'rul' does not specify a version` (the `rul` dependency is a git dependency pinned by rev in the workspace `Cargo.toml`; crates.io strips the git source and requires the crate to exist on crates.io) |

Sequencing blockers resolve automatically once the crates below them in the
graph are published. Leaf-first publish order when the GO arrives:
`rulite-frames` → `rulite-columns`, `rulite-kernels` → `rulite-index` →
`rulite-store` → `rulite-rul` (hard blocker first) → `rulite-sql` →
`rulite-engine` → `rulite-interchange`, `rulite-vec`, `rulite-codegraph` →
`rulite-mcp`, `rulite-test-xray`, `rulite-bench`.

### Metadata audit

All 14 crates inherit `description`, `license` (`MIT OR Apache-2.0`),
`repository`, `homepage`, and `rust-version` from `[workspace.package]`,
and now declare `documentation` (`docs.rs`), `keywords` (≤5), valid
`categories`, and byte-identical `LICENSE-MIT` + `LICENSE-APACHE` copies
packed inside every `.crate` tarball (enforced by `.github/workflows/release.yml`).
`rulite-mcp` additionally sets `readme = "README.md"` with a concise
description and the `mcp-name: io.github.aikitllc/rulite-mcp` line.

### Hard blocker detail — upstream `rul`

`rulite-rul` is the only native crate that depends on `rul`
(`rul = { git = "https://github.com/rul-lang/rul", rev = "459e1d6…" }` in the
workspace `Cargo.toml`; note upstream `rul-lang/rul` `v1.3.3` @ `e63c76b5`
landed after `v1.3.2` with `#126` and `#127` soundness fixes, while
crates.io still serves only `rul 0.1.0`). crates.io will not accept a
dependency without a version requirement, and the version must resolve to a
crate published on crates.io. Publishing the rulite stack therefore needs one of:

1. upstream `rul` published on crates.io (upstream owner's decision), then
   `rul = { version = "…", git = "…", rev = "…" }` here; or
2. a Tony decision to vendor/publish a `rul` crate under AI Kit.

This is recorded, not solved, by this pack — it is an upstream/owner call.

## MCP Registry `server.json`

Draft at repo root: `server.json` — name `io.github.aikitllc/rulite-mcp`,
version `0.4.0`, one `cargo` package (`rulite-mcp`, stdio transport),
protocol surface per `crates/mcp/src/lib.rs` (legacy negotiation
`2024-11-05` … `2025-11-25`).

Validation (run 2026-12-24):

```console
$ curl -sO https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json
$ python3 -c "import json, jsonschema; \
    jsonschema.validate(json.load(open('server.json')), \
                        json.load(open('server.schema.json'))); print('VALID')"
VALID
```

(the first draft failed on `description` > 100 chars; shortened to 98.)

Remaining before a registry publish (all post-GO):

- `rulite-mcp` must be live on crates.io (registry verifies the package).
- Ownership line `mcp-name: io.github.aikitllc/rulite-mcp` is already added to `crates/mcp/README.md` (wired via `readme = "README.md"` in `crates/mcp/Cargo.toml` and enforced by `.github/workflows/release.yml`).
- Publish runs as the `AIKitLLC` GitHub identity (`io.github.aikitllc/*`
  namespace) via `mcp-publisher login github` + `mcp-publisher publish`.

## Awesome-list drafts (do not submit before Tony GO)

One line (awesome-rust, Databases):

> - [rulite](https://github.com/AIKitLLC/rul-sqlite) — Frame-first columnar analytics engine with exact-equality proofs vs SQLite; SQL subset, vector/ANN search and an MCP server for agents, all offline/in-process. ![MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)

Long form (awesome-wasm / awesome-mcp style):

> **rulite-mcp** — an MCP server (search → execute over an operation
> catalog) that lets agents analyse derived snapshots in-process: no
> server, no rows pulled into context. ANN search measured at
> recall@10 1.000 and 319 q/s on 1M×128 SQ8 vs 38.29 q/s exact
> ([bench doc](https://github.com/AIKitLLC/rul-sqlite/blob/main/docs/bench_compare_2026-12-21_ann.md)).
> Every published number is gated on exact equality vs SQLite and a
> committed bench_compare doc (protocol:
> [docs/benchmark_protocol.md](https://github.com/AIKitLLC/rul-sqlite/blob/main/docs/benchmark_protocol.md)).

No other performance numbers are used in these drafts.

## Claim scope

Prep only, as stated above. Publishing/submitting/tagging/releasing each
require a separate Tony GO; the crates.io hard blocker additionally
requires an upstream `rul` decision.
