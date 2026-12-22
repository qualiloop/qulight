#!/bin/sh
# Runs inside rust:<version>-alpine (see run.sh). Copies the read-only source tree at /src,
# builds static musl release binaries of qulight and qulight-corpus with the workspace
# release profile (what ships), and the benchmark driver, into /bench/bin.
set -eu
apk add --no-cache musl-dev >/dev/null
export CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/target
rm -rf /work && mkdir -p /work /bench/bin
cd /src
tar cf - --exclude=target --exclude=./.git --exclude=./bench/footprint/results . | tar xf - -C /work
cd /work
cargo build --release --locked -p qulight -p qulight-corpus 2>&1 | tail -2
cp /target/release/qulight /target/release/qulight-corpus /bench/bin/
cd /work/bench/footprint/driver
cargo build --release --locked 2>&1 | tail -2
cp /target/release/plbench /bench/bin/
ls -l /bench/bin
