#!/usr/bin/env bash
# fetch-public.sh '<magnet link>' — fetch a rulite snapshot given ONLY
# the magnet link, using the default N0 preset (public n0 relays and/or
# a direct connection, whichever iroh negotiates), then verify the
# table checksum against the known-good value for the deterministic
# events/epoch-2 snapshot.
#
# Run this in a second terminal (same Mac is fine for a first test —
# provider and receiver as separate processes over the public relay),
# or on a second machine for the real cross-machine test.
#
# Usage: ./fetch-public.sh 'magnet:?xt=urn:blake3:...&ticket=...'
set -euo pipefail
cd "$(dirname "$0")/.."   # -> integrations/magnet-iroh

unset MAGNET_IROH_RELAY || true

EXPECTED_CHECKSUM=14529752754679203314
EXPECTED_XT=57c3ad1d80a7cd59603164605fd5cebb7dab837034bd2738f8d229b4a61e9d42

if [ $# -ne 1 ]; then
  echo "usage: $0 '<magnet link>'" >&2
  exit 2
fi
MAGNET="$1"
case "$MAGNET" in
  "magnet:?xt=urn:blake3:${EXPECTED_XT}"*) ;;
  *) echo "WARNING: this link's xt is not the expected snapshot hash" >&2
     echo "         $EXPECTED_XT — fetching anyway; the checksum verdict" >&2
     echo "         below is the check that actually counts." >&2 ;;
esac

BIN=./target/release/magnet-rulite
if [ ! -x "$BIN" ] || [ src/main.rs -nt "$BIN" ]; then
  echo "== building magnet-rulite (release, first run only) =="
  cargo build --release 2>&1 | tail -2
fi

WORK="${MAGNET_PUBLIC_WORK:-/tmp/magnet-rulite-public}"
mkdir -p "$WORK"
OUT="$WORK/recv-store"
LOG="$WORK/fetch.log"
rm -rf "$OUT"

echo "== fetch (receiver node, magnet link only) =="
"$BIN" fetch --magnet "$MAGNET" --out "$OUT" 2>/dev/null | tee "$LOG"

LINE="$(grep '^RECEIVER_RESULTS' "$LOG")"
echo "$LINE"
GOT="$(printf '%s' "$LINE" | grep -o '"table_checksum":[0-9]*' | grep -o '[0-9]*$')"
if [ "$GOT" = "$EXPECTED_CHECKSUM" ]; then
  echo "VERDICT: EXACT-EQUAL (table_checksum $GOT == $EXPECTED_CHECKSUM)"
else
  echo "VERDICT: MISMATCH (got $GOT, expected $EXPECTED_CHECKSUM)"
  exit 1
fi
grep '^TRANSFER' "$LOG" || true
