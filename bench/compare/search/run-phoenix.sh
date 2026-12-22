#!/usr/bin/env bash
# Use a new disposable volume. Clean it up after collecting and checking the evidence.
set -euo pipefail
umask 077
mkdir -p raw
cmp expected.txt results/queries.txt
sha256sum --check results/corpus.sha256
test ! -e raw/phoenix.jsonl
test ! -e phx.env
image=arizephoenix/phoenix@sha256:1da28a01ffc354d504210ba015c8feed2830691ba3b7d7142c55fd803e13aa21
if docker volume inspect qlc-phx-data >/dev/null 2>&1; then echo "Use a fresh volume" >&2; exit 1; fi
printf 'PHOENIX_ADMIN_SECRET=%s\nPHOENIX_SECRET=%s\n' "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" >phx.env
BASE=http://127.0.0.1:28601
ready() {
  for i in {1..90};do
    if curl -sf "$BASE/healthz" >/dev/null;then return 0; fi
    sleep 1
  done
  return 1
}
docker run -d --name qlc-phx --env-file phx.env -e PHOENIX_WORKING_DIR=/mnt/data \
  -e PHOENIX_TELEMETRY_ENABLED=false -v qlc-phx-data:/mnt/data -p 127.0.0.1:28601:6006 "$image"
ready
docker run --rm --network container:qlc-phx --env-file phx.env -v "$PWD/corpus.tsv:/seed/corpus.tsv:ro" -v "$PWD/phoenix_seed.py:/seed/phoenix_seed.py:ro" \
  --entrypoint python3.13 "$image" /seed/phoenix_seed.py
sleep 3
docker stop qlc-phx
docker run --rm --network none -v qlc-phx-data:/mnt/data -v "$PWD/corpus.tsv:/seed/corpus.tsv:ro" -v "$PWD/phoenix_fixture.py:/seed/phoenix_fixture.py:ro" \
  --entrypoint python3.13 "$image" /seed/phoenix_fixture.py
docker start qlc-phx
ready
sleep 10
mount=$(docker volume inspect -f '{{.Mountpoint}}' qlc-phx-data)
sudo -n du -sk "$mount" |cut -f1 >raw/phoenix.disk
source phx.env
export AUTH="Bearer $PHOENIX_ADMIN_SECRET" BASE
export PIDS
PIDS=$(docker inspect --format '{{.State.Pid}}' qlc-phx)
sudo -n --preserve-env=AUTH,BASE,PIDS "$PWD/venv/bin/python" measure.py phoenix
