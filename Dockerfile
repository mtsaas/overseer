# syntax=docker/dockerfile:1

FROM rust:1.94-slim-bookworm AS builder
WORKDIR /build

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY src ./src
COPY overseer.example.toml ./

RUN cargo build --release --locked

FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 overseer \
    && useradd --uid 10001 --gid 10001 --create-home --shell /usr/sbin/nologin overseer \
    && mkdir -p /data /etc/overseer \
    && chown -R overseer:overseer /data /etc/overseer

COPY --from=builder /build/target/release/overseer /usr/local/bin/overseer

USER 10001:10001
WORKDIR /data
EXPOSE 8080

ENV OVERSEER_BIND="0.0.0.0:8080" \
    OVERSEER_STORAGE_ENDPOINT="surrealkv:///data/overseer-db" \
    RUST_LOG="overseer=info,warn"

ENTRYPOINT ["/usr/local/bin/overseer"]
CMD ["serve"]
