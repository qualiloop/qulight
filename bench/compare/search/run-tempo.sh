#!/usr/bin/env bash
# One server, all ports bound to loopback, no auxiliary Grafana or Prometheus services.
set -euo pipefail
mkdir -p raw
cmp expected.txt results/queries.txt
sha256sum --check results/corpus.sha256
export BASE=http://127.0.0.1:28602
if [ "${1-}" != check ]; then
  if docker volume inspect qlc-tempo-data >/dev/null 2>&1;then echo "Use a fresh volume" >&2;exit 1;fi
  test ! -f raw/tempo.jsonl
  docker run -d --name qlc-tempo -e GOMEMLIMIT=5GiB --memory=6400m \
    -p 127.0.0.1:28602:3200 -p 127.0.0.1:28603:4318 \
    -v "$PWD/tempo.yaml:/etc/tempo.yaml:ro" -v qlc-tempo-data:/var/tempo \
    "$(cat results/tempo.digest)" -config.file=/etc/tempo.yaml
  for i in {1..120};do
    if curl -sf "$BASE/ready";then break;fi
    if [ "$(docker inspect qlc-tempo -f '{{.State.Status}}')" != running ];then
      docker logs qlc-tempo 2>&1|tail -8
      exit 1
    fi
    sleep 1
  done
  curl -fsS "$BASE/ready"
  venv/bin/python tempo_send.py 10000000 20000
fi
mount=$(docker volume inspect -f '{{.Mountpoint}}' qlc-tempo-data)
sudo -n "$PWD/venv/bin/python" tempo_ready.py "$mount" 10000000
cp tempo-proof.json raw/
for n in {1..100};do
  if [ -z "$(sudo -n find "$mount/live" -name data.parquet -print -quit)" ];then break;fi
  sleep 5
done
if [ -n "$(sudo -n find "$mount/live" -name data.parquet -print -quit)" ];then
  echo "Include temporary live copies in the allocated total" >&2
fi
for dir in "$mount" "$mount/blocks" "$mount/live"; do
  sudo -n du -sk "$dir" |awk '{print $1}'
done > raw/tempo.disk
docker inspect qlc-tempo -f '{{.Image}}' > raw/tempo.image
export PIDS
PIDS=$(docker inspect qlc-tempo -f '{{.State.Pid}}')
grep -E 'VmHWM|VmRSS' "/proc/$PIDS/status" >raw/tempo-before.txt
sudo -n --preserve-env=BASE,PIDS "$PWD/venv/bin/python" measure.py tempo
echo DONE
