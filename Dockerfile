# syntax=docker/dockerfile:1
#
# The duet relay as a small static image: one binary, no shell, non-root.
#
#   docker build -t duet-relay --build-arg DUET_GIT_COMMIT=$(git rev-parse --short=12 HEAD) .
#   docker run --rm -p 7878:7878 -e DUET_PUBLIC_URL=https://duet.example.com duet-relay
#
# See docs/deploy.md for TLS, limits, and the audit log.

FROM rust:1.99.0-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
# `duet --version` names this commit; .git is not copied in.
ARG DUET_GIT_COMMIT=unknown
ENV DUET_GIT_COMMIT=$DUET_GIT_COMMIT
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    CARGO_PROFILE_RELEASE_STRIP=true cargo build --release --locked -p duet \
    && cp target/release/duet /duet

FROM scratch
COPY --from=build /duet /duet
# No TLS here: put a proxy that terminates it in front (docs/deploy.md).
ENV DUET_LISTEN=0.0.0.0:7878 \
    RUST_LOG=duet_relay=info
EXPOSE 7878
USER 65532:65532
ENTRYPOINT ["/duet", "relay"]
