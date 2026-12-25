# syntax=docker/dockerfile:1

# Two ways to the same image:
#   docker build -t teamrouter .                               compile here (several GB of disk and memory)
#   scripts/build-release.sh                                   or build the static binary outside, then
#   docker build --build-arg BINARY=prebuilt -t teamrouter .   only package it
# PREBUILT names that file; .dockerignore lets target/<arch>-unknown-linux-musl/release/teamrouter through.

ARG RUST_VERSION=1
ARG ALPINE_VERSION=3.25
ARG BINARY=build
ARG PREBUILT=target/x86_64-unknown-linux-musl/release/teamrouter

# The image's own target is musl with a static C runtime. build-base is for the C parts (ring, SQLite).
FROM rust:${RUST_VERSION}-alpine AS build
# `--build-arg CARGO_BUILD_JOBS=2` on a machine short of memory; unset, cargo takes every core.
ARG CARGO_BUILD_JOBS
RUN apk add --no-cache build-base
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src/ ./src/
RUN cargo build --release --locked && install -D target/release/teamrouter /out/teamrouter

FROM scratch AS prebuilt
ARG PREBUILT
COPY ${PREBUILT} /out/teamrouter

FROM ${BINARY} AS binary

FROM alpine:${ALPINE_VERSION}

ARG VERSION=dev
ARG VCS_REF=unknown
ARG BUILD_DATE
LABEL org.opencontainers.image.title="teamrouter" \
      org.opencontainers.image.description="Multi-account Claude proxy with automatic quota-based rotation" \
      org.opencontainers.image.source="https://github.com/tapyard/teamrouter-rs" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${VCS_REF}" \
      org.opencontainers.image.created="${BUILD_DATE}"

# The user gives `--user 1000` a home directory.
RUN apk add --no-cache tini su-exec \
    && addgroup -g 1000 teamrouter \
    && adduser -D -u 1000 -G teamrouter teamrouter \
    && mkdir -p /data \
    && chown 1000:1000 /data

# Under their old names, which yield to the new ones: `docker run -e` may name either. Where the config is, the entrypoint finds out.
ENV TEAMCLAUDE_DISABLE_AUTOUPDATE=1 \
    TEAMCLAUDE_HOST=0.0.0.0

COPY LICENSE /usr/local/share/teamrouter/LICENSE
COPY --from=binary --chmod=755 /out/teamrouter /usr/local/libexec/teamrouter
COPY --chmod=755 docker-entrypoint.sh /usr/local/bin/

# `teamrouter` is the entrypoint script too, so that `docker exec` runs as the server's user (see there), and so is the name up to
# 0.1.0, `teamclaude`. `version` fails the build when the binary is not one this image can run.
RUN ln -s docker-entrypoint.sh /usr/local/bin/teamrouter \
    && ln -s docker-entrypoint.sh /usr/local/bin/teamclaude \
    && /usr/local/libexec/teamrouter version

WORKDIR /data

EXPOSE 3456

# The program asks itself: it reads the port and the key from the config, so that the key is on no command line. The file
# is tested first, because `status` would create a missing one before the server does; the new name before the old, as the
# entrypoint looks for it.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD c=${TEAMROUTER_CONFIG-$TEAMCLAUDE_CONFIG}; [ -n "$c" ] || for c in /data/teamrouter.json /data/teamclaude.json; do [ ! -e "$c" ] || break; done; \
        [ -s "$c" ] && teamrouter status --json >/dev/null 2>&1 || exit 1

ENTRYPOINT ["docker-entrypoint.sh", "teamrouter"]
CMD ["server", "--headless"]
