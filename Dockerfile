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
    RUST_VERSION=1.88.0

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --default-toolchain ${RUST_VERSION} --profile minimal \
    && rustc --version \
    && cargo --version

WORKDIR /src
COPY Cargo.toml ./
COPY crates/control/Cargo.toml crates/control/Cargo.toml
COPY crates/host/Cargo.toml crates/host/Cargo.toml
COPY crates/ui/Cargo.toml crates/ui/Cargo.toml
# Cache deps with stub mains before copying sources.
# petard-ui is a desktop client; sandbox image only builds control+host.
RUN mkdir -p crates/control/src crates/host/src crates/ui/src \
    && printf 'fn main() {}\n' > crates/control/src/main.rs \
    && printf 'fn main() {}\n' > crates/host/src/main.rs \
    && printf 'fn main() {}\n' > crates/ui/src/main.rs \
    && cargo build --release -p petard-control -p petard-host \
    && rm -rf crates/control/src crates/host/src crates/ui/src

COPY crates/control crates/control
COPY crates/host crates/host
COPY crates/ui crates/ui
RUN touch crates/control/src/main.rs crates/host/src/main.rs \
    && cargo build --release -p petard-control -p petard-host \
    && cp target/release/petard-control /usr/local/bin/petard-control \
    && cp target/release/petard-host /usr/local/bin/petard-host

# --- hello target ---
FROM debian:bookworm-slim AS hello-build
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY targets/hello/hello.c .
COPY targets/memfixture/memfixture.c .
RUN gcc -O0 -g -fno-omit-frame-pointer -o hello hello.c \
    && gcc -O0 -g -fno-omit-frame-pointer -no-pie -o memfixture memfixture.c

# --- runtime sandbox ---
# Root stays read-only at compose time; compilers live in the image.
# Build artifacts + cargo/npm/pip caches go under writable /workspace (T0).
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        bash \
        ca-certificates \
        diffutils \
        g++ \
        gcc \
        git \
        libc6-dev \
        make \
        nodejs \
        npm \
        procps \
        python3 \
        rustc \
        cargo \
        unzip \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 1000 --shell /bin/bash petard

COPY --from=build /usr/local/bin/petard-control /usr/local/bin/petard-control
COPY --from=build /usr/local/bin/petard-host /usr/local/bin/petard-host
COPY --from=hello-build /build/hello /usr/local/bin/hello
COPY --from=hello-build /build/memfixture /usr/local/bin/memfixture
COPY targets/hello/hello.c /opt/petard/hello.c
COPY targets/memfixture/memfixture.c /opt/petard/memfixture.c
COPY targets/bugsum/bugsum.c /opt/petard/bugsum.c
COPY scripts/entrypoint.sh /usr/local/bin/petard-entrypoint.sh
RUN chmod +x /usr/local/bin/petard-entrypoint.sh \
    && mkdir -p /workspace /review \
    && chown -R petard:petard /workspace /review

USER petard
WORKDIR /workspace
EXPOSE 7400 7410

ENV RUST_LOG=petard_control=info,petard_host=info
ENV PETARD_SANDBOX=docker
ENV PETARD_HOST_URL=http://127.0.0.1:7420
ENV PETARD_HOST_BIND=127.0.0.1:7420
ENV PETARD_CONTROL=127.0.0.1:7400
ENV CARGO_HOME=/workspace/.cargo
ENV NPM_CONFIG_CACHE=/workspace/.npm
ENV PIP_CACHE_DIR=/workspace/.pip

ENTRYPOINT ["/usr/local/bin/petard-entrypoint.sh"]
