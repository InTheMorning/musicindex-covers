FROM rust:1.93.1-alpine AS builder

RUN apk add --no-cache build-base ca-certificates cmake git perl
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN cargo build --release --locked

FROM alpine:3.24@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6

LABEL org.opencontainers.image.source="https://github.com/InTheMorning/musicindex-covers" \
      org.opencontainers.image.licenses="AGPL-3.0-only"

# Set the owner of /state for the initial volume.
RUN apk add --no-cache ca-certificates \
    && install -d -o 10001 -g 10001 /state
COPY --from=builder /build/target/release/musicindex-covers /usr/local/bin/musicindex-covers
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/musicindex-covers"]
