#!/usr/bin/env bash
# Runs run.sh for a list of runs, one at a time, each into its own results file.
# usage: bench/compare/series.sh <results dir> <stack>-<n> ...   e.g. qulight-1 tempo-full-1
# Langfuse gets a 10 minute settle and a 5 minute idle sample (SETTLE_LANGFUSE,
# IDLE_LANGFUSE), since its first start keeps working for minutes after its health check.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
dir=${1:?usage: series.sh <results dir> <stack>-<n> ...}; shift
mkdir -p "$dir"
for r in "$@"; do
  s=${r%-*}
  env=()
  if [ "$s" = langfuse ]; then env=(SETTLE=${SETTLE_LANGFUSE:-600} IDLE=${IDLE_LANGFUSE:-300}); fi
  echo "== $(date -u +%FT%TZ) $r"
  env "${env[@]}" OUT="$dir/$r.json" bash "$here/run.sh" "$s" > "$dir/$r.log" 2>&1
  rc=$?
  echo "== $(date -u +%FT%TZ) $r exit $rc"
done
