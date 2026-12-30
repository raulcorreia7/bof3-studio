FROM rust:1-slim-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY gui/bof3-studio/Cargo.toml gui/bof3-studio/Cargo.toml
RUN mkdir -p gui/bof3-studio/src && printf 'fn main() {}\n' > gui/bof3-studio/src/main.rs

COPY server/bof3-studio-server server/bof3-studio-server

RUN cargo build --release -p bof3-studio-server --locked \
    && strip target/release/bof3-studio-server

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/bof3-studio-server /usr/local/bin/bof3-studio-server

USER 10001:10001
EXPOSE 8765

HEALTHCHECK --interval=15s --timeout=3s --start-period=5s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:8765/api/v1/health"]

ENTRYPOINT ["/usr/local/bin/bof3-studio-server"]
