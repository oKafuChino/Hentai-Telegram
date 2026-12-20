FROM node:20-alpine AS webapp-builder
WORKDIR /build
COPY webapp/package.json webapp/package-lock.json ./webapp/
RUN cd webapp && npm ci
COPY webapp ./webapp
RUN cd webapp && npm run build

FROM rust:1-alpine AS rust-builder
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml Cargo.lock* ./
COPY crates ./crates
COPY agent-rs ./agent-rs
COPY master-rs ./master-rs
COPY src/hentai_telegram/web/install_agent.sh ./src/hentai_telegram/web/install_agent.sh
COPY tests/fixtures/golden ./tests/fixtures/golden
RUN cargo build --release --bin master-rs

FROM alpine:3.20
ARG APP_UID=1000
ARG APP_GID=1000

RUN apk add --no-cache ca-certificates tzdata su-exec

RUN addgroup -g ${APP_GID} -S app \
    && adduser -u ${APP_UID} -G app -S -h /home/app app

WORKDIR /app
COPY --from=rust-builder /build/target/release/master-rs /usr/local/bin/master-rs
COPY --from=webapp-builder /build/src/hentai_telegram/web/static /app/static
COPY docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod +x /usr/local/bin/master-rs /usr/local/bin/docker-entrypoint.sh

ENTRYPOINT ["docker-entrypoint.sh"]
CMD ["run"]
