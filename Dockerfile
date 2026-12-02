# syntax=docker/dockerfile:1

FROM node:22-bookworm-slim AS web-builder
WORKDIR /src

RUN corepack enable \
    && corepack prepare pnpm@11.19.0 --activate

COPY package.json pnpm-lock.yaml pnpm-workspace.yaml ./
COPY web/package.json web/package.json
RUN pnpm install --frozen-lockfile

COPY web web
RUN pnpm --dir web build

FROM rust:1.97.1-bookworm AS server-builder
WORKDIR /src

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
COPY migrations migrations
# Link the server with glibc so the Alpine runtime only supplies the shell and tools.
RUN target="$(rustc -vV | sed -n 's/^host: //p')" \
    && RUSTFLAGS="-C target-feature=+crt-static" CARGO_PROFILE_RELEASE_STRIP=symbols \
       cargo build --locked --release --target "$target" -p moth-server \
    && cp "target/$target/release/moth-server" /src/moth-server \
    && ! readelf -l /src/moth-server | grep -q INTERP

FROM alpine:3.23 AS runtime

RUN apk add --no-cache ca-certificates curl \
    && addgroup -S -g 10001 moth \
    && adduser -S -D -H -u 10001 -G moth -h /nonexistent moth \
    && mkdir -p /app/web /data /books \
    && chown -R moth:moth /app /data /books

COPY --from=server-builder --chown=moth:moth /src/moth-server /app/moth-server
COPY --from=web-builder --chown=moth:moth /src/web/dist /app/web

ENV MOTH_BIND_ADDR=0.0.0.0:8080 \
    MALLOC_ARENA_MAX=2 \
    MOTH_DATA_DIR=/data \
    MOTH_BOOKS_DIR=/books \
    MOTH_WEB_DIR=/app/web \
    MOTH_COOKIE_SECURE=false \
    MOTH_SESSION_TTL_DAYS=30 \
    MOTH_LOG=info

WORKDIR /app
USER moth
EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl --fail --silent --show-error http://127.0.0.1:8080/api/v1/health || exit 1

ENTRYPOINT ["/app/moth-server"]
