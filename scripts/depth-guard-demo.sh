#!/usr/bin/env bash
# The depth guard end to end, on a LOCAL network only:
#   mock SEP-40 price feed + Orbit depth oracle -> depth guard -> what a Blend v2 pool
#   would see from `lastprice` as depth goes fine, below minimum, stale, and back.
# Never writes to testnet or mainnet: the network passphrase is checked before anything runs.
#
# Prerequisites:
#   stellar container start local            # or: stellar container start local -p 8010:8000
#   (cd contracts/depth-oracle && stellar contract build)
#   (cd contracts/mock-price-feed && stellar contract build)
#   (cd contracts/depth-guard && stellar contract build)
#
# Environment (all optional):
#   ORBIT_NET       stellar CLI network name to use (default: local)
#   ORBIT_RPC_URL   if set, the network ORBIT_NET is (re)defined with this RPC URL and the
#                   standalone passphrase, e.g. ORBIT_RPC_URL=http://localhost:8010/rpc
#                   when port 8000 is taken.
set -euo pipefail

NET="${ORBIT_NET:-local}"
STANDALONE="Standalone Network ; February 2017"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if [ -n "${ORBIT_RPC_URL:-}" ]; then
  stellar network add "$NET" --rpc-url "$ORBIT_RPC_URL" --network-passphrase "$STANDALONE" >/dev/null 2>&1 \
    || { stellar network rm "$NET" >/dev/null 2>&1; stellar network add "$NET" --rpc-url "$ORBIT_RPC_URL" --network-passphrase "$STANDALONE"; }
fi
# Refuse anything that is not a standalone (local) network.
PASS=$(stellar network ls --long 2>/dev/null | awk -v n="Name: $NET" '$0==n{f=1;next} f&&/^Network passphrase:/{sub(/^Network passphrase: /,"");print;exit}')
[ "$PASS" = "$STANDALONE" ] || { echo "network '$NET' is not a local standalone network (passphrase: '$PASS'); refusing"; exit 1; }

ORACLE_WASM=contracts/depth-oracle/target/wasm32v1-none/release/orbit_depth_oracle.wasm
FEED_WASM=contracts/mock-price-feed/target/wasm32v1-none/release/orbit_mock_price_feed.wasm
GUARD_WASM=contracts/depth-guard/target/wasm32v1-none/release/orbit_depth_guard.wasm
for w in "$ORACLE_WASM" "$FEED_WASM" "$GUARD_WASM"; do [ -f "$w" ] || { echo "missing $w: build the contracts first"; exit 1; }; done

echo "== local network ($NET) and throwaway accounts"
fund() { # the local friendbot takes a while after the container starts
  stellar keys address "$1" >/dev/null 2>&1 || stellar keys generate "$1" >/dev/null 2>&1
  for _ in $(seq 1 60); do
    stellar keys fund "$1" --network "$NET" >/dev/null 2>&1 && return 0
    sleep 3
  done
  echo "could not fund $1 on $NET"; exit 1
}
for id in orbit-admin orbit-publisher orbit-stranger; do fund "$id"; done
ADMIN=$(stellar keys address orbit-admin)

echo "== deploy depth oracle, mock price feed, depth guard"
deploy() { stellar contract deploy --wasm "$1" --source orbit-admin --network "$NET" "${@:2}" 2>/dev/null; }
DEPTH=$(deploy "$ORACLE_WASM" -- --admin "$ADMIN" --publisher "$(stellar keys address orbit-publisher)")
FEED=$(deploy "$FEED_WASM")
# Depth read at the 10% band, at most 1h old, over at least 1 sample (local demo).
GUARD=$(deploy "$GUARD_WASM" -- --admin "$ADMIN" --underlying "$FEED" --depth_oracle "$DEPTH" \
  --params '{"band_bps":1000,"max_age_secs":3600,"min_samples":1}')
echo "depth oracle $DEPTH"
echo "price feed   $FEED"
echo "guard        $GUARD"

# A token address for the collateral asset (the guard only needs an address to key on).
TOKEN=$(stellar contract id asset --asset native --network "$NET")
ASSET="{\"Stellar\":\"$TOKEN\"}"

inv() { local id=$1 src=$2; shift 2; stellar contract invoke --id "$id" --source "$src" --network "$NET" "$@" 2>&1; }
read_guard() { inv "$GUARD" orbit-stranger --send=no -- "$@" | tail -1; }
publish_depth() { # exit_usd_whole timestamp
  local scaled=$(( $1 * 10000000 ))
  inv "$DEPTH" orbit-publisher -- publish \
    --updates "[{\"asset\":$ASSET,\"band_bps\":1000,\"exit_usd\":\"$scaled\",\"timestamp\":$2,\"samples\":24}]" >/dev/null
}
show() { printf "  %-44s status %-16s lastprice %s\n" "$1" "$(read_guard status --asset "$ASSET")" "$(read_guard lastprice --asset "$ASSET")"; }

echo "== price feed has a price; guard needs at least \$100,000 sellable within 10%"
inv "$FEED" orbit-admin -- set_price --asset "$ASSET" --price 100000000000000 >/dev/null
show "before configuring the asset"
inv "$GUARD" orbit-admin -- set_asset --asset "$ASSET" \
  --guard "{\"mode\":\"Guard\",\"depth_asset\":$ASSET,\"min_exit_usd\":\"1000000000000\"}" >/dev/null
show "configured, no depth published"

NOW=$(date +%s)
publish_depth 271086 $((NOW - 30))
show "depth \$271,086"
publish_depth 40000 $((NOW - 20))
show "depth falls to \$40,000"

echo "== a stranger cannot loosen the guard"
if inv "$GUARD" orbit-stranger -- set_asset --asset "$ASSET" \
  --guard "{\"mode\":\"Pass\",\"depth_asset\":$ASSET,\"min_exit_usd\":\"0\"}" >/dev/null; then
  echo "  UNEXPECTED: stranger changed the guard"; exit 1
else
  echo "  refused"
fi

echo "== admin switches the asset to Pass (the lever that keeps liquidations running)"
inv "$GUARD" orbit-admin -- set_asset --asset "$ASSET" \
  --guard "{\"mode\":\"Pass\",\"depth_asset\":$ASSET,\"min_exit_usd\":\"1000000000000\"}" >/dev/null
show "Pass mode, depth still \$40,000"

echo "== back to Guard with a 10s maximum age, then wait"
inv "$GUARD" orbit-admin -- set_asset --asset "$ASSET" \
  --guard "{\"mode\":\"Guard\",\"depth_asset\":$ASSET,\"min_exit_usd\":\"1000000000000\"}" >/dev/null
publish_depth 271086 "$(date +%s)"
inv "$GUARD" orbit-admin -- set_params --params '{"band_bps":1000,"max_age_secs":10,"min_samples":1}' >/dev/null
show "fresh depth \$271,086"
sleep 15
show "15s later, no new figure"
