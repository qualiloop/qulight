#!/usr/bin/env bash
# Footprint benchmarks for Qulight Observability: build, measure, report.
#
# Needs Docker and bash (Linux, macOS, or Git Bash on Windows). Nothing is installed on the
# host: the build runs in the pinned Rust image, the measurements in alpine with a 512 MB
# memory limit (no swap). Results land in bench/footprint/results/.
#
# usage: bench/footprint/run.sh [part...]
#   parts: binary cold disk burst lists month1m month10m iso10m faults grpc (default: all but
#   iso10m, faults and grpc, several hours)
#   KEEP=1     keep the Docker volumes (build cache, corpora, data) afterwards
#   CPUS=N     limit the measurement container to N CPUs (default: no limit)
#   TAG=name   name of the results file (default: footprint-<UTC date>)
#   PREFIX=p   prefix of the Docker containers, image and volumes (default: plfp), so two
#              runs on one Docker host do not share volumes
#   ROOT=dir   source tree to build (default: this repository)
#   BUILD=only build the binaries and stop (with KEEP=1, for a later BUILD=skip run)
#   BUILD=skip measure with the binaries an earlier run built (SKIP_BUILD=1 is the same)
#   DISK_CORPORA, DISK_EXTRA, FAULT_PARTS  passed to suite.sh (see there)
#   The other settings of suite.sh (BACKFILL_RATE and so on) are passed on when set.
set -euo pipefail
export MSYS_NO_PATHCONV=1

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "${ROOT:-$here/../..}" && pwd)
P=${PREFIX:-plfp}
# Docker on Windows wants a Windows path for bind mounts.
if pwd -W >/dev/null 2>&1; then
  root_mount=$(cd "$root" && pwd -W)
else
  root_mount=$root
fi
if pwd -W >/dev/null 2>&1; then here_mount=$(cd "$here" && pwd -W); else here_mount=$here; fi
rust_version=$(sed -n 's/^ARG RUST_VERSION=//p' "$root/Dockerfile")
alpine_version=$(sed -n 's/^ARG ALPINE_VERSION=//p' "$root/Dockerfile")
rust_image="rust:${rust_version}-alpine${alpine_version}"
run_image="alpine:${alpine_version}"
tag=${TAG:-footprint-$(date -u +%Y%m%d)}
parts=${*:-binary cold disk burst lists month1m month10m}
cpus=()
[ -n "${CPUS:-}" ] && cpus=(--cpus "$CPUS")

cleanup() {
  docker rm -f $P-run $P-build >/dev/null 2>&1 || true
  docker rmi $P-image:bench >/dev/null 2>&1 || true
  if [ "${KEEP:-0}" != 1 ]; then
    docker volume rm $P-cargo $P-target $P-bench $P-disk >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

for v in $P-cargo $P-target $P-bench $P-disk; do docker volume create "$v" >/dev/null; done

[ "${SKIP_BUILD:-0}" = 1 ] && BUILD=skip
if [ "${BUILD:-}" != skip ]; then
  echo "== build (static musl, release profile) in $rust_image"
  docker run --rm --name $P-build -e RUSTUP_TOOLCHAIN="$rust_version" \
    -v "$root_mount:/src:ro" -v $P-cargo:/usr/local/cargo/registry -v $P-target:/target \
    -v $P-bench:/bench "$rust_image" sh /src/bench/footprint/build.sh
fi
[ "${BUILD:-}" = only ] && exit 0

docker run --rm -v $P-bench:/bench "$run_image" sh -c 'mkdir -p /bench/results && rm -f /bench/results/raw.jsonl'

if [[ " $parts " == *" binary "* ]]; then
  echo "== container image from the built binary (Dockerfile, BINARY=prebuilt)"
  ctx=$(mktemp -d)
  mkdir -p "$ctx/dist/linux-amd64"
  docker run --rm -v $P-bench:/bench "$run_image" cat /bench/bin/qulight > "$ctx/dist/linux-amd64/qulight"
  cp "$root/Dockerfile" "$ctx/Dockerfile"
  ctx_mount=$ctx
  if pwd -W >/dev/null 2>&1; then ctx_mount=$(cd "$ctx" && pwd -W); fi
  docker build -q --build-arg BINARY=prebuilt -t $P-image:bench "$ctx_mount" >/dev/null
  # .Size is what CI gates on; with the containerd image store it is the compressed
  # content size. The unpacked size (DISK USAGE) is recorded next to it.
  size=$(docker image inspect -f '{{.Size}}' $P-image:bench)
  unpacked=$(docker image ls $P-image:bench --format '{{.Size}}' | head -n 1)
  gz=$(docker save $P-image:bench | gzip -c | wc -c | tr -d ' ')
  rm -rf "$ctx"
  docker rmi $P-image:bench >/dev/null
  line="{\"step\":\"image\",\"size_bytes\":$size,\"saved_gzip_bytes\":$gz,\"image_ls_size\":\"$unpacked\",\"base\":\"scratch\"}"
  docker run --rm -v $P-bench:/bench "$run_image" sh -c "echo '$line' >> /bench/results/raw.jsonl"
fi

# Suite settings set here are passed on (see suite.sh).
envs=()
for v in BURST_SECS TMPFS_BURST MAX_BURST_DISK MAX_BURST_TMPFS LIVE_FACTOR BACKFILL_RATE \
  SEAL_TIMEOUT ISO_QUERY_SECS ISO_REUSE MONTH_TEMPLATE MONTH_LISTS MONTH_LISTS_RUNS CRASH_AFTER GRPC_PROTOS FAULT_SPANS; do
  if [ -n "${!v:-}" ]; then envs+=(-e "$v=${!v}"); fi
done
echo "== measure: $parts (512 MB memory limit, no swap${CPUS:+, $CPUS CPUs})"
docker run --rm --name $P-run --memory 512m --memory-swap 512m "${cpus[@]}" "${envs[@]}" \
  -e DISK_CORPORA="${DISK_CORPORA:-c5k c50k}" \
  -e DISK_EXTRA="${DISK_EXTRA:-}" -e FAULT_PARTS="${FAULT_PARTS:-base limit full kill}" \
  --tmpfs /tmpfs:rw,size=320m \
  -v $P-bench:/bench -v $P-disk:/disk -v "$here_mount:/scripts:ro" \
  "$run_image" sh /scripts/suite.sh $parts

echo "== results"
mkdir -p "$here/results"
docker run --rm --memory 512m --memory-swap 512m "${cpus[@]}" -v $P-bench:/bench "$run_image" \
  /bench/bin/plbench merge --in /bench/results/raw.jsonl --note "parts: $parts" > "$here/results/$tag.json"
echo "wrote bench/footprint/results/$tag.json"
