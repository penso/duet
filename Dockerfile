# syntax=docker/dockerfile:1
#
# The tma relay as a small static image: one binary, no shell, non-root.
#
#   docker build -t tma-relay --build-arg TMA_GIT_COMMIT=$(git rev-parse --short=12 HEAD) .
#   docker run --rm -p 7878:7878 -e TMA_PUBLIC_URL=https://tma.example.com tma-relay
#
# See docs/deploy.md for TLS, limits, and the audit log.

FROM rust:1.99.0-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
# `tma --version` names this commit; .git is not copied in.
ARG TMA_GIT_COMMIT=unknown
ENV TMA_GIT_COMMIT=$TMA_GIT_COMMIT
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    CARGO_PROFILE_RELEASE_STRIP=true cargo build --release --locked -p tma \
    && cp target/release/tma /tma

FROM scratch
COPY --from=build /tma /tma
# No TLS here: put a proxy that terminates it in front (docs/deploy.md).
ENV TMA_LISTEN=0.0.0.0:7878 \
    RUST_LOG=tma_relay=info
EXPOSE 7878
USER 65532:65532
ENTRYPOINT ["/tma", "relay"]
