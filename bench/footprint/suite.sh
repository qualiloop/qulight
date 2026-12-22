#!/bin/sh
# Footprint benchmark suite for Qulight Observability. Runs inside a memory-limited Linux
# container (see run.sh) with the static binaries in /bench/bin, a Docker volume at /disk
# (real disk, fsync) and a tmpfs at /tmpfs. Appends one JSON object per measurement to
# $OUT (default /bench/results/raw.jsonl).
#
# usage: suite.sh [part...]   parts: binary cold disk burst lists month1m month10m iso10m
#                             faults grpc encodings (default: all but iso10m, faults,
#                             grpc and encodings)
#
# Settings (environment):
#   OUT            output file
#   BURST_SECS     length of the paced 5,000 spans/s burst (default 60)
#   TMPFS_BURST    span equivalents in the paced tmpfs burst (default 150000)
#   MAX_BURST_DISK, MAX_BURST_TMPFS
#                  span equivalents in each as-fast-as-possible burst (default 150000 on
#                  disk, 60000 on tmpfs: at full speed the store falls behind, and the
#                  write-ahead log must fit the 320 MB tmpfs, which counts towards the
#                  container's 512 MB)
#   LIVE_FACTOR    live ingest rate as a multiple of the monthly average (default 4)
#   BACKFILL_RATE  span equivalents per second while filling a month (default 2500)
#   DISK_CORPORA   corpora of the disk part (default "c5k c50k")
#   DISK_EXTRA     more VAR=value settings for the disk part's server (default none: the
#                  server's own defaults, request limits of 28 MiB included)
#   FAULT_PARTS    steps of the faults part (default "base limit full kill"; also crash:
#                  kill -9 in the middle of ingest, and torn: a write cut short at the end
#                  of the log)
#   CRASH_AFTER    seconds of ingest before the crash step kills the server (default 4)
#   GRPC_PROTOS    protocols of the grpc part (default "http grpc")
#   ENCODINGS      bodies of the encodings part (default "pb pb-gzip pb-zstd json json-gzip")
#   SEAL_TIMEOUT   seconds to wait for a month of days to seal (default 7200)
#   ISO_QUERY_SECS seconds of the query mix on the month not sealed yet (iso10m, default 600)
#   MONTH_TEMPLATE make: month1m/month10m stop after the backfill and keep the store in the
#                  disk volume (KEEP=1); use: start from a copy of that store instead of
#                  filling a new one (its days stay where the backfill put them)
#   MONTH_LISTS    1: also time each list and usage query over 31 days, after the
#                  live phase (MONTH_LISTS_RUNS times each, default 1)
#   ISO_REUSE      1: iso10m starts from the store an earlier iso10m run left in the disk
#                  volume (KEEP=1, stopped before its end) instead of filling a new one,
#                  and keeps it afterwards
set -u
B=/bench/bin
OUT=${OUT:-/bench/results/raw.jsonl}
LOGS=/bench/logs
BURST_SECS=${BURST_SECS:-60}
TMPFS_BURST=${TMPFS_BURST:-150000}
MAX_BURST_DISK=${MAX_BURST_DISK:-150000}
MAX_BURST_TMPFS=${MAX_BURST_TMPFS:-60000}
LIVE_FACTOR=${LIVE_FACTOR:-4}
SEAL_TIMEOUT=${SEAL_TIMEOUT:-7200}
BACKFILL_RATE=${BACKFILL_RATE:-2500}
PORT=4318
# Sealing held back (a restarted store would otherwise seal past days at once).
HOLD="QULIGHT_SEAL_IDLE_MINUTES=100000 QULIGHT_SEAL_AFTER_MINUTES=100000"
mkdir -p "$(dirname "$OUT")" "$LOGS" /bench/corpus
NOW=$(date +%s)
TODAY=$((NOW / 86400 * 86400))
DAY=86400

log() { echo "== $(date -u +%H:%M:%S) $*" >&2; }

