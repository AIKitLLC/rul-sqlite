#!/usr/bin/env bash
# End-to-end demo: rulite snapshot -> tiles + magnet manifest -> magnet
# link -> second process fetches it over real Iroh (iroh-blobs) ->
# verifies hashes -> reassembles store -> Q1/Q5 exact-equality check.
#
# Usage: ./run-demo.sh [rows] [tile workdir]
# Requires: cargo (release build is triggered if the binary is stale).
set -euo pipefail
cd "$(dirname "$0")"

ROWS="${1:-100000}"
WORK="${2:-/tmp/magnet-rulite-demo}"
BIN=./target/release/magnet-rulite

if [ ! -x "$BIN" ] || [ src/main.rs -nt "$BIN" ]; then
  echo "== building =="
  cargo build --release 2>&1 | tail -2
fi

rm -rf "$WORK"
mkdir -p "$WORK"
STORE_SRC="$WORK/store-src"
STORE_DST="$WORK/store-dst"

# Local iroh relay (real iroh relay protocol over TCP/WebSocket).
# Needed on hosts where direct UDP sends are blocked (this sandbox:
# unconnected UDP sendto returns EPERM); with a relay configured,
# iroh carries the QUIC connection encapsulated via the relay.
RELAY_BIN=./target/release/rulite-relay
RELAY_PORT="${MAGNET_RELAY_PORT:-3340}"
export MAGNET_IROH_RELAY="http://127.0.0.1:${RELAY_PORT}/"
echo "== relay (iroh-relay server, local) =="
"$RELAY_BIN" "$RELAY_PORT" > "$WORK/relay.log" 2>&1 &
RELAY_PID=$!

echo "== serve (provider node) =="
"$BIN" serve --store-dir "$STORE_SRC" --work "$WORK/provider" \
  --rows "$ROWS" --serve-secs 120 > "$WORK/serve.log" 2>&1 &
SERVE_PID=$!
trap 'kill $SERVE_PID $RELAY_PID 2>/dev/null || true' EXIT

# Wait for the magnet link to appear.
for i in $(seq 1 60); do
  [ -s "$WORK/provider/magnet.txt" ] && break
  kill -0 $SERVE_PID 2>/dev/null || { echo "provider died:"; cat "$WORK/serve.log"; exit 1; }
  sleep 1
done
MAGNET="$(cat "$WORK/provider/magnet.txt")"
echo "MAGNET: $MAGNET"

echo "== fetch (receiver node, magnet link only) =="
"$BIN" fetch --magnet "$MAGNET" --out "$STORE_DST" | tee "$WORK/fetch.log"

kill $SERVE_PID $RELAY_PID 2>/dev/null || true
trap - EXIT
sleep 1
cat "$WORK/serve.log"

echo "== exact-equality check =="
SRC=$(grep '^SOURCE_RESULTS' "$WORK/serve.log" | sed 's/^SOURCE_RESULTS //')
DST=$(grep '^RECEIVER_RESULTS' "$WORK/fetch.log" | sed 's/^RECEIVER_RESULTS //')
echo "source:   $SRC"
echo "receiver: $DST"
if [ "$SRC" = "$DST" ]; then
  echo "VERDICT: EXACT-EQUAL (Q1 count+sum, Q5 group-by, table checksum, epoch)"
else
  echo "VERDICT: MISMATCH"
  exit 1
fi
grep '^TRANSFER' "$WORK/fetch.log" || true
grep '^PUBLISH' "$WORK/serve.log" || true
