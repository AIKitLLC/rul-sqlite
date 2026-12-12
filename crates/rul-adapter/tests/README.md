# Rul falsification corpus

Append one named `.rl` file per mechanism. Its first comment contains
the operation (sum, gt or eq), comma-separated input or a dash for empty,
and the expected scalar or catalog rejection. Filters compare against 1.
Changing an existing fixture needs a corpus-only PR with a `## WHY` section.

Run `cargo test -p rulite-rul --test corpus` for the Tier 0 oracle, assembled
Tier 2 and cached frames. Run `bash wasm/build.sh && bash wasm/corpus.sh`
for the same fixtures in Node with actual WebAssembly. Only the test
module includes an assembler. The frame assertions use the regular module.
Compare NaNs by class. Verify-once refers to cache insertion and plan builds.
The upstream executor still checks the program on execution. Dictionary
interning and invalid-code mutations run in the columns crate.
