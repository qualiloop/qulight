#!/usr/bin/env bash
# Run inside the isolated Ubuntu fixture directory, beside langfuse.sh and corpus.tsv.
set -euo pipefail
umask 077
mkdir -p raw
PY=${PY:-venv/bin/python}
step=${1:?setup|seed|bulk|verify|measure|stats}
if [ "$step" = setup ]; then
  exec bash ./langfuse.sh up
fi
test -f lf-seed.env || { echo "Run setup first" >&2; exit 2; }
source ./langfuse.sh noop
address
seedwhere="project_id='demo' AND start_time=fromUnixTimestamp64Milli(1797638580000,'UTC') AND trace_id='abcde123abcde123abcde123abcde123'"
bounds="project_id='demo' AND start_time >= toDateTime('2026-11-19 00:00:00','UTC') AND start_time < toDateTime('2026-12-19 00:00:00','UTC')"
count_seed(){ ch -q "SELECT count() FROM events_full WHERE $seedwhere"; }
count_bulk(){ ch -q "SELECT count() FROM $1 WHERE $bounds"; }
control(){
  local n
  n=$(count_seed)
  [ "$n" = 1 ] || { echo "Expected one seed, got $n" >&2; return 1; }
  ch -q "SELECT name,type,span_id,length(input),position(input,'WfgX43aH'),length(metadata_names),dateDiff('millisecond',start_time,end_time) FROM events_full WHERE $seedwhere"
  "$PY" lf.py check
}
stats(){
  ch -q "SELECT table, sum(rows),sum(bytes_on_disk),sum(data_uncompressed_bytes),count() FROM system.parts WHERE active AND database='default' GROUP BY table ORDER BY sum(bytes_on_disk) DESC" | tee raw/langfuse-tables.tsv
  ch -q "SELECT table,count() FROM system.merges WHERE database='default' GROUP BY table"
  docker stats --no-stream --format '{{.Name}} {{.MemUsage}}' $(dc ps -q)
}
bulk(){
  control
  local n start chunksize query
  test -s corpus.tsv
  test -s expected.txt
  # A failed partial insert should not be appended to or double-counted.
  n=$(count_bulk events_full)
  [ "$n" = 0 ] || { echo "Refusing to reuse $n rows inside the test window" >&2; return 1; }
  [ "$(count_bulk events_core)" = 0 ] || return 1
  ch -q "SELECT name FROM system.columns WHERE database='default' AND table='events_full' AND default_kind NOT IN ('ALIAS','MATERIALIZED','EPHEMERAL') ORDER BY position" >lf-columns
  query=$("$PY" lf.py sql <lf-columns)
  start=0
  chunksize=50000
  # head reads from a regular file on FD 3, leaving the offset at the next unread record.
  # Keep docker exec from consuming FD 3 or any subsequent shell input.
  exec 3<corpus.tsv
  while [ "$start" -lt "${COUNT:-10000000}" ]; do
    head -n "$chunksize" <&3 | ch --max_threads=2 --max_insert_threads=1 --max_memory_usage=2200000000 \
      --max_block_size=8192 --max_insert_block_size=8192 --min_insert_block_size_rows=16384 --async_insert=0 --query "$query"
    start=$((start + chunksize))
    echo "loaded through batch boundary $start"
  done
  exec 3<&-
}
verify(){
  local n x
  n=${COUNT:-10000000}
  for table in events_full events_core; do
    x=$(count_bulk "$table")
    echo "$table $x"
    [ "$x" = "$n" ] || return 1
  done
  # Test every row and all 30 days without holding 10M distinct IDs in memory.
  ch --max_threads=2 -q "SELECT toDate(start_time,'UTC') AS day,count(),
    countIf(length(trace_id)!=32 OR span_id!=right(trace_id,16) OR length(input)<100
      OR position(input,'WfgX43aH')>0 OR dateDiff('millisecond',start_time,end_time)!=50) AS invalid
    FROM events_full WHERE $bounds GROUP BY day ORDER BY day" >raw/langfuse-days.tsv
  awk -v n="$n" '{k+= $2; bad+= $3} END{print NR, k, bad; if(NR!=30 || k!=n || bad)exit 1}' raw/langfuse-days.tsv
  control
  stats
}
case "$step" in
  seed)
    if [ "$(count_seed)" = 0 ]; then "$PY" lf.py seed; fi
    for i in {1..90}; do
      if [ "$(count_seed)" = 1 ]; then break; fi
      sleep 2
    done
    control
    ;;
  check) control;;
  bulk) bulk;;
  verify) verify;;
  stats) stats;;
  measure) "$PY" lf.py measure;;
  *) echo "Unknown action" >&2; exit 2;;
esac
