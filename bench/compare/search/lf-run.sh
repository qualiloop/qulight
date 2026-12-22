#!/usr/bin/env bash
# Only use on a fresh deployment. All secrets stay on this host in the fixture directory.
set -eu
mkdir -p raw
cmp expected.txt results/queries.txt
sha256sum --check results/corpus.sha256
test ! -e raw/langfuse.jsonl
test ! -e raw/stack.jsonl
test ! -e measurement.finished
if [ ! -f lf-seed.env ]; then bash lf.sh setup; fi
bash lf.sh seed
bash lf.sh bulk
bash lf.sh verify
source ./langfuse.sh noop
address
for attempt in {1..60};do
 merges=$(ch -q "SELECT count() FROM system.merges WHERE database='default'")
 if [ "$merges" = 0 ]; then break; fi
 sleep 5
done
test "$merges" = 0
sleep 15
bash lf.sh stats
dc ps --format '{{.Name}}' >stack-names
mapfile -t stack <stack-names
test "${#stack[@]}" -eq 7
for n in "${stack[@]}"; do
 docker inspect --format '{{.Name}} {{.Config.Image}} {{.Image}}' "$n"
done >raw/langfuse-images.txt
for v in $(docker volume ls -q --filter label=com.docker.compose.project=qlc-lf); do
 size=$(sudo -n du -sk "$(docker volume inspect "$v" -f '{{.Mountpoint}}')"|cut -f1)
 echo "$v $size"
done >raw/langfuse-volumes.txt
test ! -e measurement.finished
sudo -n "$PWD/venv/bin/python" stack_memory.py "${stack[@]}" &
sampler=$!
trap 'touch measurement.finished; wait "$sampler"' EXIT
sleep 1
kill -0 "$sampler" 2>/dev/null || sudo -n kill -0 "$sampler"
venv/bin/python lf.py measure
echo DONE
