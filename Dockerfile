# syntax=docker/dockerfile:1
# ScT server image for linux/arm64 (farlab) or linux/amd64.
#
#   docker build --platform linux/arm64 -t sct .
#
# Every build stage runs on the build host's architecture: the web assets are
# architecture-independent and the server is cross-compiled to a static musl
# binary with cargo-zigbuild, so no stage runs under emulation. The runtime stage
# only copies files, so it needs no RUN on the target architecture either.

FROM --platform=$BUILDPLATFORM node:24.24-alpine AS web
WORKDIR /src/web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web/ ./
RUN npm run build

FROM --platform=$BUILDPLATFORM rust:1.100-alpine AS server
ARG TARGETARCH
ARG CARGO_BUILD_JOBS=4
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
RUN apk add --no-cache musl-dev zig
RUN cargo install --locked cargo-zigbuild --version 0.24.0
WORKDIR /src
COPY . .
RUN case "$TARGETARCH" in \
        arm64) target=aarch64-unknown-linux-musl ;; \
        amd64) target=x86_64-unknown-linux-musl ;; \
        *) echo "unsupported TARGETARCH $TARGETARCH" >&2; exit 1 ;; \
    esac && \
    rustup target add "$target" && \
    cargo zigbuild --locked --release -p sct-server --target "$target" && \
    install -D -m 0755 "target/$target/release/sct-server" /out/sct-server

FROM alpine:3.25
COPY --from=server /out/sct-server /usr/local/bin/sct-server
COPY --from=web /src/web/dist /app/web
# Numeric IDs: no passwd entry is needed, and the runtime stage stays RUN-free.
USER 10001:10001
WORKDIR /app
ENV SCT_WEB_DIR=/app/web \
    SCT_BIND=0.0.0.0:8080 \
    SCT_CONFIG=/etc/sct/config.toml \
    RUST_LOG=info
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
    CMD wget -q -O /dev/null http://127.0.0.1:8080/health/ready || exit 1
ENTRYPOINT ["sct-server"]
