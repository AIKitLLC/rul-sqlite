# DRAFT PR — penberg/awesome-databases (DO NOT SUBMIT without Tony's GO)

Target repo: https://github.com/penberg/awesome-databases
Status: **submittable today** — a project listing, no benchmark claims.
Prepared 2026-12-09.

## PR title

```
Add rul-sqlite to embedded databases
```

## PR body

```
Adds [rul-sqlite](https://github.com/AIKitLLC/rul-sqlite) to the
Embedded databases section.

rul-sqlite is an embedded, frame-first columnar analytics engine
written in Rust on top of the rul binary data language: queries are
typed binary frames (no SQL parser on the hot path), data lives in
SoA columns in RAM, and the same engine compiles to a ~130 KB-gzip
WASM module for browsers and Cloudflare Workers. It is an
analytics companion to SQLite-style embedding, not a general-purpose
SQL database (SQL frontend, TEXT dictionary encoding and joins are
on its public roadmap).

Live benchmarks + an in-browser WASM demo:
https://aikitllc.github.io/rul-sqlite/
```

## Exact README change

In `README.md`, section `### Embedded databases` (currently lists
only SQLite), add one line after the SQLite entry:

```diff
 ### Embedded databases
 
 * [SQLite](https://www.sqlite.org/)
+* [rul-sqlite](https://github.com/AIKitLLC/rul-sqlite) - Embedded frame-first columnar analytics engine in Rust (WASM-ready)
```

## Notes for whoever submits

- One line, alphabetical order is not applicable (single existing
  entry); keep the existing list style (`* [Name](url)`), with the
  short descriptor matching the style used elsewhere in the list.
- If the maintainer prefers no descriptor, the bare form
  `* [rul-sqlite](https://github.com/AIKitLLC/rul-sqlite)` is fine.
- A parallel listing in numetriclabz/awesome-db would need a new
  "## Rust" section (that list is organised by language and has
  none); treat as optional follow-up, not part of this PR.
