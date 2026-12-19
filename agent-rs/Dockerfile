FROM rust:1.83-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build

COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release --locked 2>/dev/null || cargo build --release

FROM alpine:3.20
RUN apk add --no-cache ca-certificates && adduser -D -u 1000 agent
USER agent
WORKDIR /home/agent

COPY --from=builder /build/target/release/hentai-telegram-agent /usr/local/bin/hentai-telegram-agent

ENV STORAGE_ROOT=/storage \
    DOWNLOAD_CONCURRENCY=2 \
    WORKER_POLL_INTERVAL=3 \
    NODE_HEARTBEAT_INTERVAL=20

VOLUME ["/storage"]
ENTRYPOINT ["/usr/local/bin/hentai-telegram-agent"]
