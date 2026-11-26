# syntax=docker/dockerfile:1.7
#
# Hugging Face Docker Space image for the GAIA agent.
# Build:  docker build -t gaia-agent .
# Run:    docker run --rm -p 7860:7860 --env-file .env gaia-agent

ARG RUST_VERSION=1.100

# ---- build -----------------------------------------------------------------
FROM rust:${RUST_VERSION}-slim-bookworm AS builder
WORKDIR /build
# The image already has the pinned toolchain; rust-toolchain.toml is not
# copied so rustup does not try to download extra components.
COPY Cargo.toml Cargo.lock ./
# Cache dependencies in their own layer: build once with stub sources.
RUN mkdir -p src templates \
    && echo 'fn main() {}' > src/main.rs \
    && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src
COPY src ./src
COPY templates ./templates
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

# ---- Python-in-WebAssembly runtime (checksum verified by BuildKit) ---------
FROM debian:bookworm-slim AS python-wasm
ADD --checksum=sha256:e5dc5a398b07b54ea8fdb503bf68fb583d533f10ec3f930963e02b9505f7a763 \
    https://github.com/vmware-labs/webassembly-language-runtimes/releases/download/python%2F3.12.0%2B20231211-040d5a6/python-3.12.0.wasm \
    /python-3.12.0.wasm

# ---- runtime ---------------------------------------------------------------
FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
# Hugging Face runs Docker Spaces as UID 1000.
RUN useradd --create-home --uid 1000 user
COPY --from=builder /build/target/release/gaia-agent /usr/local/bin/gaia-agent
# ADD from a URL creates a root-only (0600) file; make it world-readable.
# Create the directory first: --chmod would also apply to a parent that
# COPY creates, leaving it unsearchable.
RUN install -d -m 0755 /opt/python
COPY --from=python-wasm --chmod=0444 /python-3.12.0.wasm /opt/python/python-3.12.0.wasm
USER user
WORKDIR /home/user/app
# Secrets (API keys, OAuth) come from Space secrets at runtime, never from
# the image. DATA_DIR is ephemeral: a Space restart erases it unless a
# Storage Bucket is mounted there (set DATA_DIR to the mount path).
ENV HOME=/home/user \
    BIND_ADDR=0.0.0.0:7860 \
    DATA_DIR=/home/user/data \
    PYTHON_WASM_PATH=/opt/python/python-3.12.0.wasm \
    RUST_LOG=gaia_agent=info,warn \
    LOG_FORMAT=json
EXPOSE 7860
CMD ["gaia-agent", "serve"]
