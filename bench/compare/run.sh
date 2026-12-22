#!/usr/bin/env bash
# Side by side footprint of Qulight Observability and other tracing backends, each in its
# default self-host setup, under the same load. Method and results: docs/compare.md.
#
# usage: bench/compare/run.sh <stack>      stack: qulight langfuse phoenix jaeger tempo, or
#        one of the extra setups: tempo-full (attribute limit off), jaeger-badger (Badger
#        on a volume), phoenix-pg (Phoenix on Postgres)
#   OUT=path      results file (default bench/compare/results/<stack>.json)
#   SPANS=100000  spans to send (traces only: no log records or metrics, which most of
#                 the other tools do not take)
#   RATE=500      spans per second (paced), CONNS=4 connections
#   SEED=11       corpus seed (qulight_corpus::volume, text scale 25, the burst mix)
#   SETTLE=120    seconds after the stack is ready before the idle sample
#   IDLE=60       seconds of each idle sample
#   DRAIN=900     longest wait for the stored count to stop changing after the send
#   LATE=900      seconds after the first disk reading before the second one (background
#                 merges, block flushes; Qulight waits for its days to be sealed first)
#
# Needs Docker, bash, python and (for tempo) curl; installs nothing on the host. The binaries (qulight, plbench)
# come from the plcmp-bench volume that `BUILD=only KEEP=1 PREFIX=plcmp
# bench/footprint/run.sh` fills. Every container, network and volume is named plcmp-* and
# removed at the end. Writes bench/compare/results/<stack>.json (one JSON object per line).
set -euo pipefail
export MSYS_NO_PATHCONV=1

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
stack=${1:?usage: run.sh <stack>}
SPANS=${SPANS:-100000}
RATE=${RATE:-500}
CONNS=${CONNS:-4}
SEED=${SEED:-11}
SETTLE=${SETTLE:-120}
IDLE=${IDLE:-60}
DRAIN=${DRAIN:-900}
alpine=alpine:3.23
out=${OUT:-$here/results/$stack.json}
mkdir -p "$(dirname "$out")"
: > "$out"
if pwd -W >/dev/null 2>&1; then hm=$(cd "$here" && pwd -W); else hm=$here; fi

emit() { echo "$1" >> "$out"; echo "$1"; }
now() { date +%s.%N; }

# ---- stacks --------------------------------------------------------------------------
# Each stack defines: up, target (container the driver shares a network with), port,
# path, auth, ready (health check), count (spans stored), containers, volumes, down.

lf=(docker compose -p plcmp-langfuse -f "$hm/langfuse/docker-compose.upstream.yml"
  -f "$hm/langfuse/docker-compose.override.yml")
tp=(docker compose -p plcmp-tempo -f "$hm/tempo/upstream/docker-compose.yaml"
  -f "$hm/tempo/docker-compose.override.yml")
px=(docker compose -p plcmp-phoenix-pg -f "$hm/phoenix/docker-compose.yml")
# Tempo's example files are AGPL-3.0: downloaded at the commit the results were made with,
# not kept in this repository.
tempo_example=https://raw.githubusercontent.com/grafana/tempo/07c602f9c009c4380947c6fa7129275322351d0a/example/docker-compose/single-binary

case $stack in
qulight)
  target=plcmp-qulight; port=4318; path=/v1/traces; auth=
  up() {
    # The install page's command, without host ports, from the image the Dockerfile
    # builds around the release binary (see run.sh in bench/footprint).
    docker run -d --name plcmp-qulight -v plcmp-qulight-data:/data plcmp-qulight:bench >/dev/null
  }
  ready() { probe "http://127.0.0.1:4318/health"; }
  # Listening on 0.0.0.0 in the container, so keys are required (install page: `key
  # create`); one key with scope full sends and reads.
  setup() {
    key=$(docker exec plcmp-qulight /qulight key create bench --scope full | grep -o 'ql_[0-9a-f]*' | head -n 1)
    auth="Bearer $key"
  }
  count() {
    local to; to=$(date -u -d '+2 days' +%F)
    docker exec plcmp-helper wget -q -T 60 -O - --header "Authorization: $auth" \
      "http://127.0.0.1:4318/api/v1/usage?from=2026-01-01&to=$to" 2>/dev/null |
      sed -n 's/.*"span_count":\([0-9]*\).*/\1/p' | head -n 1
  }
  volumes="plcmp-qulight-data"
  down() { docker rm -f plcmp-qulight >/dev/null; docker volume rm plcmp-qulight-data >/dev/null; }
  ;;
