# syntax=docker/dockerfile:1.7
#
# Hugging Face Docker Space image for the GAIA agent.
# Build:  docker build -t gaia-agent .
# Run:    docker run --rm -p 7860:7860 --env-file .env gaia-agent

# Base images are pinned by multi-architecture index digest (resolved
# 2026-11-26), so a rebuild uses the same toolchain and system libraries.
# Update both together, deliberately.
ARG RUST_IMAGE=rust:1.100-slim-bookworm@sha256:bb875b0f8ce726053e259034848c471840e96bfe591fd52556178ae9a05e6126
ARG DEBIAN_IMAGE=debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e

# ---- build -----------------------------------------------------------------
FROM ${RUST_IMAGE} AS builder
WORKDIR /build
# Recorded in every run's experiment identity. Hugging Face builds without
# build arguments, so there it is "unknown"; pass it for local builds:
#   docker build --build-arg GAIA_SOURCE_COMMIT=$(git rev-parse HEAD) .
ARG GAIA_SOURCE_COMMIT=unknown
ENV GAIA_SOURCE_COMMIT=${GAIA_SOURCE_COMMIT}
# The image already has the pinned toolchain; rust-toolchain.toml is not
# copied so rustup does not try to download extra components.
COPY Cargo.toml Cargo.lock ./
# Cache dependencies in their own layer: build once with stub sources.
RUN mkdir -p src templates \
    && echo 'fn main() {}' > src/main.rs \
    && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src
COPY build.rs ./
COPY src ./src
COPY templates ./templates
RUN touch src/main.rs src/lib.rs && cargo build --release --locked

# ---- Python-in-WebAssembly runtime (checksum verified by BuildKit) ---------
FROM ${DEBIAN_IMAGE} AS python-wasm
ADD --checksum=sha256:e5dc5a398b07b54ea8fdb503bf68fb583d533f10ec3f930963e02b9505f7a763 \
    https://github.com/vmware-labs/webassembly-language-runtimes/releases/download/python%2F3.12.0%2B20231211-040d5a6/python-3.12.0.wasm \
    /python-3.12.0.wasm

# ---- runtime ---------------------------------------------------------------
FROM ${DEBIAN_IMAGE}
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
# Hugging Face runs Docker Spaces as UID 1000.
RUN useradd --create-home --uid 1000 user
COPY --from=builder /build/target/release/gaia-agent /usr/local/bin/gaia-agent
# Licence and third-party notices travel with the binary and the Python
# interpreter they cover.
COPY LICENSE THIRD-PARTY-NOTICES.txt /usr/share/doc/gaia-agent/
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
