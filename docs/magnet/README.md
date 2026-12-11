# Magnet player (web) — rulite snapshots from a magnet link

`index.html` in this directory is the **web player** for rulite magnet
links (format `rulite-magnet/1`, introduced by the native Iroh prototype
in `integrations/magnet-iroh`, PR #69). Paste a magnet link and the page:

1. parses `xt` (BLAKE3 of the magnet manifest), `dn`, `epoch`, `rows`,
   `bytes` out of the link;
2. fetches the manifest, computes its BLAKE3 **in the browser** and
   refuses to trust it unless it equals `xt`;
3. fetches every tile by hash, verifies **every tile's BLAKE3**, and
   reassembles the original `rulite-store` snapshot files (data files
   first, the store `MANIFEST` last — the store's own publish order);
4. parses the store MANIFEST + raw column files, recomputes the store's
   table checksum (FNV-1a over the f64 values, same algorithm as
   `crates/store`), loads the columns into the production rulite WASM
   engine (`../wasm/`) and runs Q1 (count+sum) and Q5 (group-by),
   comparing against the recorded reference results for this snapshot;
5. caches the verified snapshot in IndexedDB keyed by the `xt` hash —
   reopening the same link loads locally with no downloads.

## Web mode vs the native prototype — what is real, what differs

- **Real, unchanged:** the magnet link format, the manifest, the tile
  set, every BLAKE3 hash, the reassembled snapshot bytes (byte-identical
  to the prototype's store), the checksum and the query results.
- **Different transport:** browsers cannot open Iroh/QUIC sockets, so in
  web mode the tiles are served over **HTTPS**. The link's `ticket`
  parameter (an Iroh BlobTicket) is **ignored** in web mode and the page
  says so.
- **Two seed sources, one trust root:** the player tries this site
  (GitHub Pages) first, then the **jsDelivr CDN mirror** of the same
  files in GitHub
  (`https://cdn.jsdelivr.net/gh/AIKitLLC/rul-sqlite@main/docs/magnet/seed/`),
  and shows which source served the snapshot. The mirror needs no trust:
  the manifest is verified against the link's `xt` and every tile is
  BLAKE3-verified, so a mirror can only serve the exact right bytes or
  fail loudly. (The Chrome extension still uses the Pages origin only —
  its CSP/host permissions pin that single origin by design.)
- **Snapshot as a GitHub Release:** the same snapshot is attached to
  the [`magnet-events-e2` release](https://github.com/AIKitLLC/rul-sqlite/releases/tag/magnet-events-e2)
  as `rulite-events-e2.zip` — the reassembled store directory
  (`MANIFEST` + the three `.col` files), consumable directly without
  tile reassembly. The magnet link is in the release notes.
- **v1 simplification:** the player reads **raw (enc 0)** f64 column
  files only — the trivial `u64 LE row count + f64 LE values` layout
  from `crates/store`. Compressed columns (`.ccol`, enc ≠ 0) are
  rejected with an explicit error. The seed snapshot uses raw columns,
  so the full flow above runs end-to-end for it.

## Seed snapshot (`seed/`)

The recorded epoch-2 snapshot of table `events` (deterministic
`gen_dataset`, 100,000 rows), published by the prototype tool and copied
here as static files:

- `seed/manifest.json` — the magnet manifest (2,579 B); its BLAKE3 is
  the link's `xt`: `57c3ad1d80a7cd59603164605fd5cebb7dab837034bd2738f8d229b4a61e9d42`
- `seed/tiles/<blake3>` — 13 tiles of 256 KiB (2,400,293 B of snapshot
  files; 2,402,872 B served including the manifest)

Reference results for this snapshot (source side, recorded
2026-12-09): Q1 count 100,000, sum 500,508,033; Q5 16 groups; table
checksum 14529752754679203314.

Regenerate with the prototype (branch `feat/magnet-iroh-prototype`):

```sh
cargo build --release --manifest-path integrations/magnet-iroh/Cargo.toml
integrations/magnet-iroh/target/release/magnet-rulite publish \
  --store-dir <store-dir> --work <work-dir> --rows 100000
# then copy <work-dir>/magnet-manifest.json -> seed/manifest.json
# and <work-dir>/tiles/* -> seed/tiles/
```

## FlyWire seed snapshot (`seed-flywire/`)

The first **real** dataset published in `rulite-magnet/1` format: the
**FlyWire FAFB v783** fruit-fly brain connectome (Codex snapshot 783),
materialised as one `rulite-store` snapshot with two tables:

- `neurons` — 139,255 rows × 7 f64 columns
  (`idx, x_nm, y_nm, z_nm, super_class_id, group_id, nt_id`): every
  neuron with both a classification and coordinates.
- `connections` — 246,962 rows × 3 f64 columns
  (`pre_idx, post_idx, synapses`): aggregated (pre, post) pairs with
  **≥ 25 total synapses** — the strong backbone of the connectome
  (11,799,971 of the 54,492,922 synapses across all 15,091,983 pairs in
  the unthresholded source). The threshold is a stated property of this
  snapshot, not a silent cut: weaker pairs are in the public source
  files, not in this web-sized seed.

Magnet link:

```
magnet:?xt=urn:blake3:c6365baba79047a52570263da4dd159845d92df227dc2bf45124a2030f8d74b8&dn=rulite-flywire-e3&epoch=3&rows=139255&bytes=13726267
```

- `seed-flywire/manifest.json` — the magnet manifest; its BLAKE3 is the
  link's `xt`: `c6365baba79047a52570263da4dd159845d92df227dc2bf45124a2030f8d74b8`
- `seed-flywire/tiles/<blake3>` — 60 tiles of 256 KiB
  (13726267 B of snapshot files; 13,736,269 B served including
  the manifest)

Reference results for this snapshot (source side, computed from the
public Codex flat files through the shipped WASM engine, recorded
2026-12-11 in `integrations/magnet-iroh/flywire-results-2026-12-11.json`):
neurons checksum 3152068384834483089; GROUP BY super_class = 10 classes
(optic 77,873; central 32,381; sensory 16,938; …); connections checksum
8972974146954334079; SUM(synapses) 11,799,971; hub neuron idx 91,297
(root 720575940628908500) with 853 partners / 25,724 synapses.
Measured on the published snapshot (Node verify harness, median of 15):
GROUP BY super_class 0.528 ms; hub scan 1.825 ms;
hub PK lookup 0.01 ms; fetch + verify of the full snapshot
461 ms on the harness machine.

**Data licence: CC BY-NC 4.0.** The FlyWire data and this derived
snapshot are CC BY-NC 4.0 (attribution required, non-commercial use
only) — FlyWire's guidelines state CC BY-NC 4.0 for the public release
while the Zenodo archive record states CC BY 4.0; this project follows
the stricter reading (ruling: `nebula-wasm/flybrain/adr/DATA_LICENCE.md`
in the fly-brain line). All code here is MIT; the licence split is data
vs code.

Regenerate:

```sh
cargo build --release --manifest-path integrations/magnet-iroh/Cargo.toml
# 1. materialise the store from the fly-brain column binaries
#    (nebula-wasm/flybrain/data/{neurons,edges}_cols.bin, produced by
#    prep.py from the Codex flat files)
integrations/magnet-iroh/target/release/build_flywire_store \
  --neurons-bin <neurons_cols.bin> --edges-bin <edges_cols.bin> \
  --out <store-dir> --min-synapses 25
# 2. tile it (manifest names the primary table, neurons)
integrations/magnet-iroh/target/release/magnet-rulite publish-store \
  --store-dir <store-dir> --work <work-dir> \
  --table-id 1 --table-name neurons
# then copy <work-dir>/magnet-manifest.json -> seed-flywire/manifest.json
# and <work-dir>/tiles/* -> seed-flywire/tiles/
```

Verify (also a CI gate, same workflow as the events seed):

```sh
node docs/magnet/verify-flywire.mjs [original-store-dir]
```

## Chrome extension

The same player also ships as an MV3 Chrome extension —
source in `extensions/magnet-player/`, packaged zip served from this
directory as `magnet-player-extension.zip` (linked in the player page's
“Chrome extension” section). It fetches the seed from this site, keeps
the identical verification flow, and caches verified snapshots in the
extension's IndexedDB for offline reopening.

## BLAKE3 in the browser

`blake3.umd.min.js` is vendored from the **hash-wasm** npm package
(v4, `dist/blake3.umd.min.js`, MIT © Dani Biró). It is a single
self-contained file with the BLAKE3 WASM binary inlined as base64 —
**no CDN and no runtime dependency**. It exposes
`window.hashwasm.blake3(bytes, 256) -> hex`.

## Verification (no browser needed)

```sh
node docs/magnet/verify-seed.mjs [original-store-dir]
```

Serves `docs/` locally, fetches manifest + tiles over HTTP, verifies
the full hash chain, byte-compares the reassembled files against the
original store (when a store dir is passed), and runs Q1/Q5 + checksum
through the shipped `docs/wasm` engine in Node. All checks must PASS.

The same gate runs in CI: `.github/workflows/magnet-seed-verify.yml`
triggers on any change to the seed, the verifier, the vendored BLAKE3,
or the shipped WASM engine (push to `main`, PRs, or manual dispatch)
and fails the run if any check fails — an unverifiable snapshot cannot
be published. The jsDelivr-served copy passes the identical checks
(manifest + all 13 tiles byte-identical to the repo files, verified
2026-12-10).
