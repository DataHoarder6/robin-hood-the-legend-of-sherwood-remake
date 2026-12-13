# Debian 12 (glibc 2.36) build image for leaderboard service releases; the VPS
# runs Debian 12, so binaries linked on a newer host glibc do not start there.
# scripts/release.sh derives the toolchain from rust-toolchain.toml and tags
# the image robin-release-bookworm:<toolchain>-<Dockerfile sha256[:12]>, so a
# stale image can never be silently reused for different content. The ARG
# default below must match rust-toolchain.toml for direct `docker build`
# invocations without --build-arg; release.sh always passes it explicitly.
FROM debian:bookworm
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential pkg-config git curl ca-certificates zstd musl-tools && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
ARG RUST_TOOLCHAIN=nightly-2026-10-21
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain none \
 && rustup toolchain install "${RUST_TOOLCHAIN}" --profile minimal -c rustc-codegen-cranelift-preview -c rust-src -c rustfmt -t wasm32-unknown-unknown -t x86_64-unknown-linux-musl \
 && chmod -R a+rwX /opt/rustup /opt/cargo