langfuse)
  target=plcmp-langfuse-langfuse-web-1; port=3000; path=/api/public/otel/v1/traces
  auth="Basic $(printf 'pk-lf-plcmp-local:sk-lf-plcmp-local' | base64 | tr -d '\n')"
  up() { "${lf[@]}" up -d >/dev/null 2>&1; }
  # The web container (Next.js) listens on its own address, not on loopback.
  ip_of() { docker inspect -f "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}" $target; }
  ready() { probe "http://$(ip_of):3000/api/public/health"; }
  setup() { send_host=$(ip_of); }
  count() {
    docker exec plcmp-langfuse-clickhouse-1 clickhouse-client --user clickhouse \
      --password clickhouse -q "SELECT max(r) FROM (SELECT table, sum(rows) AS r FROM system.parts WHERE active AND database = 'default' AND table IN ('observations', 'events', 'events_full', 'events_core') GROUP BY table)" 2>/dev/null || echo 0
  }
  volumes="plcmp-langfuse_langfuse_postgres_data plcmp-langfuse_langfuse_clickhouse_data plcmp-langfuse_langfuse_clickhouse_logs plcmp-langfuse_langfuse_minio_data plcmp-langfuse_langfuse_redis_data"
  down() { "${lf[@]}" down -v >/dev/null 2>&1; }
  ;;
phoenix)
  # Phoenix 22 turns authentication on by default. PHOENIX_ADMIN_SECRET is its documented
  # way to give a client a bearer token without the UI (a local, made-up value).
  phx_secret=plcmp-local-admin-secret-0123456789abcdef0123
  target=plcmp-phoenix; port=6006; path=/v1/traces; auth="Bearer $phx_secret"
  up() {
    # The quickstart's docker run, without host ports, plus a named volume on the working
    # folder so the SQLite file can be measured, the admin secret above, and its usage
    # telemetry off (it is on by default).
    docker run -d --name plcmp-phoenix -e PHOENIX_WORKING_DIR=/mnt/data \
      -e PHOENIX_SECRET=plcmp-local-phoenix-secret-0123456789abcdef \
      -e PHOENIX_ADMIN_SECRET=$phx_secret -e PHOENIX_TELEMETRY_ENABLED=false \
      -v plcmp-phoenix-data:/mnt/data arizephoenix/phoenix:latest >/dev/null
  }
  ready() { probe "http://127.0.0.1:6006/healthz"; }
  count() {
    docker exec plcmp-phoenix python3.13 -c "import sqlite3,glob;f=glob.glob('/mnt/data/*.db')[0];print(sqlite3.connect(f).execute('select count(*) from spans').fetchone()[0])" 2>/dev/null || echo 0
  }
  volumes="plcmp-phoenix-data"
  down() { docker rm -f plcmp-phoenix >/dev/null; docker volume rm plcmp-phoenix-data >/dev/null; }
  ;;
phoenix-pg)
  # Phoenix with Postgres, as in Phoenix's own docker-compose.yml (phoenix/docker-compose.yml
  # says what differs). Same secrets and telemetry setting as the SQLite run.
  phx_secret=plcmp-local-admin-secret-0123456789abcdef0123
  target=plcmp-phoenix-pg-phoenix-1; port=6006; path=/v1/traces; auth="Bearer $phx_secret"
  up() { "${px[@]}" up -d >/dev/null 2>&1; }
  ready() { probe "http://127.0.0.1:6006/healthz"; }
  count() {
    docker exec plcmp-phoenix-pg-db-1 psql -U postgres -tAc 'select count(*) from spans' 2>/dev/null || echo 0
  }
  volumes="plcmp-phoenix-pg_database_data"
  down() { "${px[@]}" down -v >/dev/null 2>&1; }
  ;;
