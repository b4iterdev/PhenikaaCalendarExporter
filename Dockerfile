# syntax=docker/dockerfile:1.7

FROM node:22-alpine AS css-builder

WORKDIR /build
COPY package.json package-lock.json ./
RUN --mount=type=cache,target=/root/.npm \
    npm ci
COPY tailwind.config.js ./
COPY frontend ./frontend
COPY crates ./crates
COPY server/static ./server/static
RUN npm run build

FROM rust:1.88-bookworm AS rust-builder

ARG TARGETARCH
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --mount=type=cache,id=cargo-registry-${TARGETARCH},target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git-${TARGETARCH},target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=cargo-target-${TARGETARCH},target=/build/target,sharing=locked \
    cargo build --release \
    && mkdir -p /build/out \
    && cp /build/target/release/phenikaa-server /build/out/phenikaa-server \
    && cp /build/target/release/phenikaa-cli /build/out/phenikaa-cli

FROM debian:bookworm-slim

ENV PHENIKAA_SERVER_HOST=0.0.0.0 \
    PHENIKAA_SERVER_STATE=/data

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    chromium \
    fonts-liberation \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 1000 phenikaa \
    && mkdir -p /data /usr/local/share/phenikaa/static \
    && chown -R phenikaa:phenikaa /data /usr/local/share/phenikaa

COPY --from=rust-builder /build/out/phenikaa-server /usr/local/bin/phenikaa-calendar-server
COPY --from=rust-builder /build/out/phenikaa-cli /usr/local/bin/phenikaa-calendar
COPY --chown=phenikaa:phenikaa --from=css-builder /build/server/static/styles.css /usr/local/share/phenikaa/static/styles.css
ENV PHENIKAA_STATIC_DIR=/usr/local/share/phenikaa/static
ENV PHENIKAA_CHROMIUM_BIN=/usr/bin/chromium

USER phenikaa

VOLUME /data
EXPOSE 8416

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -f http://127.0.0.1:${PHENIKAA_SERVER_PORT:-8416}/api/v1/health || exit 1

ENTRYPOINT ["phenikaa-calendar-server"]