# Run plbench and append its JSON line; on failure append an error line.
pb() {
  r=$("$B/plbench" "$@" 2>>"$LOGS/plbench.err")
  if [ $? -eq 0 ] && [ -n "$r" ]; then
    echo "$r" >> "$OUT"
  else
    echo "{\"step\":\"error\",\"command\":\"$1\",\"args\":\"$*\"}" >> "$OUT"
    log "plbench $1 failed, see $LOGS/plbench.err"
  fi
}

SRV=
start_server() { # name datadir [VAR=value...]
  n=$1; d=$2; shift 2
  mkdir -p "$d"
  env "$@" "$B/qulight" serve --data-dir "$d" --grpc-listen "${SRV_GRPC:-off}" --http-listen 127.0.0.1:$PORT \
    > "$LOGS/$n.serve.log" 2>&1 &
  SRV=$!
  i=0
  until wget -q -O /dev/null http://127.0.0.1:$PORT/health 2>/dev/null; do
    i=$((i + 1)); [ $i -gt 600 ] && { log "server $n did not start"; return 1; }
    sleep 0.05
  done
}
stop_server() { [ -n "$SRV" ] && kill -TERM "$SRV" 2>/dev/null && wait "$SRV" 2>/dev/null; SRV=; }
kill_server() { [ -n "$SRV" ] && kill -KILL "$SRV" 2>/dev/null && wait "$SRV" 2>/dev/null; SRV=; }
trap 'stop_server' EXIT

# Wait until the store has caught up with the write-ahead log (under 256 MiB left).
wal_drain() { # datadir label
  t=0
  while [ "$(du -sk "$1/wal" | cut -f1)" -gt 262144 ] && [ $t -lt 3600 ]; do sleep 10; t=$((t + 10)); done
  echo "{\"step\":\"wal-drain\",\"label\":\"$2\",\"secs\":$t,\"wal_kib\":$(du -sk "$1/wal" | cut -f1)}" >> "$OUT"
}

corpus() { # name args...  (protobuf files in /bench/corpus/name, made once)
  n=$1; shift
  [ -f "/bench/corpus/$n/manifest.json" ] && return 0
  log "generating corpus $n"
  "$B/qulight-corpus" volume --out "/bench/corpus/$n" --format pb "$@" >/dev/null 2>&1
}

part_binary() {
  log "binary size"
  echo "{\"step\":\"binary\",\"name\":\"qulight\",\"bytes\":$(stat -c %s $B/qulight),\"target\":\"x86_64-unknown-linux-musl\",\"version\":\"$($B/qulight --version)\"}" >> "$OUT"
}

part_cold() {
  log "cold start, empty data folder, 20 runs"
  rm -rf /disk/cold
  pb coldstart --runs 20 --idle-secs 0 --label empty --log "$LOGS/cold.serve.log" -- \
    "$B/qulight" serve --data-dir /disk/cold --grpc-listen off --http-listen 127.0.0.1:$PORT
  log "idle memory, 60 s after start"
  rm -rf /disk/idle
  start_server idle /disk/idle
  sleep 5
  pb idle --pid "$SRV" --secs 60 --label "idle, empty store"
  stop_server
  rm -rf /disk/cold /disk/idle
}

part_disk() {
  # The storage bake-off corpora: about 5 KB and 50 KB of OTLP protobuf per span.
  corpus c5k --spans 100000 --days 3 --text-scale 60 --seed 1 --start-unix $((TODAY - 4 * DAY))
  corpus c50k --spans 20000 --days 1 --text-scale 1450 --seed 2 --start-unix $((TODAY - 2 * DAY))
  for c in ${DISK_CORPORA:-c5k c50k}; do
    log "disk per span: $c"
    rm -rf /disk/$c
    # The server's default request limits (28 MiB), so the 50 KB corpus is measured as it
    # would run.
    # shellcheck disable=SC2086
    start_server "disk-$c" /disk/$c QULIGHT_SEAL_AFTER_MINUTES=0 QULIGHT_SEAL_IDLE_MINUTES=0 ${DISK_EXTRA:-} || continue
    pb send --corpus /bench/corpus/$c --conns 8 --pid "$SRV" --label "disk-$c ingest"
    pb wait-sealed --timeout 1800 --pid "$SRV" --label "disk-$c seal"
    pb count --label "disk-$c"
    stop_server
    spans=$(sed -n 's/.*"span_equivalents": *\([0-9]*\).*/\1/p' /bench/corpus/$c/manifest.json | head -1)
    pb disk --dir /disk/$c --spans "$spans" --label "disk-$c"
    echo "{\"step\":\"corpus\",\"label\":\"$c\",\"manifest\":$(cat /bench/corpus/$c/manifest.json)}" | tr -d '\n' >> "$OUT"
    echo >> "$OUT"
    rm -rf /disk/$c
  done
}

