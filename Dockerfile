# syntax=docker/dockerfile:1
#
# Qulight Observability container image: one static binary on an empty (scratch) base.
# No shell, no package manager, no libc; it runs as an unprivileged user (65532).
#
# Build from source (any machine with Docker):
#   docker build -t qulight .
#
# Build from prebuilt static binaries (what the release workflow does):
#   docker buildx build --build-arg BINARY=prebuilt --platform linux/amd64,linux/arm64 .
#   with the binaries at dist/linux-amd64/qulight and dist/linux-arm64/qulight.
#
# Run:
#   docker run -p 4318:4318 -p 4317:4317 -v qulight-data:/data qulight
#   docker exec <container> /qulight key create my-app

# Keep RUST_VERSION in step with rust-toolchain.toml. The build image is pinned by digest
# (the multi-platform index), so a re-pushed tag cannot change what is built; when changing
# either version, look up the new digest with
#   docker buildx imagetools inspect rust:<RUST_VERSION>-alpine<ALPINE_VERSION>
ARG RUST_VERSION=1.100.1
ARG ALPINE_VERSION=3.23
ARG RUST_IMAGE_DIGEST=sha256:b9b9d6f45c5f82e9e4fa064028381e9fda9092f38dd880f90d5471355b4711ee
# source: compile in the build stage. prebuilt: copy from dist/linux-<arch>/qulight.
ARG BINARY=source

# ---- Compile a static musl binary --------------------------------------------------------
FROM rust:${RUST_VERSION}-alpine${ALPINE_VERSION}@${RUST_IMAGE_DIGEST} AS roots
FROM roots AS bin-source
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY . .
# RUSTUP_TOOLCHAIN overrides rust-toolchain.toml, so the toolchain in the image is used as is
# and nothing is downloaded. The musl target links statically by default.
ARG RUST_VERSION
ENV RUSTUP_TOOLCHAIN=${RUST_VERSION} CARGO_INCREMENTAL=0
# Only the qulight package: the development demo (crates/qulight-demo) is never built here.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p qulight \
    && install -D -m 0755 target/release/qulight /out/qulight

# ---- Or take a binary built elsewhere (release workflow) -----------------------------------
# Nothing runs here, so no base image is pulled.
FROM scratch AS bin-prebuilt
ARG TARGETARCH
COPY --chmod=0755 dist/linux-${TARGETARCH}/qulight /out/qulight

FROM bin-${BINARY} AS bin

# ---- Final image ---------------------------------------------------------------------------
FROM scratch
ARG VERSION=dev
LABEL org.opencontainers.image.title="Qulight Observability" \
      org.opencontainers.image.description="Lightweight LLM and AI agent tracing in one binary" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.source="https://github.com/qualiloop/qulight" \
      org.opencontainers.image.version="${VERSION}"
COPY --from=bin /out/qulight /qulight
# HTTPS trust roots for opt-in release checks and remote storage.
COPY --from=roots /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
USER 65532:65532
# Created owned by the USER above (BuildKit), so the volume starts writable by qulight.
WORKDIR /data
# Listen on all interfaces inside the container. Because that is not loopback, every request
# needs an API key (auth=auto); create one with `docker exec <container> /qulight key create`.
ENV QULIGHT_CONTAINER=1 \
    QULIGHT_DATA_DIR=/data \
    QULIGHT_HTTP_LISTEN=0.0.0.0:4318 \
    QULIGHT_GRPC_LISTEN=0.0.0.0:4317
EXPOSE 4318 4317
VOLUME ["/data"]
# `qulight health` asks the server for /health; the image has no shell or curl.
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 CMD ["/qulight", "health"]
STOPSIGNAL SIGTERM
ENTRYPOINT ["/qulight"]
CMD ["serve"]
