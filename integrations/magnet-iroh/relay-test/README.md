# relay-test — first public-relay (n0) magnet test

Goal: produce the first rulite magnet link whose ticket is rooted in
the **public n0 relay path** (not the bundled loopback relay), fetch it
from a separate process/machine, and get the same EXACT-EQUAL verdict
as the local demo.

This kit changes **no code**. Section 1 documents why none is needed.

## TL;DR

On Tony's Mac (any host without this VM's UDP sandbox), from a clone of
this repo:

```bash
# Terminal 1 — provider
integrations/magnet-iroh/relay-test/serve-public.sh

# Terminal 2 (same Mac for the first test, another machine for the
# real one) — receiver, given ONLY the link printed above
integrations/magnet-iroh/relay-test/fetch-public.sh 'magnet:?xt=urn:blake3:...&ticket=...'
```

First run builds the release binary (`cargo build --release`); later
runs reuse it. The provider serves for 30 minutes by default
(`./serve-public.sh 3600` for an hour).

## 1. How the endpoint is configured today (code evidence)

All of it lives in one function, `bind_endpoint()` in
`integrations/magnet-iroh/src/main.rs` (lines 318–336 on `main`):

```rust
/// Bind an endpoint. If MAGNET_IROH_RELAY is set (e.g.
/// http://127.0.0.1:3340 for a local `iroh-relay --dev`), use it as
/// the only relay — …
async fn bind_endpoint() -> Result<iroh::Endpoint> {
    use iroh::{endpoint::presets, Endpoint, RelayMap, RelayMode, RelayUrl};
    if let Ok(url) = std::env::var("MAGNET_IROH_RELAY") {
        let relay_url: RelayUrl = url.parse().context("parse MAGNET_IROH_RELAY")?;
        let ep = Endpoint::builder(presets::N0)
            .relay_mode(RelayMode::Custom(RelayMap::from(relay_url)))
            .bind()
            .await?;
        return Ok(ep);
    }
    Ok(Endpoint::bind(presets::N0).await?)
}
```

- **Default branch (env var unset): `Endpoint::bind(presets::N0)`** —
  iroh's N0 preset, i.e. the default public n0 relay map and default
  discovery. On any normal host this already registers with n0's
  public relays. **No flag, env var, or code change is needed.**
- **Custom branch (env var set):** the endpoint is pinned to that one
  relay via `RelayMode::Custom`. Both `serve` and `fetch` go through
  `bind_endpoint()`, so the pin applies to both sides.
- The local relay enters the picture **only** because `run-demo.sh`
  exports it:

  ```bash
  export MAGNET_IROH_RELAY="http://127.0.0.1:${RELAY_PORT}/"
  ```

  and starts the bundled `rulite-relay` binary
  (`src/bin/rulite-relay.rs`, an iroh-relay 1.6 server on loopback).
  That was a workaround for this VM's sandbox, which returns EPERM on
  unconnected UDP `sendto` and therefore cannot reach n0's relays or
  do direct QUIC at all. It is a property of the demo script, **not**
  a code default.

Both kit scripts therefore do exactly one config thing:
`unset MAGNET_IROH_RELAY`.

## 2. What success looks like

Provider terminal (`serve-public.sh`):

- A `MAGNET LINK` is printed (also written to
  `/tmp/magnet-rulite-public/provider/magnet.txt`).
- The `SERVING ... addr=EndpointAddr { ... }` line lists a **public
  relay address**, e.g. `Relay(https://…n0…)` — contrast with the
  local demo, where it reads `Relay(http://127.0.0.1:3340/)`. If you
  see `127.0.0.1:3340` here, something re-set `MAGNET_IROH_RELAY`;
  stop and check the shell.
- `xt` in the link is the same stable snapshot hash as always:
  `57c3ad1d80a7cd59603164605fd5cebb7dab837034bd2738f8d229b4a61e9d42`
  (the ticket portion differs every run — see §3).

Receiver terminal (`fetch-public.sh '<link>'`):

- `TRANSFER tiles=13 tile_bytes=2400293 manifest_bytes=2579 total_bytes=2402872 secs=…`
  (seconds will be larger than the loopback demo's ~0.1 s — real
  internet path; the byte counts must match exactly).
- `VERIFY all tile + file blake3 hashes OK; store MANIFEST written last`
- Final line: `VERDICT: EXACT-EQUAL (table_checksum 14529752754679203314 == 14529752754679203314)`

Anything else — hash mismatch, MISMATCH verdict, connect timeout — is
a failed test; keep the logs (`/tmp/magnet-rulite-public/serve.log`
and `fetch.log`).