part_burst() {
  # Realistic mix (text scale 25, about 3.3 KB of protobuf per span equivalent).
  n=$((5000 * BURST_SECS))
  [ $n -lt "$TMPFS_BURST" ] && n=$TMPFS_BURST
  corpus burst --spans "$n" --days 1 --seed 3 --start-unix $((TODAY - 2 * DAY))
  for where in disk tmpfs; do
    d=/$where/burst
    if [ $where = disk ]; then max=0; full=$MAX_BURST_DISK; else max=$TMPFS_BURST; full=$MAX_BURST_TMPFS; fi
    log "burst on $where: paced 5,000 spans/s"
    rm -rf $d; start_server "burst-$where-paced" $d
    pb send --corpus /bench/corpus/burst --conns 16 --rate 5000 --max-secs "$BURST_SECS" --max-spans $max \
      --pid "$SRV" --label "burst $where paced 5000/s"
    stop_server; rm -rf $d
    for c in 8 32; do
      log "burst on $where: as fast as possible, $c connections"
      rm -rf $d; start_server "burst-$where-max$c" $d
      pb send --corpus /bench/corpus/burst --conns $c --max-spans "$full" \
        --pid "$SRV" --label "burst $where max $c conns"
      stop_server; rm -rf $d
    done
  done
}

