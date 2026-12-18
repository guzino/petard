# Copyright 2026 Guzino (https://github.com/guzino)
# SPDX-License-Identifier: Apache-2.0

# --- Rust toolchain stage (debian + rustup; avoids huge rust:* image pulls) ---
FROM debian:bookworm-slim AS rust-toolchain

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        curl \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

# Pin Rust toolchain for both build and sandbox runtime (rustfmt + clippy included).
ARG RUST_VERSION=1.91.1
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --default-toolchain ${RUST_VERSION} --profile minimal --component rustfmt,clippy \
    && chmod -R a+rX /usr/local/rustup /usr/local/cargo/bin \
    && rustc --version \
    && cargo --version \
    && cargo fmt --version \
    && cargo clippy --version

# --- build stage (release petard-control + petard-host) ---
FROM rust-toolchain AS build
WORKDIR /src
COPY Cargo.toml ./
COPY crates/common/Cargo.toml crates/common/Cargo.toml
COPY crates/control/Cargo.toml crates/control/Cargo.toml
COPY crates/host/Cargo.toml crates/host/Cargo.toml
COPY crates/ui/Cargo.toml crates/ui/Cargo.toml
# Cache deps with stub mains before copying sources.
# petard-ui is a desktop client; sandbox image only builds control+host.
RUN mkdir -p crates/common/src crates/control/src crates/host/src crates/ui/src \
    && : > crates/common/src/lib.rs \
    && printf 'fn main() {}\n' > crates/control/src/main.rs \
    && printf 'fn main() {}\n' > crates/host/src/main.rs \
    && printf 'fn main() {}\n' > crates/ui/src/main.rs \
    && cargo build --release -p petard-control -p petard-host \
    && rm -rf crates/common/src crates/control/src crates/host/src crates/ui/src

COPY crates/common crates/common
COPY crates/control crates/control
COPY crates/host crates/host
COPY crates/ui crates/ui
# The container's seccomp profile; petard-control embeds its own copy of it
# (`crates/control/seccomp/ptrace.json`, `sandbox_profile.rs`, #847).
COPY seccomp seccomp
RUN touch crates/common/src/lib.rs crates/control/src/main.rs crates/host/src/main.rs \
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

# --- Go toolchain (go-stable profile) ---
# Official tarball, pinned version and sha256 from https://go.dev/dl/. PETARD_GO=0 leaves
# /usr/local/go empty (296 MB smaller uncompressed, 71 MB compressed) and the go-stable
# profile reports not installed.
FROM debian:bookworm-slim AS go-toolchain
ARG PETARD_GO=1
ARG GO_VERSION=1.27.4
ARG GO_SHA256=7226736c2339719cda28fbf3a54d71aa63bcefe376e98cef00034268dab24840
RUN mkdir -p /usr/local/go \
    && if [ "${PETARD_GO}" = "1" ]; then \
        apt-get update \
        && apt-get install -y --no-install-recommends ca-certificates curl \
        && rm -rf /var/lib/apt/lists/* \
        && curl --proto '=https' --tlsv1.2 -fsSL -o /tmp/go.tar.gz \
            "https://go.dev/dl/go${GO_VERSION}.linux-amd64.tar.gz" \
        && echo "${GO_SHA256}  /tmp/go.tar.gz" | sha256sum -c - \
        && tar -C /usr/local -xzf /tmp/go.tar.gz \
        && rm /tmp/go.tar.gz \
        && /usr/local/go/bin/go version; \
    fi

# --- runtime sandbox base (everything but the Petard binaries) ---
# Root stays read-only at compose time; compilers live in the image.
# Build artifacts, the cargo, npm and pip caches and build temp files go under writable /workspace.
FROM debian:bookworm-slim AS runtime-base

ARG PETARD_RUST_NATIVE_DEPS=1

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        bash \
        ca-certificates \
        diffutils \
        g++ \
        gcc \
        git \
        libc6-dev \
        libc6-dbg \
        make \
        nodejs \
        npm \
        procps \
        python3 \
        unzip \
    && if [ "${PETARD_RUST_NATIVE_DEPS}" = "1" ]; then \
        apt-get install -y --no-install-recommends \
            cmake \
            libdbus-1-dev \
            perl \
            pkg-config \
            protobuf-compiler; \
    fi \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 1000 --shell /bin/bash petard

COPY --from=rust-toolchain /usr/local/rustup /usr/local/rustup
COPY --from=rust-toolchain /usr/local/cargo/bin /usr/local/cargo/bin
COPY --from=go-toolchain /usr/local/go /usr/local/go
COPY --from=hello-build /build/hello /usr/local/bin/hello
COPY --from=hello-build /build/memfixture /usr/local/bin/memfixture
COPY targets/hello/hello.c /opt/petard/hello.c
COPY targets/memfixture/memfixture.c /opt/petard/memfixture.c
COPY targets/bugsum/bugsum.c /opt/petard/bugsum.c
COPY scripts/entrypoint.sh /usr/local/bin/petard-entrypoint.sh
RUN chmod +x /usr/local/bin/petard-entrypoint.sh \
    && chmod -R a+rX /usr/local/rustup /usr/local/cargo/bin /usr/local/go \
    && mkdir -p /workspace/.cargo /workspace/.petard/tmp /review \
    && chown -R petard:petard /workspace /review

USER petard
WORKDIR /workspace
EXPOSE 7400 7410

ENV RUST_LOG=petard_control=info,petard_host=info
ENV PETARD_SANDBOX=docker
ENV PETARD_HOST_URL=http://127.0.0.1:7420
ENV PETARD_HOST_BIND=127.0.0.1:7420
ENV PETARD_CONTROL=127.0.0.1:7400
ENV RUSTUP_HOME=/usr/local/rustup
ENV CARGO_HOME=/workspace/.cargo
ENV TMPDIR=/workspace/.petard/tmp
ENV PATH=/usr/local/cargo/bin:/usr/local/go/bin:$PATH
ENV GOCACHE=/workspace/.gocache
ENV GOPATH=/workspace/.go
ENV GOTOOLCHAIN=local
ENV NPM_CONFIG_CACHE=/workspace/.npm
ENV PIP_CACHE_DIR=/workspace/.pip
ENV PETARD_BUILD_TIMEOUT_SECS=600
ENV PETARD_TEST_TIMEOUT_SECS=900

ENTRYPOINT ["/bin/bash", "-c", "mkdir -p /workspace/.cargo /workspace/.petard/tmp && exec /usr/local/bin/petard-entrypoint.sh \"$@\"", "--"]

# --- CI test image (`docker build --target ci`) ---
# The runtime base plus clang 14 (bookworm's `clang`), so the clang DWARF/type-unit tests
# run instead of falling back to gcc only. No release build: CI compiles the workspace
# itself, so source changes do not invalidate this image.
FROM runtime-base AS ci
USER root
RUN apt-get update \
    && apt-get install -y --no-install-recommends clang \
    && rm -rf /var/lib/apt/lists/*
USER petard

# --- runtime sandbox (default target) ---
FROM runtime-base
# Published as ghcr.io/guzino/petard-control (.github/workflows/release-image.yml, #791).
LABEL org.opencontainers.image.source="https://github.com/guzino/petard" \
      org.opencontainers.image.description="Petard sandbox: the MCP debugger (petard-control) and agent host (petard-host) with their toolchains" \
      org.opencontainers.image.licenses="Apache-2.0"
COPY --from=build /usr/local/bin/petard-control /usr/local/bin/petard-control
COPY --from=build /usr/local/bin/petard-host /usr/local/bin/petard-host
