# SQLite ecosystem replacement audit — 2026-12-09

**Program:** survey open-source projects that use SQLite, score where
rullite (this repo) can replace the *analytics / read-heavy* part of
their workload, integrate rullite as an **optional** backend in the
top scorers, and re-measure with the project bench discipline
(exact-equality gate first, same dataset, same machine, scoped
claims, BEFORE/AFTER on the PR).

**What rullite is / is not (the honesty boundary for every claim in
this document and in every batch PR):**

- Strong: scan / filter / aggregate / group-by / hash-join over an
  in-RAM columnar snapshot; frame API; SQL frontend subset
  (228/228 parity statements vs SQLite in `crates/sql/tests`);
  L4 persistence with single-writer-per-table.
- Weak / absent: `.db` file-format compatibility (separate, undecided
  question), general SQL outside the documented subset (subqueries,
  CTEs, OR, LIKE, scalar functions such as `date()`/`substr()`,
  stored NULLs), multi-writer, write-heavy OLTP.
- Therefore **no integration in this program is a drop-in
  replacement**. Every integration keeps SQLite as the default and
  the source of truth, and routes only snapshot analytics queries to
  rullite behind a feature flag / explicit backend switch. Queries
  whose semantics fall outside the subset are either re-expressed
  over columns derived at snapshot-build time (documented per query)
  or stay on SQLite.

**Measurement conditions for all batch-1 numbers:** the shared
sandbox VM of this project (1.5 vCPU class, the same machine class
used for all rul-sqlite baselines in `docs/bench_compare_*.md`).
Medians of repeated runs; exact-equality gate (bit-exact vs the
SQLite result on integer-valued data, per the project convention)
must PASS before any timing is reported. Numbers from this VM are
never presented as numbers from any other machine.

## Method

- GitHub search: `gh search repos` / `gh search code` over
  rusqlite, better-sqlite3, mattn/go-sqlite3, modernc sqlite,
  python sqlite3, libsqlite3 — plus topic searches (analytics,
  metrics, logs, cache, local-first).
- Shortlisted repos were cloned or inspected via the GitHub API:
  language, size, license, last push, where SQLite sits in the
  architecture, and what its read queries actually look like.
- Immediate exclusions: SQLite as write-heavy OLTP source of truth;
  giant monorepos that cannot build in this sandbox; dead projects;
  database engines / drivers themselves (they are not workloads).

## Scoring rubric (100 points)

| Axis | Max | What earns points |
|---|---|---|
| Fit | 30 | Read/analytics share of the SQLite workload matches rullite's shapes (scan/filter/agg/group-by/join over snapshot-able tables) |
| Tractable | 25 | Small–medium repo, builds/tests in this sandbox (Rust/Node/Python toolchains present; Go is **not** installed here), integration surface is a library/CLI not a monolith |
| Benchability | 20 | Concrete queries to replicate, synthetic dataset generation is faithful, a bench harness can run before/after on one machine |
| Community | 15 | Permissive/compatible license, CONTRIBUTING or PR culture that plausibly accepts an optional experimental backend, active maintenance |
| Impact | 10 | Stars, niche visibility, dogfood value for AI Kit |

## Scored projects (14)

