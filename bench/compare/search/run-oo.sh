#!/usr/bin/env bash
# Run alone under the benchmark lock. Remove qlc-oo and qlc-oo-data after copying raw/.
set -euo pipefail
set +x
umask 077
mkdir -p raw
cmp expected.txt results/queries.txt
sha256sum --check results/corpus.sha256
export OO_PORT=28607
export BASE=http://127.0.0.1:$OO_PORT
export COUNT=10000000
py="$PWD/venv/bin/python"
test "$(wc -l <expected.txt)" -eq 30
test "$(wc -l <corpus.tsv)" -eq "$COUNT"
test ! -e raw/openobserve.jsonl
if docker volume inspect qlc-oo-data >/dev/null 2>&1; then echo "Use a fresh volume" >&2; exit 1; fi
image=public.ecr.aws/zinclabs/openobserve:v1.2.0@sha256:896361d533cac56ef346d940b1ddd6664e04d5f9606bd80b4a2e28069a33020e
export ZO_ROOT_USER_EMAIL=local-study@example.invalid
ZO_ROOT_USER_PASSWORD=$("$py" -c 'import secrets; print("Qq9!"+secrets.token_hex(23))')
export ZO_ROOT_USER_PASSWORD
AUTH="Basic $(printf '%s:%s' "$ZO_ROOT_USER_EMAIL" "$ZO_ROOT_USER_PASSWORD"|base64 -w0)"
export AUTH
docker run -d --name qlc-oo --memory=6000m --memory-swap=6000m \
  -p 127.0.0.1:$OO_PORT:5080 -v qlc-oo-data:/data \
  -e ZO_DATA_DIR=/data -e ZO_INGEST_ALLOWED_UPTO=1200 \
  -e ZO_TELEMETRY=false -e ZO_USAGE_REPORTING_ENABLED=false \
  -e ZO_MEM_TABLE_MAX_SIZE=512 -e ZO_MAX_FILE_RETENTION_TIME=30 \
  -e ZO_ROOT_USER_EMAIL -e ZO_ROOT_USER_PASSWORD "$image"
unset ZO_ROOT_USER_EMAIL ZO_ROOT_USER_PASSWORD

ready() {
  for i in {1..150}; do
    if curl -sf --max-time 2 "$BASE/healthz" >/dev/null; then return 0; fi
    test "$(docker inspect qlc-oo -f '{{.State.Status}}')" = running
    sleep 1
  done
  echo "OpenObserve not ready" >&2
  exit 1
}

ready
docker inspect qlc-oo -f '{{.Image}}' >raw/openobserve.image
"$py" oo_send.py "$COUNT" "${OO_RATE:-15000}"
# Give the last memtables time to flush, then verify the entire population before restarting.
sleep 60
"$py" oo.py verify
docker stop -t 180 qlc-oo
test "$(docker inspect qlc-oo -f '{{.State.ExitCode}}')" -eq 0
docker start qlc-oo
ready
sleep 15
mount=$(docker volume inspect -f '{{.Mountpoint}}' qlc-oo-data)
sudo -n du -sk "$mount" |awk '{print $1}' >raw/openobserve.disk
PIDS=$(docker inspect qlc-oo -f '{{.State.Pid}}')
export PIDS
grep -E 'VmHWM|VmRSS' "/proc/$PIDS/status" >raw/openobserve-before.txt
sudo -n --preserve-env=BASE,PIDS,AUTH "$py" oo.py time
sudo -n du -sk "$mount" |awk '{print $1}' >raw/openobserve-after.disk
echo DONE
