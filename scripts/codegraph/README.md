# CodeGraph evidence and experiments

Run from the repository root. CI runs the offline scoring and ranking checks. No model, public corpus, or additional parser is required to build the engine.

## Ingestion (#162)

Rust callers keep strict `ingest_dir`. For exploratory use call `ingest_dir_with_policy(root, DecodePolicy::SkipInvalidUtf8)`. Retain the entire IngestReport alongside the snapshot. Inspect files_seen, skipped (relative path and valid UTF-8 prefix length), and is_complete() before making any negative inference. An all-skipped tree is incomplete. Other I/O errors still fail. The existing graph store alone does not persist the report. Decoding success says nothing about type resolution.

## Paired retrieval (#163)

- Run `python3 scripts/codegraph/score.py` and `python3 scripts/codegraph/test_rank.py`. The first regrades recorded answers. The second tests a real rank change, stable tie order and rejection of mismatched edge paths.
- luna.json contains the recorded evidence, question, manually checked source reference relative to crates/, answer key, and per-arm [text, answer, elapsed ms, input tokens, output tokens]. Source revision ac2fbcdd7952d43db4d68327906221ee74606423. GPT-6 Luna low via Codex CLI 0.169.0, separate calls, rg first on odd questions. Both arms had a crate and seed symbol. The first suite used sorted ripgrep with five context lines. The second used matching lines with enclosing function names and task-specific filtering. Graph arms prepended call relations. Evidence capped at 480 Qwen2.5-Coder 0.5B tokenizer tokens before reuse with Luna. Input includes system/cache tokens, time includes CLI and network. Answer presence is a lexical proxy. Abstention uses an explicit regex. One observation per arm, separate from Muse #152.
- Prompt with literal placeholders and no trailing newline

~~~
Do not use tools. Use only the Rust evidence below. Return just the exact function identifier or integer, no prose or punctuation.
{evidence}
Question: {question}
Only the answer:
~~~

### Optional public localization run

Requires Python 3.9+, curl, network and a fresh scratch directory. This downloads source archives but never builds the target projects. Use a case-sensitive filesystem where available.

~~~sh
cargo build --locked --release -p rulite-codegraph --example retrieval
repo="$PWD"
(cd "$(mktemp -d)" && python3 "$repo/scripts/codegraph/public.py" "$repo/target/release/examples/retrieval")
~~~

[Multilingual test set](https://huggingface.co/datasets/SWE-bench/SWE-bench_Multilingual), 43 Rust tasks across seven projects, pinned by task ID and SHA-256 over repo, base SHA, problem statement and patch. Rank existing .rs paths at base by issue text alone. Use patch paths only for scoring. BM25 uses path plus contents, k1 1.2, b 0.75. Add 25% of each top-ten file score split equally among distinct undirected cross-file call neighbors. Sort ties by path. Both arms exclude the same undecodable files. Require identical repeat ranks and compare every row to reference.csv. Inspect changed rows before updating any baseline.

35/43 snapshots fully decoded. Eight bat snapshots skipped tests/snapshots/sample.modified.rs. Hit@1 rose from 7 to 8 and Hit@5 fell from 20 to 19. This measures localization only. No official patch resolution score. Treat these 43 as development data. holdout.json freezes 20 separate merged PRs by number and SHA from clap and serde. No scoring or tuning on this set yet. For confirmation use PR title only at the first parent of the merge, score existing Rust paths touched by that merge, report ineligible cases, and keep Hit@5 primary. This separate PR proxy must be reported separately from issue localization.

## Optional syntax and identity experiments (#164, #165)

~~~sh
cargo build --release --locked -p rulite-codegraph --example syntax_baseline
python3.12 -m venv /tmp/rulite-parser-env
/tmp/rulite-parser-env/bin/python -m pip install -r scripts/codegraph/requirements.txt
/tmp/rulite-parser-env/bin/python scripts/codegraph/evaluate.py target/release/examples/syntax_baseline
~~~

The Python host adapter emits function nodes and call observations with byte offsets. It does not replace Rust ingestion or change the WASM dependency graph. A bare name with one match is only a candidate. Aliases without a local definition and qualified calls remain unresolved. Ambiguous calls retain all candidates. Macro bodies are opaque. Malformed files are reported and excluded. The hand-labelled Rust/TS/TSX fixture scores multisets projected to file and name. It includes intentionally unresolved calls and is not a compilable application.

| Frontend | Function precision / recall | Call precision / recall |
|---|---|---|
| Existing | 9/9 and 9/10 | 1/4 and 1/5 |
| Tree-sitter experiment | 10/10 and 10/10 | 5/5 and 5/5 |

One illustrative Apple M1 macOS process run on the fixture with /usr/bin/time -l measured under 0.01 s and 1,802,240 bytes peak RSS for the release example, 0.17 s and 23,789,568 bytes for Python 3.12 importing and building a snapshot. Startup dominates. Three optional wheels occupied about 4.4 MiB installed. The workloads differ in output and embedding work. Retain the current default until larger, independent samples justify integration.

Version 1 sidecars bind repo and revision. Array indices are local to that snapshot. Keys include language extension, relative path, scope (modules, owners, traits, enclosing functions), kind and name. Byte spans distinguish duplicate observations within a snapshot only. Key collisions are ambiguous. Compare adjacent complete snapshots with lineage(). Exact body hashes suggest copies or moves without joining histories. A delete followed by later recreation is a new observation. The existing ARCADE report format and delta remain unchanged. File-level consumers need no sidecar.

## Frozen PR experiment

See [the protocol](PROTOCOL.md). This set has now been used for evaluation. Reserve new repositories for any future claim. Run from the root with the optional parser environment above active and Git available.

~~~sh
python scripts/codegraph/test_hybrid.py
python scripts/codegraph/test_rank.py
cargo build --release --locked -p rulite-codegraph --example retrieval
root="$PWD"
s="$root/scripts/codegraph"
cd "$(mktemp -d)"
python "$s/fetch_pr.py"
python "$s/hybrid.py" "$root/target/release/examples/retrieval"
python "$s/score_pr.py"
~~~

The fetcher clones two public repositories and archives Rust files at each first parent. Use a fresh scratch directory. The titles are frozen by merge SHA. Five API base SHAs differ from the actual first parent. The query excludes all changed paths and patch text. Scores use changed paths as a proxy for relevance, including tests and incidental edits.

Only run the following optional commands for the pinned public data if you want Codex CLI to send titles, candidate file names and matching function names to GPT-6 Luna using your account. Model calls consume quota. The runner resumes from saved responses in the current directory. Check prompts before reuse. Run in a fresh directory to measure new responses.

~~~sh
python "$s/luna_pr.py"
python "$s/score_pr.py" --luna
~~~

The experiment uses unique name candidates and simple self, Self and explicit owner references. It cannot disambiguate Rust types or expand macros. Tree-sitter reported 13 test files with parse errors per clap snapshot and none in serde. Those files remain eligible for lexical and heuristic signals. They are absent from syntax evidence. No decoding skips occurred.

Three clap PRs (#6582, #6576, #6570) had no existing changed Rust path. Of the 17 remaining PRs, BM25 and hybrid each located a changed file in the first five on 12. The heuristic graph variant hit 11. Treat the hybrid as an experiment, not a new default.