| # | Project | Stack / SQLite use | Fit /30 | Tract /25 | Bench /20 | Comm /15 | Impact /10 | **Total** | Verdict |
|---|---|---|---|---|---|---|---|---|---|
| 1 | [f/agentlytics](https://github.com/f/agentlytics) ★599, ISC | Node, better-sqlite3 cache DB of AI-agent chat sessions; dashboard = GROUP BY source/mode/month/day/hour/folder over `chats` (`cache.js`) | 27 | 20 | 18 | 11 | 8 | **84** | **Batch 1** |
| 2 | [AstroHQ/metrics-sqlite](https://github.com/AstroHQ/metrics-sqlite) ★3, MIT/Apache-2.0 | Rust, diesel+SQLite backend for the `metrics` crate; reads = summary stats + full CSV export scans; writes stay recorder inserts | 26 | 23 | 17 | 12 | 4 | **82** | **Batch 1** |
| 3 | [Achiefs/fim](https://github.com/Achiefs/fim) ★210, GPL-3.0 | Rust, rusqlite `files` table of path/hash/size; integrity check = full-table scan-compare; point lookups by path stay SQLite | 22 | 17 | 15 | 10 | 6 | **70** | **Batch 1** |
| 4 | [kenn-io/msgvault](https://github.com/kenn-io/msgvault) ★2241, MIT | Go (mattn/sqlite + sqlite-vec), email/chat archive with a real analytics server (`serve_analytics.go`) | 26 | 8 | 14 | 12 | 9 | **69** | Reserve — no Go toolchain in sandbox, 66 MB repo |
| 5 | [simonw/datasette](https://github.com/simonw/datasette) ★11876, Apache-2.0 | Python; read-only analytics publishing over arbitrary SQLite DBs — conceptually ideal, practically a huge app; only a plugin path is tractable | 24 | 9 | 12 | 13 | 10 | **68** | Reserve — plugin-scale project |
| 6 | [muety/wakapi](https://github.com/muety/wakapi) ★4486, MIT | Go; coding-time tracker, summary queries aggregate heartbeats by project/language/editor/day | 25 | 8 | 15 | 12 | 8 | **68** | Reserve — no Go toolchain in sandbox |
| 7 | [simonw/sqlite-utils](https://github.com/simonw/sqlite-utils) ★2346, Apache-2.0 | Python CLI/library for transforming SQLite DBs; transforms are mostly row ops, analytics share is modest | 18 | 16 | 11 | 13 | 8 | **66** | Not batch 1 |
| 8 | [awksedgreep/timeless-libsql](https://github.com/awksedgreep/timeless-libsql) ★4, MIT | Rust loadable extension storing compressed metrics/logs/traces in SQLite/libSQL; query side is analytics-shaped | 24 | 13 | 12 | 11 | 2 | **62** | Reserve — extension (cdylib) integration complexity |
| 9 | [atuinsh/atuin](https://github.com/atuinsh/atuin) ★32983, MIT | Rust; shell history in SQLite (sqlx); `stats` = group-by over history, search is text-shaped (weak fit) | 19 | 7 | 10 | 12 | 9 | **57** | Not batch 1 — 95 MB workspace |
| 10 | [louislam/uptime-kuma](https://github.com/louislam/uptime-kuma) ★95388, MIT | Node; heartbeat table, uptime stats = aggregations over heartbeats; knex multi-DB monorepo app | 20 | 6 | 10 | 10 | 10 | **56** | Not batch 1 — app monolith |
| 11 | [nafey/minimalytics](https://github.com/nafey/minimalytics) ★350, MIT | Go, mattn/go-sqlite3; **pre-aggregates** events into daily_/hourly_ tables at ingest, so dashboard reads are small — the heavy shape is already engineered away | 16 | 10 | 10 | 11 | 6 | **53** | Not batch 1 — low remaining headroom |
| 12 | [falcondev-oss/github-actions-cache-server](https://github.com/falcondev-oss/github-actions-cache-server) ★479, MIT | Rust; SQLite is one of three sea-orm/sqlx backends for cache-entry metadata — point lookups/inserts (OLTP-shaped) | 12 | 13 | 8 | 12 | 7 | **52** | Not batch 1 — metadata OLTP |
| 13 | [ankitects/anki](https://github.com/ankitects/anki) ★33390 | Rust/Python/TS; collection stats graphs are group-by over `revlog` — real fit, but 56 MB multi-language build system | 20 | 4 | 8 | 8 | 9 | **49** | Not batch 1 — build system |
| 14 | [navidrome/navidrome](https://github.com/navidrome/navidrome) ★25268, GPL-3.0 | Go; music library DB is app OLTP first, play-count stats second; 75 MB, no Go toolchain here | 14 | 5 | 8 | 9 | 8 | **44** | Not batch 1 |

## Excluded without scoring (reason recorded)

| Project | Reason |
|---|---|
| [pocketbase/pocketbase](https://github.com/pocketbase/pocketbase) ★61629 | SQLite **is** the app's OLTP source of truth (write-heavy, general SQL); 147 MB Go monorepo |
| [syncthing/syncthing](https://github.com/syncthing/syncthing) ★91590 | SQLite holds the live index DB — core OLTP metadata, not analytics; huge Go codebase |
| [TriliumNext/Trilium](https://github.com/TriliumNext/Trilium) ★39404 | Notes app state in better-sqlite3 = OLTP; 762 MB repo |
| [plan-player-analytics/Plan](https://github.com/plan-player-analytics/Plan) ★1043 | Java plugin, JVM not in sandbox, multi-backend SQL already |
| [justplainstuff/plainjob](https://github.com/justplainstuff/plainjob) ★99 | SQLite-backed **job queue** — write-heavy OLTP by definition |
| [sebadob/hiqlite](https://github.com/sebadob/hiqlite) ★541 | Raft-replicated SQLite — a database engine, not a workload |
| rusqlite / mattn/go-sqlite3 / ncruces/go-sqlite3 / crawshaw/sqlite / tursodatabase/libsql-js | Drivers/engines themselves, not workloads |
| [requests-cache/requests-cache](https://github.com/requests-cache/requests-cache) ★1515 | HTTP cache: point get/set + TTL writes; no analytics surface |
| [GitbookIO/micro-analytics](https://github.com/GitbookIO/micro-analytics) ★74 | Dead (last meaningful activity 2016) |
| [asg017/sqlite-lines](https://github.com/asg017/sqlite-lines) ★402 | C loadable extension, not an application workload |
| dogsheep/* (Simon Willison) | Ingest tools whose analytics layer is Datasette (scored above); suite repos largely dormant |

## Batch 1 plan (top 3)

For each: fork to `AIKitLLC`, branch `rullite-optional-backend`,
integrate rullite as an **optional analytics backend** (feature
flag / env switch; SQLite stays default and source of truth), add a
bench harness that runs the project's own analytics queries on the
same synthetic dataset against (a) SQLite as the project uses it
today and (b) the rullite snapshot path, gate on exact equality of
results, then report BEFORE/AFTER medians with machine conditions.
PRs are opened **in the AIKitLLC forks** as Draft, marked ready to
submit upstream only on Tony's approval — no unsolicited upstream
PRs in this batch, no change to any upstream default behaviour.

Per-project integration notes (honest scope):

1. **agentlytics** — dashboard queries use `substr(date(...))`,
   `COALESCE`, `IS NOT NULL`, `LIKE`: **outside** the L3 SQL
   subset. The adapter therefore derives numeric columns at
   snapshot build (month/day/hour/dow codes from timestamps,
   dictionary codes for source/mode/folder, NULL → sentinel code)
   and answers the aggregations with rullite kernels over those
   columns. Text/date functions are computed at materialisation
   time, never silently approximated at query time.
2. **metrics-sqlite** — recorder writes stay on diesel/SQLite.
   The optional path snapshots the `metrics` table and answers
   summary/export aggregations from columns. Retention/DELETE
   maintenance stays on SQLite (it uses subqueries + pragmas,
   outside the subset).
3. **fim** — the integrity scan's *stored-hash side* is
   snapshotted (path dictionary, hash dictionary, size, mtime);
   scan-compare and per-directory/per-extension counts run on
   kernels. Live filesystem hashing is unchanged and is **not**
   part of the measured query workload; path point-lookups stay
   on SQLite.

Results are appended to this document as batch 1 lands, and each
fork PR carries its own BEFORE/AFTER section.
