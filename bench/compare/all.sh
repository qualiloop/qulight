#!/usr/bin/env bash
# Runs run.sh for each stack in turn. With LOCK=<file>, takes that file as a shared lock
# around each stack (created with noclobber, retried every 2 minutes, removed after the
# stack is torn down), so other benchmarks on the same machine do not overlap.
#
# usage: LOCK=path bench/compare/all.sh [stack...]   (default: every stack)
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
stacks=${*:-qulight phoenix jaeger tempo langfuse}
for s in $stacks; do
  if [ -n "${LOCK:-}" ]; then
    until (set -o noclobber; echo "plcmp $(date -u +%FT%TZ) compare $s (bench/compare)" > "$LOCK") 2>/dev/null; do
      sleep 120
    done
  fi
  echo "== $(date -u +%FT%TZ) $s"
  bash "$here/run.sh" "$s" > "$here/results/$s.log" 2>&1
  echo "== $(date -u +%FT%TZ) $s exit $?"
  [ -n "${LOCK:-}" ] && rm -f "$LOCK"
done
