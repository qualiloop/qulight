#!/bin/sh
# Training load for the profile-guided (PGO) release build: runs an instrumented
# `qulight` (built with RUSTFLAGS=-Cprofile-generate=<dir>) through ingest, seal, the
# lists, usage, text search and the query mix of the footprint benchmarks, on a generated
# corpus, then stops it with SIGTERM so the profile is written (a killed process writes
# none). Needs `plbench` (bench/footprint/driver) and curl or wget. Linux and macOS: on
# Windows the server stops on Ctrl-C only, which a script cannot send it reliably, so
# Windows builds are not profiled.
#
# usage: train.sh <qulight binary> <plbench binary> <work dir>
set -eu
P=$1; PB=$2; W=$3; PORT=${PORT:-14318}
SPANS=${TRAIN_SPANS:-200000}
DAY=86400; TODAY=$(( $(date +%s) / DAY * DAY ))
rm -rf "$W/data"; mkdir -p "$W/data"
log() { echo "pgo train: $*"; }
get() { if command -v curl >/dev/null 2>&1; then curl -fsS -o /dev/null "$1"; else wget -q -O /dev/null "$1"; fi; }

# Past days seal one minute after their last span.
QULIGHT_SEAL_IDLE_MINUTES=1 QULIGHT_AUTH=none "$P" serve --data-dir "$W/data" \
  --grpc-listen off --http-listen "127.0.0.1:$PORT" > "$W/server.log" 2>&1 &
SRV=$!
i=0; until get "http://127.0.0.1:$PORT/health" 2>/dev/null; do
  i=$((i+1)); [ $i -gt 600 ] && { cat "$W/server.log"; log "server did not start"; exit 1; }; sleep 0.1
done

log "ingest: $SPANS span equivalents over 3 past days, as fast as the server takes them"
"$PB" send --port "$PORT" --gen "$SPANS" --days 3 --start-unix $((TODAY - 4 * DAY)) --seed 11 --conns 8 --label "pgo past days"
log "seal"
"$PB" wait-sealed --port "$PORT" --timeout 1800 --label "pgo seal"
log "ingest today"
"$PB" send --port "$PORT" --gen $((SPANS / 10)) --days 1 --start-unix "$TODAY" --seed 12 --conns 2 --label "pgo today"
log "lists, usage and text search"
"$PB" lists --port "$PORT" --runs 3 --days 7 --label "pgo lists"
log "query mix"
"$PB" queries --port "$PORT" --secs "${TRAIN_MIX_SECS:-30}" --every-ms 250 --days 7 --label "pgo mix"

kill -TERM "$SRV"
wait "$SRV" || true
log "done"
