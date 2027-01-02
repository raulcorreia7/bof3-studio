# syntax=docker/dockerfile:1
# Multi-stage single-origin Studio server bundling the public previews UI and
# public WebAssembly engine shell. Zero retail disc images or private media are bundled.

ARG PREVIEWS_IMAGE=ghcr.io/raulcorreia7/bof3-previews:latest
ARG ENHANCED_WASM_IMAGE=ghcr.io/raulcorreia7/bof3-enhanced-web:latest
# Optional second WebAssembly engine (e.g. ghcr.io/raulcorreia7/openbof3-web@sha256:...).
# Defaults to scratch so builds succeed cleanly when openbof3-web is absent.
ARG OPENBOF3_WASM_IMAGE=scratch

FROM ${PREVIEWS_IMAGE} AS previews
FROM ${ENHANCED_WASM_IMAGE} AS enhanced-wasm
FROM ${OPENBOF3_WASM_IMAGE} AS openbof3-wasm

FROM rust:1-slim-bookworm@sha256:caa025454039d15b7ee1b7b546feda744fd691614fb9a9299c92b33459e0d7de AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates cmake git pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY server/bof3-studio-server server/bof3-studio-server

# Optional cargo features (empty by default for the slim public-safe image; pass editor-ffi for native authoring).
ARG CARGO_FEATURES=""

RUN if [ -n "$CARGO_FEATURES" ]; then \
        cargo build --release -p bof3-studio-server --locked --features "$CARGO_FEATURES"; \
    else \
        cargo build --release -p bof3-studio-server --locked; \
    fi \
    && strip target/release/bof3-studio-server

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS runtime

LABEL org.opencontainers.image.title="bof3-studio-server" \
      org.opencontainers.image.description="Single-origin BOF3 Studio server bundling the previews workbench and WebAssembly engine shell" \
      org.opencontainers.image.source="https://github.com/raulcorreia7/bof3-studio" \
      org.opencontainers.image.licenses="LicenseRef-MITNC-1.0"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/bof3-studio-server /usr/local/bin/bof3-studio-server
COPY --from=previews /public /opt/bof3-studio/previews
COPY --from=enhanced-wasm /public /opt/bof3-studio/engines/bof3-enhanced
RUN --mount=type=bind,from=openbof3-wasm,source=/,target=/mnt/openbof3 \
    set -eu; \
    if [ -f /mnt/openbof3/public/index.html ]; then \
        mkdir -p /opt/bof3-studio/engines/openbof3; \
        cp -a /mnt/openbof3/public/. /opt/bof3-studio/engines/openbof3/; \
    elif [ -f /mnt/openbof3/index.html ]; then \
        mkdir -p /opt/bof3-studio/engines/openbof3; \
        cp -a /mnt/openbof3/. /opt/bof3-studio/engines/openbof3/; \
    fi

ENV BOF3_BIND="0.0.0.0:8765" \
    BOF3_PREVIEWS_DIR="/opt/bof3-studio/previews" \
    BOF3_ENGINES_DIR="/opt/bof3-studio/engines" \
    BOF3_WORKSPACE_DIR="/tmp/bof3-studio-workspace" \
    BOF3_DEFAULT_ENGINE="bof3-enhanced"

USER 10001:10001
EXPOSE 8765 8083

HEALTHCHECK --interval=15s --timeout=3s --start-period=5s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:8765/api/v1/health"]

ENTRYPOINT ["/usr/local/bin/bof3-studio-server"]