jaeger)
  target=plcmp-jaeger; port=4318; path=/v1/traces; auth=
  up() {
    # The getting started command without host ports: in-memory storage.
    docker run -d --name plcmp-jaeger cr.jaegertracing.io/jaegertracing/jaeger:2.23.0 >/dev/null
  }
  ready() { probe "http://127.0.0.1:16686/"; }
  count() { metric 8888 'otelcol_receiver_accepted_spans'; }
  volumes=""
  down() { docker rm -f plcmp-jaeger >/dev/null; }
  ;;
jaeger-badger)
  # Jaeger's own Badger example (cmd/jaeger/config-badger.yaml at v2.23.0, see
  # jaeger/config-badger.yaml) with its folders on a named volume. The image runs as user
  # 10001, so the new volume is handed to that user first.
  target=plcmp-jaeger; port=4318; path=/v1/traces; auth=
  up() {
    docker volume create plcmp-jaeger-badger >/dev/null
    docker run --rm -v plcmp-jaeger-badger:/badger $alpine chown 10001:10001 /badger
    docker run -d --name plcmp-jaeger -v plcmp-jaeger-badger:/badger       -v "$hm/jaeger/config-badger.yaml:/etc/jaeger/config-badger.yaml:ro"       cr.jaegertracing.io/jaegertracing/jaeger:2.23.0 --config /etc/jaeger/config-badger.yaml >/dev/null
  }
  ready() { probe "http://127.0.0.1:16686/"; }
  count() { metric 8888 'otelcol_receiver_accepted_spans'; }
  volumes="plcmp-jaeger-badger"
  down() { docker rm -f plcmp-jaeger >/dev/null; docker volume rm plcmp-jaeger-badger >/dev/null; }
  ;;
tempo|tempo-full)
  target=plcmp-tempo-tempo-1; port=4318; path=/v1/traces; auth=
  mkdir -p "$here/tempo/upstream"
  for f in docker-compose.yaml tempo.yaml prometheus.yaml grafana-datasources.yaml; do
    curl -fsSL "$tempo_example/$f" > "$here/tempo/upstream/$f"
  done
  # tempo-full: the same example with the attribute size limit off (0 turns the check
  # off; the default cuts values over 2,048 bytes).
  if [ "$stack" = tempo-full ]; then
    sed -i 's/^distributor:$/&\n  max_attribute_bytes: 0/' "$here/tempo/upstream/tempo.yaml"
    grep -q '^  max_attribute_bytes: 0$' "$here/tempo/upstream/tempo.yaml"
  fi
  up() { "${tp[@]}" up -d >/dev/null 2>&1; }
  # The example config binds the OTLP receiver to the name "tempo", not to loopback.
  setup() { send_host=$(docker inspect -f "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}" $target); }
  ready() { probe "http://127.0.0.1:3200/ready"; }
  count() { metric 3200 'tempo_distributor_spans_received_total'; }
  volumes="plcmp-tempo_tempo-data"
  down() { "${tp[@]}" down -v >/dev/null 2>&1; }
  ;;
*) echo "unknown stack $stack" >&2; exit 2 ;;
esac

containers() {
  case $stack in
  langfuse) docker ps -q --filter label=com.docker.compose.project=plcmp-langfuse ;;
  tempo|tempo-full) docker ps -q --filter label=com.docker.compose.project=plcmp-tempo ;;
  phoenix-pg) docker ps -q --filter label=com.docker.compose.project=plcmp-phoenix-pg ;;
  *) echo "$target" ;;
  esac
}

# A helper container in the target's network, for health checks and metrics.
helper() {
  docker rm -f plcmp-helper >/dev/null 2>&1 || true
  docker run -d --name plcmp-helper --network container:$target $alpine sleep 100000 >/dev/null
}
# GET in the target's network; true on HTTP 200.
probe() {
  docker exec plcmp-helper wget -q -T 2 -O /dev/null "$1" >/dev/null 2>&1
}
# Sum of a Prometheus counter on a port of the target.
metric() {
  docker exec plcmp-helper wget -q -T 5 -O - "http://127.0.0.1:$1/metrics" 2>/dev/null |
    awk -v m="$2" 'index($0, m) == 1 { s += $NF } END { printf "%d\n", s }'
}

