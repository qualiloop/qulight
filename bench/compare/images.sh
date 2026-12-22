#!/usr/bin/env bash
# Sizes of the images each measured stack runs, as Docker reports them after the pull.
# What `.Size` means depends on the Docker host: on Docker Desktop 29 with the containerd
# image store (the laptop runs) it was the compressed content size, what a pull downloads;
# on Docker Engine 29.10 on Linux (the EC2 runs) it was the unpacked size. `docker image
# ls` shows the unpacked size next to it. With the containerd image store the id is the
# digest the image was pulled by.
# usage: bench/compare/images.sh [results dir]   (default bench/compare/results)
# Writes <results dir>/images.json.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=${1:-$here/results}/images.json
declare -A stacks=(
  [qulight]="plcmp-qulight:bench"
  [langfuse]="docker.langfuse.com/langfuse/langfuse:4 docker.langfuse.com/langfuse/langfuse-worker:4 docker.langfuse.com/langfuse/ai-gateway:4 clickhouse/clickhouse-server:26.3.62.3 cgr.dev/chainguard/minio:latest redis:7 postgres:17"
  [phoenix]="arizephoenix/phoenix:latest"
  [jaeger]="cr.jaegertracing.io/jaegertracing/jaeger:2.23.0"
  [tempo]="grafana/tempo:3.0.0 prom/prometheus:latest grafana/grafana:13.3.2"
  [phoenix-pg]="arizephoenix/phoenix:latest postgres:16"
)
{
  echo "{"
  first=1
  for s in qulight langfuse phoenix jaeger tempo phoenix-pg; do
    [ $first = 1 ] || echo ","
    first=0
    echo "\"$s\": ["
    sep=
    for i in ${stacks[$s]}; do
      size=$(docker image inspect -f '{{.Size}}' "$i")
      unpacked=$(docker image ls "$i" --format '{{.Size}}' | head -n 1)
      id=$(docker image inspect -f '{{.Id}}' "$i")
      printf '%s{"image":"%s","content_bytes":%s,"unpacked":"%s","id":"%s"}\n' "$sep" "$i" "$size" "$unpacked" "$id"
      sep=,
    done
    echo "]"
  done
  echo "}"
} > "$out"
cat "$out"
