# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0

# --- build stage (debian + rustup; avoids huge rust:* image pulls) ---
FROM debian:bookworm-slim AS build

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        curl \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

# Pin toolchain so clap/tokio pins stay compatible.
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH \
    RUST_VERSION=1.83.0

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --default-toolchain ${RUST_VERSION} --profile minimal \
    && rustc --version \
    && cargo --version

WORKDIR /src
COPY Cargo.toml ./
COPY crates/control/Cargo.toml crates/control/Cargo.toml
# Cache deps with a stub main before copying sources.
RUN mkdir -p crates/control/src \
    && printf 'fn main() {}\n' > crates/control/src/main.rs \
    && cargo build --release -p petard-control \
    && rm -rf crates/control/src

COPY crates/control crates/control
RUN touch crates/control/src/main.rs \
    && cargo build --release -p petard-control \
    && cp target/release/petard-control /usr/local/bin/petard-control

# --- hello target ---
FROM debian:bookworm-slim AS hello-build
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY targets/hello/hello.c .
RUN gcc -O0 -g -fno-omit-frame-pointer -o hello hello.c

# --- runtime sandbox ---
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        diffutils \
        procps \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 1000 --shell /bin/bash petard

COPY --from=build /usr/local/bin/petard-control /usr/local/bin/petard-control
COPY --from=hello-build /build/hello /usr/local/bin/hello
COPY targets/hello/hello.c /opt/petard/hello.c

RUN mkdir -p /workspace /review \
    && chown -R petard:petard /workspace /review

USER petard
WORKDIR /workspace
EXPOSE 7400 7410

ENV RUST_LOG=petard_control=info

ENV PETARD_SANDBOX=docker

ENTRYPOINT ["/usr/local/bin/petard-control"]
CMD ["--transport", "tcp", "--bind", "0.0.0.0:7400", "--surface-bind", "0.0.0.0:7410", "--workspace", "/workspace", "--review", "/review", "--sandbox-backend", "docker"]