# Samples `docker stats` of the stack's containers every ~2 s into $1 until $2 exists.
sampler() {
  local file=$1 stop=$2
  while [ ! -e "$stop" ]; do
    docker stats --no-stream --format '{{.Name}},{{.MemUsage}},{{.CPUPerc}}' $(containers) 2>/dev/null |
      sed "s/^/$(date +%s),/" >> "$file" || true
    sleep 1
  done
}
# Runs the sampler for $2 seconds into $1.
sample_for() {
  local stop; stop=$(mktemp -u)
  sampler "$1" "$stop" & local pid=$!
  sleep "$2"; touch "$stop"; wait $pid; rm -f "$stop"
}
# Windows python wants Windows paths (MSYS path conversion is off for Docker).
winpath() { if command -v cygpath >/dev/null; then cygpath -m "$1"; else echo "$1"; fi; }
summ() { python "$(winpath "$here/summ.py")" "$(winpath "$1")"; }

work=$(mktemp -d)
cleanup() {
  touch "$work/stop" 2>/dev/null || true
  if [ -n "${spid:-}" ]; then kill "$spid" 2>/dev/null || true; fi
  docker rm -f plcmp-helper >/dev/null 2>&1 || true
  down 2>/dev/null || true
}
trap cleanup EXIT

# ---- run -----------------------------------------------------------------------------
echo "== $stack: start"
t0=$(now)
up
until docker inspect $target >/dev/null 2>&1; do sleep 0.2; done
helper
until ready; do
  sleep 0.2
  if python -c "import sys; sys.exit(0 if $(now) - $t0 > 600 else 1)"; then
    echo "not ready after 600 s" >&2; exit 1
  fi
done
ready_s=$(python -c "print(round($(now) - $t0, 1))")
if declare -F setup >/dev/null; then setup; fi
emit "{\"step\":\"start\",\"stack\":\"$stack\",\"ready_secs\":$ready_s,\"containers\":$(containers | wc -l)}"

echo "== $stack: settle $SETTLE s, idle $IDLE s"
sleep "$SETTLE"
sample_for "$work/idle.csv" "$IDLE"
emit "{\"step\":\"idle\",\"stack\":\"$stack\",\"memory\":$(summ "$work/idle.csv")}"

echo "== $stack: send $SPANS spans at $RATE/s"
start_unix=$(( $(date +%s) / 86400 * 86400 - 3 * 86400 ))
stop=$work/stop
sampler "$work/load.csv" "$stop" & spid=$!
send_json=$(docker run --rm --network container:$target -v plcmp-bench:/bench $alpine \
  /bench/bin/plbench send --host ${send_host:-127.0.0.1} --port $port --traces-path $path \
  ${auth:+--auth "$auth"} --traces-only 1 --gen $((SPANS * 3)) --max-spans $SPANS \
  --days 3 --seed $SEED --start-unix $start_unix --rate $RATE --conns $CONNS \
  --label "$stack" 2>"$work/send.err") || { echo "send failed:" >&2; tail -5 "$work/send.err" >&2; }
[ -n "$send_json" ] || send_json=null
sent_at=$(now)
# Wait until the stored count stops changing for 60 s (asynchronous ingest pipelines).
last=-1; same=0; c=0
while :; do
  c=$(count || true); c=${c:-0}
  if [ "$c" = "$last" ]; then same=$((same + 10)); else same=0; last=$c; fi
  [ $same -ge 60 ] && break
  python -c "import sys; sys.exit(0 if $(now) - $sent_at > $DRAIN else 1)" && break
  sleep 10
done
drained=$(python -c "print(round($(now) - $sent_at - $same, 1))")
touch "$stop"; wait $spid
emit "{\"step\":\"load\",\"stack\":\"$stack\",\"send\":$send_json,\"stored_count\":$c,\"drain_secs\":$drained,\"memory\":$(summ "$work/load.csv")}"

echo "== $stack: idle after load"
sample_for "$work/after.csv" "$IDLE"
emit "{\"step\":\"after\",\"stack\":\"$stack\",\"memory\":$(summ "$work/after.csv")}"

