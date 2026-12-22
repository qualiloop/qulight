#!/usr/bin/env bash
# Fast footprint regression gate for CI (a few minutes on a GitHub Linux runner).
# A small version of suite.sh: binary size, cold start, idle memory, memory during a short
# ingest run, disk per span on a small sealed corpus, and readable session export time.
# Fails when a number goes over its gate. The gates sit between today's measurements and
# the project targets, so a regression fails CI before it can break a target.
#
# usage: bench/footprint/ci.sh <qulight binary> <plbench binary> [results.json]
set -euo pipefail

bin=$1
plbench=$2
out=${3:-footprint-ci.json}

# Gates.
MAX_BINARY_BYTES=${MAX_BINARY_BYTES:-9437184}        # 9 MiB (target: under 12 MB)
MAX_COLD_START_MS=${MAX_COLD_START_MS:-100}          # p50 to /health (target: under 100 ms)
MAX_IDLE_KIB=${MAX_IDLE_KIB:-6144}                   # 6 MiB (target: under 8 MB)
MAX_INGEST_KIB=${MAX_INGEST_KIB:-32768}              # 32 MiB peak (target at 1M/month: 32 MB)
MAX_BYTES_PER_SPAN=${MAX_BYTES_PER_SPAN:-300}        # small corpus, about 4 KB per span (target: 300 B per 5 KB span)
MAX_EXPORT_P95_MS=${MAX_EXPORT_P95_MS:-250}          # session as Markdown (target: 250 ms)

work=$(mktemp -d)
port=4318
srv=
stop() { if [ -n "$srv" ]; then kill -TERM "$srv" 2>/dev/null || true; wait "$srv" 2>/dev/null || true; srv=; fi; }
trap 'stop; rm -rf "$work"' EXIT
start() { # datadir [VAR=value...]
  local d=$1; shift
  env "$@" "$bin" serve --data-dir "$d" --grpc-listen off --http-listen 127.0.0.1:$port > "$work/serve.log" 2>&1 &
  srv=$!
  for _ in $(seq 1 200); do curl -fs -o /dev/null http://127.0.0.1:$port/health && return 0; sleep 0.05; done
  cat "$work/serve.log"; return 1
}

today=$(( $(date +%s) / 86400 * 86400 ))
: > "$work/raw.jsonl"

echo "binary size"
echo "{\"step\":\"binary\",\"bytes\":$(wc -c < "$bin" | tr -d ' ')}" >> "$work/raw.jsonl"

echo "cold start (10 runs) and idle memory"
"$plbench" coldstart --runs 10 --idle-secs 5 --label empty --log "$work/cold.log" -- \
  "$bin" serve --data-dir "$work/cold" --grpc-listen off --http-listen 127.0.0.1:$port >> "$work/raw.jsonl"

echo "short ingest run: 30,000 span equivalents, realistic mix, 8 connections"
start "$work/ingest"
"$plbench" send --gen 30000 --days 1 --start-unix $((today - 2 * 86400)) --seed 21 --conns 8 \
  --pid "$srv" --label ingest >> "$work/raw.jsonl"
stop

echo "disk per span: 10,000 span equivalents of about 4 KB, sealed"
start "$work/disk" QULIGHT_SEAL_AFTER_MINUTES=0 QULIGHT_SEAL_IDLE_MINUTES=0
"$plbench" send --gen 10000 --days 1 --text-scale 60 --start-unix $((today - 2 * 86400)) --seed 1 \
  --conns 4 --label disk > "$work/disk-send.json"
cat "$work/disk-send.json" >> "$work/raw.jsonl"
"$plbench" wait-sealed --timeout 300 --label seal >> "$work/raw.jsonl"
echo "readable session export"
"$plbench" export --sessions 100 --label export >> "$work/raw.jsonl"
"$plbench" count --label disk > "$work/count.json"
cat "$work/count.json" >> "$work/raw.jsonl"
stop
# Spans as stored (log records that belong to a span are merged into it).
spans=$(jq '.span_count' "$work/count.json")
"$plbench" disk --dir "$work/disk" --spans "$spans" --label disk >> "$work/raw.jsonl"

"$plbench" merge --in "$work/raw.jsonl" --note ci > "$out"

pick() { jq -r "[.steps[] | select(.step == \"$1\" and ((.label // \"\") == \"$2\"))][0] | $3" "$out"; }
binary=$(pick binary "" .bytes)
cold=$(pick coldstart empty '.to_health.p50_ms')
idle=$(pick coldstart empty '.idle[0].rss_kib')
ingest=$(pick send ingest '.memory.peak_kib')
ingest_rate=$(pick send ingest '.spans_per_s')
bps=$(pick disk disk '.store_bytes_per_span')
sealed=$(pick wait-sealed seal '.all_sealed')
export_p95=$(pick export export '.markdown.p95_ms')

fail=0
row() { # name value gate unit
  local ok=pass
  if awk "BEGIN{exit !($2 > $3)}"; then ok=FAIL; fail=1; fi
  echo "| $1 | $2 $4 | $3 $4 | $ok |"
}
{
  echo "### Footprint gate"
  echo
  echo "| Measure | Value | Gate | |"
  echo "|---|---:|---:|---|"
  row "Binary (static musl)" "$binary" "$MAX_BINARY_BYTES" B
  row "Cold start to /health, p50" "$cold" "$MAX_COLD_START_MS" ms
  row "Idle RSS" "$idle" "$MAX_IDLE_KIB" KiB
  row "Peak RSS, 30k span ingest ($ingest_rate spans/s)" "$ingest" "$MAX_INGEST_KIB" KiB
  row "Sealed store per span (about 4 KB sent)" "$bps" "$MAX_BYTES_PER_SPAN" B
  row "Session as Markdown, p95" "$export_p95" "$MAX_EXPORT_P95_MS" ms
} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"
if [ "$sealed" != true ]; then echo "::error::days were not sealed within 300 s"; fail=1; fi
if [ "$(jq '[.steps[] | select(.step == "send") | .requests_failed] | add' "$out")" != 0 ]; then
  echo "::error::the server refused requests during ingest"; fail=1
fi
if [ "$(jq '[.steps[] | select(.step == "error")] | length' "$out")" != 0 ]; then
  echo "::error::a benchmark step failed"; fail=1
fi
[ $fail = 0 ] || { echo "::error::footprint gate failed (see the table)"; exit 1; }
