FROM rust:1-slim-bookworm AS rustup
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ca-certificates git jq procps \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home runner
COPY --from=rustup /usr/local/cargo/bin/ /usr/local/bin/

USER runner
WORKDIR /home/runner
COPY rust-toolchain.toml .
RUN rustup set profile minimal && rustup toolchain install && rm rust-toolchain.toml