# Apparent size (du -sb) of each volume; with "allocated", the blocks in use instead
# (du -sk, in bytes), which is lower for sparse files such as Badger's preallocated logs.
disk_json() {
  local d="{" sep= v b
  for v in $volumes; do
    if [ "${1:-}" = allocated ]; then
      b=$(( $(docker run --rm -v "$v:/v:ro" $alpine du -sk /v | cut -f1) * 1024 ))
    else
      b=$(docker run --rm -v "$v:/v:ro" $alpine du -sb /v | cut -f1)
    fi
    d="$d$sep\"$v\":$b"; sep=,
  done
  echo "$d}"
}
# Bytes per top-level folder of each volume, as {"volume/folder": bytes}.
subdirs_json() {
  local d="{" sep= v line
  for v in $volumes; do
    while read -r b p; do
      d="$d$sep\"$v/${p#/v/}\":$b"; sep=,
    done < <(docker run --rm -v "$v:/v:ro" $alpine sh -c 'du -sb /v/* 2>/dev/null' || true)
  done
  echo "$d}"
}
# Qulight's own storage status (/v1/storage: days, sealed or not, log size).
storage_json() {
  if [ "$stack" = qulight ]; then
    docker exec plcmp-helper wget -q -T 30 -O - --header "Authorization: $auth" \
      "http://127.0.0.1:4318/v1/storage" 2>/dev/null || echo null
  else
    echo null
  fi
}
echo "== $stack: disk"
emit "{\"step\":\"disk_after_drain\",\"stack\":\"$stack\",\"volumes\":$(disk_json),\"subdirs\":$(subdirs_json),\"storage\":$(storage_json),\"count\":$(count || echo null)}"
echo "== $stack: wait ${LATE:-900} s, then disk again"
t1=$(now)
sample_for "$work/late.csv" "${LATE:-900}"
if [ "$stack" = qulight ]; then
  # Qulight seals a past day 10 minutes after its last write (seal_idle default). Wait
  # until /v1/storage shows no unsealed past day (at most 30 more minutes).
  today=$(date -u +%Y%m%d)
  for _ in $(seq 180); do
    st=$(storage_json)
    unsealed=$(echo "$st" | python -c "import sys,json; d=json.load(sys.stdin); print(sum(1 for p in d['projects'] for x in p['days'] if x['date'] < '$today' and not x.get('sealed')))" 2>/dev/null || echo 1)
    [ "$unsealed" = 0 ] && break
    sleep 10
  done
fi
late_wait=$(python -c "print(round($(now) - $t1))")
emit "{\"step\":\"late\",\"stack\":\"$stack\",\"waited_secs\":$late_wait,\"memory\":$(summ "$work/late.csv")}"
disk=$(disk_json)
disk_alloc=$(disk_json allocated)
emit "{\"step\":\"disk_detail\",\"stack\":\"$stack\",\"subdirs\":$(subdirs_json),\"storage\":$(storage_json)}"
extra=null
if [ "$stack" = langfuse ]; then
  extra=$(docker exec plcmp-langfuse-clickhouse-1 clickhouse-client --user clickhouse \
    --password clickhouse -q "SELECT table, sum(rows) AS rows, sum(bytes_on_disk) AS bytes, sum(data_uncompressed_bytes) AS raw FROM system.parts WHERE active AND database = 'default' GROUP BY table HAVING rows > 0 ORDER BY bytes DESC FORMAT JSONCompact" | python -c "import sys,json; print(json.dumps(json.load(sys.stdin)['data']))")
fi
tempo_metrics=null
if [ "$stack" = tempo ] || [ "$stack" = tempo-full ]; then
  # Attributes cut to the size limit and spans refused (trace too large and so on).
  tempo_metrics=$(docker exec plcmp-helper wget -q -T 5 -O - "http://127.0.0.1:3200/metrics" 2>/dev/null |
    grep -E '^tempo_(distributor_attributes_truncated_total|discarded_spans_total|distributor_spans_received_total)' |
    python -c "import sys,json; print(json.dumps([l.strip() for l in sys.stdin]))")
fi
emit "{\"step\":\"disk\",\"count\":$(count || echo null),\"stack\":\"$stack\",\"volumes\":$disk,\"volumes_allocated\":$disk_alloc,\"clickhouse_tables\":$extra,\"tempo_metrics\":$tempo_metrics}"
rm -rf "$work"
echo "== $stack: done, $out"