month() { # label spans_per_month
  name=$1; per_month=$2
  d=/disk/$name
  rm -rf $d /bench/stop-$name
  # Backfill at BACKFILL_RATE with sealing held back, then let the store catch up with
  # the write-ahead log. Faster than the store indexes, the log grows by gigabytes (see
  # docs/storage.md). Then restart with the default settings.
  # MONTH_TEMPLATE=make stops after the backfill and keeps the store as a template in the
  # disk volume (with KEEP=1); MONTH_TEMPLATE=use starts from a copy of it, so the long
  # backfill runs once for several builds.
  tpl=/disk/$name-template
  if [ "${MONTH_TEMPLATE:-}" = use ] && [ -d $tpl/store ]; then
    log "$name: copying the backfilled store kept by an earlier run"
    cp -a $tpl $d
    echo "{\"step\":\"template\",\"label\":\"$name\",\"days_since_backfill\":$(( (TODAY - $(cat $tpl/today)) / DAY ))}" >> "$OUT"
  else
    log "$name: backfill 30 past days ($per_month span equivalents)"
    start_server "$name-backfill" $d QULIGHT_SEAL_IDLE_MINUTES=100000
    pb send --gen "$per_month" --days 30 --start-unix $((TODAY - 30 * DAY)) --seed 11 --conns 8 \
      --rate "$BACKFILL_RATE" --pid "$SRV" --label "$name backfill 30 days"
    pb disk --dir $d --label "$name after backfill"
    wal_drain $d "$name backfill"
    stop_server
    if [ "${MONTH_TEMPLATE:-}" = make ]; then
      rm -rf $tpl; echo "$TODAY" > $d/today; mv $d $tpl
      log "$name: backfilled store kept as $tpl"
      return
    fi
  fi
  start_server "$name" $d
  # Live phase: today's traffic at LIVE_FACTOR x the monthly average rate, the query mix
  # every 2 s, while the 30 past days seal. Ends 120 s after the last day is sealed.
  rate=$(awk "BEGIN{printf \"%.3f\", $per_month / (30 * 86400) * $LIVE_FACTOR}")
  log "$name: live at $rate spans/s with queries while days seal"
  pb send --gen 100000000 --days 1 --start-unix "$TODAY" --seed 12 --conns 2 --rate "$rate" \
    --stop-file /bench/stop-$name --pid "$SRV" --label "$name live ${LIVE_FACTOR}x average, queries, sealing" &
  L=$!
  pb queries --secs 100000 --every-ms 2000 --stop-file /bench/stop-$name --label "$name queries during live phase" &
  Q=$!
  pb wait-sealed --timeout "$SEAL_TIMEOUT" --label "$name seal 30 days"
  sleep 120
  touch /bench/stop-$name
  wait $L; wait $Q
  log "$name: readable session export"
  pb export --sessions 300 --pid "$SRV" --label "$name sealed month"
  log "$name: idle after the month"
  pb idle --pid "$SRV" --secs 60 --label "$name idle with a month stored"
  if [ "${MONTH_LISTS:-}" = 1 ]; then
    log "$name: each list and usage query over 31 days, once"
    pb lists --runs "${MONTH_LISTS_RUNS:-1}" --days 31 --pid "$SRV" --label "$name lists 31 days"
  fi
  log "$name: the query mix alone (no ingest, no sealing)"
  pb queries --secs 180 --every-ms 2000 --pid "$SRV" --label "$name queries alone on the sealed month"
  log "$name: burst, then kill -9, then restart with queries"
  pb send --gen 200000 --days 1 --start-unix "$TODAY" --seed 13 --conns 8 --max-secs 20 \
    --pid "$SRV" --label "$name burst before kill"
  kill_server
  pb restart --wal-dir $d/wal --secs 90 --label "$name restart after kill -9" --log "$LOGS/$name-restart.serve.log" -- \
    "$B/qulight" serve --data-dir $d --grpc-listen off --http-listen 127.0.0.1:$PORT
  pb coldstart --runs 5 --idle-secs 10 --label "$name cold start with a month stored" --log "$LOGS/$name-cold.serve.log" -- \
    "$B/qulight" serve --data-dir $d --grpc-listen off --http-listen 127.0.0.1:$PORT
  start_server "$name-count" $d
  pb count --label "$name month on disk"
  stop_server
  pb disk --dir $d --spans "$per_month" --label "$name month on disk"
  # Bytes of the sealed days' files by kind (sealed rows, digests, totals).
  sz() { find $d/store -name "$1" -type f -exec stat -c %s {} + | awk '{s+=$1} END {print s+0}'; }
  echo "{\"step\":\"files\",\"label\":\"$name month on disk\",\"days_with_totals\":$(find $d/store -name 'totals-*' | wc -l),\"sealed_bytes\":$(sz 'seal-*'),\"digest_bytes\":$(sz 'digest-*'),\"totals_bytes\":$(sz 'totals-*')}" >> "$OUT"
  rm -rf $d /bench/stop-$name
}

# Largest write-ahead log size (KiB) seen while $1 runs, sampled every 0.2 s into $2.
wal_watch() { # datadir outfile
  echo 0 > "$2"
  ( m=0; while [ -d "$1" ]; do
      k=$(du -sk "$1/wal" 2>/dev/null | cut -f1); [ -n "$k" ] && [ "$k" -gt "$m" ] && m=$k && echo $m > "$2"
      sleep 0.2
    done ) &
  WATCH=$!
}

# The /health answer, also when it is 503 (busybox wget prints no body then).
health_line() {
  printf 'GET /health HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' | nc -w 2 127.0.0.1 $PORT 2>/dev/null \
    | tr -d '\r' | sed -n '/^$/,$p' | tr '\n' ' '
}

# Counts the stored spans once the count has stopped changing (a restarted server
# replays its log in the background), and appends that count.
fault_count() { # label
  prev=; i=0; r=
  while [ $i -lt 120 ]; do
    r=$("$B/plbench" count --days 3 --label "$1" 2>>"$LOGS/plbench.err")
    [ -n "$prev" ] && [ "$r" = "$prev" ] && break
    prev=$r; i=$((i + 1)); sleep 5
  done
  echo "$r" >> "$OUT"
}

