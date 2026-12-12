# Portable MCP packages

Choose a successful **main** run of [Portable MCP packages](https://github.com/AIKitLLC/rul-sqlite/actions/workflows/packages.yml?query=branch%3Amain).
Check the repository, revision and runner before downloading. GitHub may
require sign-in to download Actions artifacts. They expire. These builds
are revisioned CI artifacts with no platform signing or notarization.
The archive name uses the actual Rust host triple.

Extract the outer Actions artifact into a fresh directory. It contains
a package ZIP, SHA256SUMS and an external lookup report. Compare the hash
before extracting the inner archive. A checksum detects changed bytes.
Trust in the producer depends on the Actions run.

On Linux or macOS, in the extracted directory:

```sh
shasum -a 256 -c SHA256SUMS && unzip rulite-mcp-*.zip -d candidate
cat candidate/build.json
./candidate/rulite-mcp --rows 128 execute '{"op":"describe"}'
```

On Windows PowerShell:

```powershell
$archive = Get-Item .\rulite-mcp-*.zip
$expected = ((Get-Content .\SHA256SUMS -Raw) -split '\s+')[0]
if ((Get-FileHash -Algorithm SHA256 $archive.FullName).Hash -ne $expected) { throw "Checksum mismatch" }
Expand-Archive $archive.FullName -DestinationPath candidate
Get-Content .\candidate\build.json
.\candidate\rulite-mcp.exe skills
```

Compare the full revision in build.json with the run. Keep the last known
good directory intact, test the candidate, then point the MCP client at its
absolute executable path. To roll back, restore the old client path and
restart the process. Do not overwrite an active executable.

## BEFORE/AFTER

Previously the standalone smoke covered Linux x86-64 and the generated
demo. The matrix now builds on three OS families and tests the exact bytes
read from each archive, with negative checksum and revision controls.
It exercises stdio discovery and execution, then 20 fresh external
snapshot lookups and one refusal with the wrong manifest digest.

A separate M1 comparison (macOS 26.7.3, rustc 1.100.1, native release) used
817dcef and the streaming cursor revision 1636fea. Same process-start
protocol, one preflight and 50 measured starts per side, alternating order,
OS cache warm. Each startup loads a compressed store made from all 2,522
entries in mime-db 1.54.0 as pinned in the SDK lockfile. Every answer is
checked against the original type and extensions. [Raw samples](checks/cold/external.json).

| Spawn to first lookup response | Before | After |
|---|---:|---:|
| Median | 5.353 ms | 5.249 ms |
| p95 | 8.567 ms | 9.131 ms |

The p95 increased in this run. Packaging itself does not change the
server code. No startup speed improvement is claimed. This is one external
dataset with exact text lookup. The result does not cover arbitrary packs.

## Reproduce in a clean checkout

```sh
npm ci --prefix scripts/mcp_clients --ignore-scripts --no-audit --no-fund
cargo build --locked --release -p rulite-mcp --bin rulite-mcp --example mime_store
python3 scripts/bundle.py
python3 scripts/bench_compare/pack_start.py target/release/rulite-mcp target/release/examples/mime_store scripts/mcp_clients/node_modules/mime-db/db.json
```

For a paired comparison use the same compiler and flags on both revisions
and pass the earlier executable as `--before PATH` to the last command.
