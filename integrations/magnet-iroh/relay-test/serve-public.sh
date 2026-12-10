#!/usr/bin/env bash
# serve-public.sh — publish + serve the deterministic rulite snapshot
# over iroh using the DEFAULT N0 preset, i.e. the PUBLIC n0 relays.
#
# The whole trick of this script is what it does NOT set:
# MAGNET_IROH_RELAY is deliberately unset, so magnet-rulite's
# bind_endpoint() takes its default branch, Endpoint::bind(presets::N0)
# (src/main.rs), which registers with n0's public relay map. The local
# loopback relay used by run-demo.sh is NOT started here.
#
# Usage: ./serve-public.sh [serve-seconds]     (default 1800 = 30 min)
# Prints the magnet link once the provider is up, then keeps serving
# in the foreground until the timeout elapses or you Ctrl-C.
set -euo pipefail
cd "$(dirname "$0")/.."   # -> integrations/magnet-iroh

unset MAGNET_IROH_RELAY || true

BIN=./target/release/magnet-rulite
if [ ! -x "$BIN" ] || [ src/main.rs -nt "$BIN" ]; then
  echo "== building magnet-rulite (release, first run only) =="
  cargo build --release 2>&1 | tail -2
fi

WORK="${MAGNET_PUBLIC_WORK:-/tmp/magnet-rulite-public}"
SERVE_SECS="${1:-1800}"
rm -rf "$WORK"
mkdir -p "$WORK"

echo "== serve (provider node, public n0 relay path) =="
"$BIN" serve --store-dir "$WORK/store-src" --work "$WORK/provider" \
  --rows 100000 --serve-secs "$SERVE_SECS" > "$WORK/serve.log" 2>&1 &
SERVE_PID=$!
trap 'kill $SERVE_PID 2>/dev/null || true' EXIT

# Wait for the magnet link to appear.
for _ in $(seq 1 90); do
  [ -s "$WORK/provider/magnet.txt" ] && break
  kill -0 $SERVE_PID 2>/dev/null || { echo "provider died:"; cat "$WORK/serve.log"; exit 1; }
  sleep 1
done
[ -s "$WORK/provider/magnet.txt" ] || { echo "timed out waiting for magnet link:"; cat "$WORK/serve.log"; exit 1; }

MAGNET="$(cat "$WORK/provider/magnet.txt")"
echo
echo "MAGNET LINK (ticket rooted in the public n0 relay path):"
echo "$MAGNET"
echo
grep '^SERVING' "$WORK/serve.log" || true
echo
echo "Check the SERVING line above: addr should list Relay(https://...n0...)"
echo "and NOT Relay(http://127.0.0.1:3340/) (that would be the local relay)."
echo
echo "Expected table_checksum on the fetching side: 14529752754679203314"
echo "Fetch it from a second terminal or a second machine with:"
echo "  integrations/magnet-iroh/relay-test/fetch-public.sh '<paste magnet link>'"
echo
echo "Provider keeps serving for ${SERVE_SECS}s (Ctrl-C to stop)."
wait $SERVE_PID || true