part_faults() {
  # Write-ahead log faults with 50 KB spans: a baseline, the log size limit reached and
  # drained, a full disk during ingest then freed, and kill -9 with a backlog then a
  # restart. Every run sends the same generated spans (seed 21) and must end with the same
  # span count as the baseline: nothing lost, nothing counted twice.
  n=${FAULT_SPANS:-4000}
  gen="--gen $n --days 1 --text-scale 1450 --seed 21 --start-unix $((TODAY - DAY))"
  # shellcheck disable=SC2086
  set -- $gen
  steps=${FAULT_PARTS:-base limit full kill}

  case " $steps " in *" base "*)
  log "faults: baseline"
  d=/disk/fbase; rm -rf $d
  start_server fault-base $d || return
  pb send "$@" --conns 8 --pid "$SRV" --label "faults baseline"
  fault_count "faults baseline"
  stop_server; rm -rf $d
  ;; esac

  case " $steps " in *" limit "*)
  # 16 MiB segments and a 48 MiB limit, so the limit is reached with this corpus.
  log "faults: log size limit 48 MiB"
  d=/disk/flimit; rm -rf $d
  start_server fault-limit $d QULIGHT_WAL_SEGMENT_BYTES=16MiB QULIGHT_WAL_MAX_BACKLOG_BYTES=48MiB || return
  wal_watch $d /bench/logs/flimit.max
  pb send "$@" --conns 8 --pid "$SRV" --label "faults limit 48MiB"
  fault_count "faults limit 48MiB"
  stop_server
  rm -rf $d; wait $WATCH 2>/dev/null
  echo "{\"step\":\"fault-wal-max\",\"label\":\"faults limit 48MiB\",\"wal_max_kib\":$(cat /bench/logs/flimit.max)}" >> "$OUT"
  grep "write-ahead log" "$LOGS/fault-limit.serve.log" > /bench/logs/flimit.events
  echo "{\"step\":\"fault-log\",\"label\":\"limit\",\"lines\":$(wc -l < /bench/logs/flimit.events)}" >> "$OUT"
  ;; esac

  case " $steps " in *" full "*)
  log "faults: disk full during ingest, then freed"
  d=/tmpfs/ffull; rm -rf $d /tmpfs/ballast /tmpfs/ballast2
  # Leave about 100 MB of the tmpfs free, the log limit off, so the disk fills first.
  free=$(df -k /tmpfs | awk 'NR==2{print $4}')
  dd if=/dev/zero of=/tmpfs/ballast bs=1024 count=$((free - 100 * 1024)) 2>/dev/null
  start_server fault-full $d QULIGHT_WAL_MAX_BACKLOG_BYTES=off || return
  pb send "$@" --conns 8 --tries-503 4000 --pid "$SRV" --label "faults disk full then freed" &
  S=$!
  t=0; state=
  while [ $t -lt 1500 ]; do
    state=$(health_line)
    case "$state" in *stopped-disk-full*) break;; esac
    sleep 0.1; t=$((t + 1))
  done
  # Take the rest of the space too, so the store cannot free any by flushing: only the
  # operator can.
  dd if=/dev/zero of=/tmpfs/ballast2 bs=65536 2>/dev/null
  log "health while full: $state"
  echo "{\"step\":\"fault-health\",\"label\":\"while full\",\"health\":\"$state\"}" >> "$OUT"
  sleep 15
  state=$(health_line)
  echo "{\"step\":\"fault-health\",\"label\":\"15 s later, still full\",\"health\":\"$state\"}" >> "$OUT"
  rm -f /tmpfs/ballast /tmpfs/ballast2
  log "ballast removed"
  t=0
  while [ $t -lt 600 ]; do
    state=$(health_line)
    case "$state" in *"wal_state: ok"*|*"wal_state: backpressure"*) break;; esac
    sleep 0.1; t=$((t + 1))
  done
  echo "{\"step\":\"fault-health\",\"label\":\"after freeing\",\"health\":\"$state\",\"secs\":$(awk "BEGIN{print $t/10}")}" >> "$OUT"
  wait $S
  fault_count "faults disk full then freed"
  grep "write-ahead log" "$LOGS/fault-full.serve.log" > /bench/logs/ffull.events
  echo "{\"step\":\"fault-log\",\"label\":\"disk full\",\"lines\":$(wc -l < /bench/logs/ffull.events)}" >> "$OUT"
  stop_server
  rm -rf $d
  ;; esac

  case " $steps " in *" crash "*)
  # kill -9 while requests are in flight; the sender then gets refused connections and
  # gives those requests up. After the restart everything is sent again, as an exporter
  # would retry: the count must come back to the baseline, with nothing counted twice.
  log "faults: kill -9 in the middle of ingest, restart, send everything again"
  d=/disk/fcrash; rm -rf $d
  start_server fault-crash $d || return
  pb send "$@" --conns 8 --pid "$SRV" --label "faults crash: before kill" &
  S=$!
  sleep "${CRASH_AFTER:-4}"
  wal=$(du -sk $d/wal | cut -f1)
  kill_server
  echo "{\"step\":\"fault-kill\",\"label\":\"crash: wal at kill\",\"wal_kib\":$wal}" >> "$OUT"
  wait $S
  start_server fault-crash-restart $d || return
  fault_count "faults crash: after restart"
  pb send "$@" --conns 8 --pid "$SRV" --label "faults crash: everything sent again"
  fault_count "faults crash: after sending again"
  stop_server
  rm -rf $d
  ;; esac

  case " $steps " in *" torn "*)
  # A write cut short at the end of the log, as a power cut leaves it: once everything is
  # acknowledged and the server killed, a frame header that promises 1 MiB is added to
  # the last segment, then 3,000 random bytes. The restart must cut them off, keep every
  # acknowledged span, and take new writes after the cut.
  log "faults: torn write at the end of the log, then restart"
  d=/disk/ftorn; rm -rf $d
  start_server fault-torn $d || return
  pb send "$@" --conns 8 --pid "$SRV" --label "faults torn: send"
  kill_server
  last=$(ls $d/wal/*.wal | tail -n 1)
  before=$(stat -c %s "$last")
  printf '\000\000\020\000\001\002\003\004' >> "$last"
  head -c 3000 /dev/urandom >> "$last"
  echo "{\"step\":\"fault-torn\",\"label\":\"torn tail added\",\"segment_bytes\":$before,\"bytes_added\":$(( $(stat -c %s "$last") - before ))}" >> "$OUT"
  start_server fault-torn-restart $d || return
  cut=$(grep -c "damaged bytes" "$LOGS/fault-torn-restart.serve.log")
  echo "{\"step\":\"fault-log\",\"label\":\"torn: lines about the cut\",\"lines\":$cut}" >> "$OUT"
  fault_count "faults torn tail then restart"
  pb send --gen 200 --days 1 --text-scale 1450 --seed 22 --start-unix $((TODAY - DAY)) \
    --conns 2 --pid "$SRV" --label "faults torn: new writes after the cut"
  fault_count "faults torn: after new writes"
  stop_server
  rm -rf $d
  ;; esac

  case " $steps " in *" kill "*)
  log "faults: kill -9 with a backlog, then restart"
  d=/disk/fkill; rm -rf $d
  start_server fault-kill $d || return
  pb send "$@" --conns 8 --pid "$SRV" --label "faults before kill"
  wal=$(du -sk $d/wal | cut -f1)
  kill_server
  echo "{\"step\":\"fault-kill\",\"label\":\"wal at kill\",\"wal_kib\":$wal}" >> "$OUT"
  start_server fault-kill-restart $d || return
  fault_count "faults kill -9 then restart"
  stop_server
  # And once more after a clean stop: the count must hold.
  start_server fault-kill-again $d || return
  fault_count "faults kill -9, restart, stop, start"
  stop_server
  rm -rf $d
  ;; esac
}

part_grpc() {
  # The same load over OTLP/HTTP and OTLP/gRPC (protobuf, no compression): a paced 5,000
  # spans/s burst with 16 connections, the burst corpus as fast as possible with 8
  # connections, and the 50 KB corpus (requests up to about 24 MiB) as fast as possible
  # with 8 connections. Each run on a new data folder.
  n=$((5000 * BURST_SECS))
  [ $n -lt "$TMPFS_BURST" ] && n=$TMPFS_BURST
  corpus burst --spans "$n" --days 1 --seed 3 --start-unix $((TODAY - 2 * DAY))
  corpus c50k --spans 20000 --days 1 --text-scale 1450 --seed 2 --start-unix $((TODAY - 2 * DAY))
  for proto in ${GRPC_PROTOS:-http grpc}; do
    d=/disk/g-$proto
    log "$proto: paced 5,000 spans/s"
    rm -rf $d; SRV_GRPC=127.0.0.1:4317 start_server "$proto-paced" $d || return
    pb send --proto $proto --corpus /bench/corpus/burst --conns 16 --rate 5000 --max-secs "$BURST_SECS" \
      --pid "$SRV" --label "$proto burst paced 5000/s 16 conns"
    stop_server; rm -rf $d
    log "$proto: burst corpus as fast as possible, 8 connections"
    SRV_GRPC=127.0.0.1:4317 start_server "$proto-max8" $d || return
    pb send --proto $proto --corpus /bench/corpus/burst --conns 8 --max-spans "$MAX_BURST_DISK" \
      --pid "$SRV" --label "$proto burst max 8 conns"
    stop_server; rm -rf $d
    log "$proto: 50 KB corpus as fast as possible, 8 connections"
    SRV_GRPC=127.0.0.1:4317 start_server "$proto-c50k" $d || return
    pb send --proto $proto --corpus /bench/corpus/c50k --conns 8 --pid "$SRV" --label "$proto c50k max 8 conns"
    fault_count "$proto c50k stored"
    stop_server; rm -rf $d
  done
}

part_encodings() {
  # The same requests over OTLP/HTTP as protobuf or JSON, without compression or with gzip
  # or zstd (the driver compresses each body before its clock starts): the burst corpus as
  # fast as possible with 8 connections, then the 50 KB corpus. Each on a new data folder.
  for c in burst c50k; do
    ec=enc-$c
    if [ ! -f "/bench/corpus/$ec/manifest.json" ]; then
      log "generating corpus $ec (protobuf and JSON)"
      if [ $c = burst ]; then
        "$B/qulight-corpus" volume --out "/bench/corpus/$ec" --format both --spans 60000 --days 1           --seed 3 --start-unix $((TODAY - 2 * DAY)) >/dev/null 2>&1
      else
        "$B/qulight-corpus" volume --out "/bench/corpus/$ec" --format both --spans 2000 --days 1           --text-scale 1450 --seed 2 --start-unix $((TODAY - 2 * DAY)) >/dev/null 2>&1
      fi
    fi
    for e in ${ENCODINGS:-pb pb-gzip pb-zstd json json-gzip}; do
      body=${e%%-*}; enc=identity
      case $e in *-*) enc=${e#*-} ;; esac
      d=/disk/e-$c-$e
      log "encodings: $c as $e, 8 connections"
      rm -rf $d; start_server "enc-$c-$e" $d || return
      pb send --corpus /bench/corpus/$ec --body $body --encoding $enc --conns 8         --pid "$SRV" --label "encodings $c $e 8 conns"
      fault_count "encodings $c $e stored"
      stop_server; rm -rf $d
    done
  done
}

part_lists() {
  # 100,000 span equivalents over the 7 past days: each list and usage query on its own,
  # 10 runs each, on the sealed days (digests) and on the same data not sealed (rows).
  corpus lists --spans 100000 --days 7 --seed 21 --start-unix $((TODAY - 7 * DAY))
  d=/disk/lists
  for mode in sealed rows; do
    rm -rf $d
    if [ $mode = sealed ]; then
      start_server lists-load $d QULIGHT_SEAL_AFTER_MINUTES=0 QULIGHT_SEAL_IDLE_MINUTES=0 || return
    else
      start_server lists-load $d $HOLD || return
    fi
    log "lists ($mode): load 100k span equivalents over 7 days"
    pb send --corpus /bench/corpus/lists --conns 8 --pid "$SRV" --label "lists $mode ingest"
    if [ $mode = sealed ]; then
      pb wait-sealed --timeout 1800 --pid "$SRV" --label "lists seal"
    else
      wal_drain $d "lists $mode"
    fi
    stop_server
    # A restarted store seals past days at once unless both delays are held back.
    if [ $mode = sealed ]; then start_server lists $d; else start_server lists $d $HOLD; fi
    log "lists ($mode): each query 10 times"
    pb lists --runs 10 --days 7 --pid "$SRV" --label "lists 100k spans 7 days $mode"
    pb idle --pid "$SRV" --secs 5 --label "lists $mode idle after the queries"
    stop_server
  done
  rm -rf $d
}

# A month at 10M with each load on its own, to tell what grows: the query mix on the
# month not sealed yet, sealing alone, then starts and queries on the sealed month.
part_iso10m() {
  name=iso10m; per_month=10000000; d=/disk/$name
  if [ "${ISO_REUSE:-}" = 1 ] && [ -d $d/store ]; then
    log "$name: reusing the store left by an earlier run"
  else
    rm -rf $d
    log "$name: backfill 30 past days ($per_month span equivalents)"
    start_server "$name-backfill" $d QULIGHT_SEAL_IDLE_MINUTES=100000 || return
    pb send --gen "$per_month" --days 30 --start-unix $((TODAY - 30 * DAY)) --seed 11 --conns 8 \
      --rate "$BACKFILL_RATE" --pid "$SRV" --label "$name backfill 30 days"
    wal_drain $d "$name backfill"
    pb idle --pid "$SRV" --secs 5 --label "$name after backfill, sealing held back"
    stop_server
  fi
  pb disk --dir $d --label "$name before sealing"
  log "$name: cold start, nothing sealed"
  pb coldstart --runs 5 --idle-secs 10 --label "$name cold start, not sealed" --log "$LOGS/$name-cold0.serve.log" -- \
    env $HOLD "$B/qulight" serve --data-dir $d --grpc-listen off --http-listen 127.0.0.1:$PORT
  log "$name: the query mix alone, nothing sealed"
  start_server "$name-q0" $d $HOLD || return
  pb queries --secs "${ISO_QUERY_SECS:-600}" --every-ms 2000 --pid "$SRV" --label "$name queries alone, not sealed"
  stop_server
  log "$name: sealing alone"
  start_server "$name-seal" $d || return
  pb wait-sealed --timeout "$SEAL_TIMEOUT" --pid "$SRV" --label "$name sealing alone"
  stop_server
  pb disk --dir $d --label "$name sealed"
  log "$name: cold start, sealed"
  pb coldstart --runs 5 --idle-secs 10 --label "$name cold start, sealed" --log "$LOGS/$name-cold1.serve.log" -- \
    "$B/qulight" serve --data-dir $d --grpc-listen off --http-listen 127.0.0.1:$PORT
  log "$name: queries alone, sealed"
  start_server "$name-q1" $d || return
  pb idle --pid "$SRV" --secs 10 --label "$name idle, sealed"
  pb lists --runs 3 --days 31 --pid "$SRV" --label "$name lists 31 days, sealed"
  pb queries --secs 180 --every-ms 2000 --pid "$SRV" --label "$name queries alone, sealed"
  stop_server
  [ "${ISO_REUSE:-}" = 1 ] || rm -rf $d
}

part_month1m() { month month1m 1000000; }
part_month10m() { month month10m 10000000; }

parts=${*:-binary cold disk burst lists month1m month10m}
log "suite: $parts (out $OUT)"
for p in $parts; do "part_$p"; done
log "done"