## 3. What the ticket encodes

The `ticket=` parameter is an iroh-blobs **BlobTicket** for the
manifest blob. Decoded, it carries:

- the provider's **EndpointAddr**: its endpoint id (public key), the
  relay URL it registered with (here: a public n0 relay), and any
  direct socket addresses it advertised;
- the **blob hash** of the magnet manifest — identical to the link's
  `xt`, and `fetch` asserts this before connecting;
- the blob **format** (raw).

So the ticket is how the receiver finds the provider: it connects to
the address inside the ticket (via the relay, upgrading to a direct
path if NAT traversal succeeds), then pulls the manifest blob, then
each tile blob by hash, verifying BLAKE3 at every step.

The provider's endpoint key is **ephemeral** (nothing persists it), so
every `serve` run produces a fresh ticket and a fresh magnet link,
while `xt` — the content hash — stays stable across runs. The link is
only valid while that provider process is serving.

## 4. Honest limits

- **No auth — the link is the capability.** Anyone holding the magnet
  link can fetch the snapshot while the provider serves. Integrity is
  guaranteed (every byte is BLAKE3-verified against the manifest named
  by `xt`), confidentiality is not: treat a magnet link like a bearer
  URL, share it only with intended recipients.
- **The relay sees metadata.** Payloads are QUIC/TLS-encrypted
  end-to-end between endpoints, but the relay necessarily learns the
  endpoint ids it connects, timing, and traffic sizes.
- **Public n0 relays are n0's free infrastructure**, not ours — no
  availability or rate guarantees; fine for tests and demos, not yet a
  production distribution channel.
- **Provider must stay online.** There is no pinning/persistence
  layer: when `serve` exits, the link dies (the content stays
  fetchable from any other provider that re-serves the same snapshot —
  `xt` would be identical).
- Snapshot scope is unchanged from the prototype: one deterministic
  f64 table (`events`, 100,000 rows, epoch 2), 13 tiles, no tile GC.

## 5. Known gap: direct-vs-relay path is not reported

The tool does **not** currently tell you whether a given fetch
connection actually travelled over the relay or upgraded to a direct
peer-to-peer path:

- `serve` prints `ADDR_NOW` every 10 s, but that is the endpoint's
  *advertised* address set (relay + direct candidates), not the path
  any live connection selected.
- `fetch` prints nothing about the connection after
  `endpoint.connect(...)` returns.

So a passing run proves "reachable via the public-relay-rooted
ticket", not "bytes flowed through the relay" — after hole-punching,
iroh may well have moved the connection to a direct path, which is
the outcome we ultimately want but cannot yet evidence from the logs.

### Drafted GitHub issue (NOT opened — needs Tony's go)

> **Title:** magnet-rulite: report whether a connection went direct or via relay
>
> **Body:**
> The magnet prototype's `serve` prints the endpoint's advertised
> address set (`ADDR_NOW`, every 10 s) and `fetch` prints nothing
> about its connection after `endpoint.connect()` returns. Neither
> side reports which path the QUIC connection actually selected —
> relayed via the configured relay, or a direct UDP path after hole
> punching.
>
> This matters for the public-relay test programme: a successful
> fetch through an n0-rooted ticket currently proves reachability,
> not the transport path, so "works over public relays" and "works
> direct, relay only used for rendezvous" are indistinguishable in
> our evidence.
>
> **Proposal:** after `connect()` in `cmd_fetch`, and for each
> accepted connection on the serve side, read the connection's path
> list from iroh 1.6's path API (e.g. the `Connection` paths watcher
> / `PathList`, whose entries distinguish relay from direct IP
> paths), and print a line such as
> `PATH type=relay url=https://…` or `PATH type=direct addr=ip:port`
> once connected and whenever the selected path changes. Also print
> the final selected path in the fetch summary next to `TRANSFER`.
>
> **Acceptance:** a loopback-relay demo run shows `type=relay` on
> both sides; a public n0 run shows the actual selected path on both
> sides; no change to transfer or verification behaviour (demo stays
> EXACT-EQUAL).

## 6. Local regression (this kit's baseline)

Re-verified on the Rumi VM (sandbox, local relay) against `main`
after this kit was written — `run-demo.sh` unchanged:

- `PUBLISH manifest_hash=57c3ad1d… manifest_bytes=2579`
- `TRANSFER tiles=13 … total_bytes=2402872 secs=0.096`
- `VERDICT: EXACT-EQUAL` — Q1 count 100,000 / sum 500,508,033,
  Q5 16 groups, `table_checksum` 14529752754679203314 on both sides.
