# syntax=docker/dockerfile:1

# Two ways to the same image:
#   docker build -t teamclaude .                               compile here (several GB of disk and memory)
#   scripts/build-release.sh                                   or build the static binary outside, then
#   docker build --build-arg BINARY=prebuilt -t teamclaude .   only package it
# PREBUILT names that file; .dockerignore lets target/<arch>-unknown-linux-musl/release/teamclaude through.

ARG RUST_VERSION=1
ARG ALPINE_VERSION=3.25
ARG BINARY=build
ARG PREBUILT=target/x86_64-unknown-linux-musl/release/teamclaude

# The image's own target is musl with a static C runtime. build-base is for the C parts (ring, SQLite).
FROM rust:${RUST_VERSION}-alpine AS build
# `--build-arg CARGO_BUILD_JOBS=2` on a machine short of memory; unset, cargo takes every core.
ARG CARGO_BUILD_JOBS
RUN apk add --no-cache build-base
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src/ ./src/
RUN cargo build --release --locked && install -D target/release/teamclaude /out/teamclaude

FROM scratch AS prebuilt
ARG PREBUILT
COPY ${PREBUILT} /out/teamclaude

FROM ${BINARY} AS binary

FROM alpine:${ALPINE_VERSION}

ARG VERSION=dev
ARG VCS_REF=unknown
ARG BUILD_DATE
LABEL org.opencontainers.image.title="teamclaude" \
      org.opencontainers.image.description="Multi-account Claude proxy with automatic quota-based rotation" \
      org.opencontainers.image.source="https://github.com/tapyard/teamclaude-rs" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${VCS_REF}" \
      org.opencontainers.image.created="${BUILD_DATE}"

# The user gives `--user 1000` a home directory.
RUN apk add --no-cache tini su-exec \
    && addgroup -g 1000 teamclaude \
    && adduser -D -u 1000 -G teamclaude teamclaude \
    && mkdir -p /data \
    && chown 1000:1000 /data

ENV TEAMCLAUDE_DISABLE_AUTOUPDATE=1 \
    TEAMCLAUDE_CONFIG=/data/teamclaude.json \
    TEAMCLAUDE_HOST=0.0.0.0

COPY LICENSE /usr/local/share/teamclaude/LICENSE
COPY --from=binary --chmod=755 /out/teamclaude /usr/local/libexec/teamclaude
COPY --chmod=755 docker-entrypoint.sh /usr/local/bin/

# `teamclaude` is the entrypoint script too, so that `docker exec` runs as the server's user (see there).
# `version` fails the build when the binary is not one this image can run.
RUN ln -s docker-entrypoint.sh /usr/local/bin/teamclaude \
    && /usr/local/libexec/teamclaude version

WORKDIR /data

EXPOSE 3456

# The program asks itself: it reads the port and the key from the config, so that the key is on no command line. The file
# is tested first, because `status` would create a missing one before the server does.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD [ -s "${TEAMCLAUDE_CONFIG:-/data/teamclaude.json}" ] && teamclaude status --json >/dev/null 2>&1 || exit 1

ENTRYPOINT ["docker-entrypoint.sh", "teamclaude"]
CMD ["server", "--headless"]
