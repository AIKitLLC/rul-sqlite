# Rulite Magnet Player — Chrome extension (MV3)

The **Chrome extension** version of the rulite magnet player. Same core
as the web player (`docs/magnet/`, live at
<https://aikitllc.github.io/rul-sqlite/magnet/>): paste a magnet link
(format `rulite-magnet/1`), the player fetches the manifest from the
Pages **seed peer**, verifies its BLAKE3 against the link's `xt`
*before trusting it*, fetches and verifies **every tile**, reassembles
the original `rulite-store` snapshot byte-for-byte, recomputes the
store checksum, loads the columns into the production rulite WASM
engine and runs Q1/Q5 with an EXACT-EQUAL verdict against the recorded
reference values.

What the extension adds over the web page:

- **Offline reopening** — verified snapshots are cached in the
  extension's own IndexedDB (keyed by the `xt` hash), so reopening the
  same magnet link works with the network off and says so
  ("loaded from local cache").
- **A toolbar button** that opens the player as a full extension page.
- Nothing else: no content scripts, no page scraping, no `<all_urls>`.
  The only host permission is `https://aikitllc.github.io/*` (the seed
  origin). Unknown magnet links fail cleanly with the fetch/hash error
  shown — v1's seed serves only the one recorded snapshot.

## Install (load unpacked)

Download the zip from the player page
(<https://aikitllc.github.io/rul-sqlite/magnet/> →
“Chrome extension” section) or build it from this repo (below), then:

1. Unzip `magnet-player-extension.zip` to a folder you keep
   (Chrome loads the extension *from that folder* — don't delete it).
2. Open `chrome://extensions`, enable **Developer mode** (top right).
3. Click **Load unpacked** and select the unzipped folder.
4. Click the 🧲 **Rulite Magnet Player** toolbar button, then
   **Load snapshot** (the recorded link is prefilled).

## Build the zip from source

```sh
extensions/magnet-player/build-zip.sh
# -> docs/magnet/magnet-player-extension.zip  (the Pages download)
```

## Verify the package (gates)

```sh
python3 extensions/magnet-player/check-package.py
```

Checks: `manifest.json` is valid MV3; every file the manifest and the
player reference is present in the zip; the bundled `blake3.umd.min.js`
and `engine/*` assets are **byte-identical** (SHA-256) to the web
player's shipped copies (`docs/magnet/blake3.umd.min.js`,
`docs/wasm/rul_sqlite_wasm.*`). The seed data itself is verified by
`docs/magnet/verify-seed.mjs` (byte-identical reassembly, Q1/Q5 exact).

## MV3 notes

- Inline scripts are banned on extension pages, so the player logic
  lives in `player.js` (extracted from the web player's inline module,
  with only seed-URL / engine-path / init changes).
- `content_security_policy.extension_pages` adds `'wasm-unsafe-eval'`
  (required for the rulite engine and the hash-wasm BLAKE3 WASM) and a
  `connect-src` limited to the seed origin.
- The WASM engine is initialised from bytes fetched out of the
  extension package itself (no streaming compile of a remote file).

## Not yet verified

A real **load-unpacked click-through in a user's Chrome** has not been
done from CI — that step is the owner's, same as the ReplayDB
extension v0.1 precedent. Everything verifiable without a browser
(manifest, package contents, asset identity, seed hash chain, engine
results in Node) is gated by the scripts above.
