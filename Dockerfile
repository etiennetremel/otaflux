FROM ghcr.io/rust-cross/rust-musl-cross:x86_64-musl AS builder
WORKDIR /usr/src/app
COPY mise.lock ./
# shortcut: reads one Rust entry in mise's generated layout; use a TOML parser if the layout or tool selection changes.
RUN rust_version="$(awk '/^\[\[tools\.rust\]\]$/ { rust = 1; next } rust && /^version = "[0-9]+\.[0-9]+\.[0-9]+"$/ { split($0, fields, "\""); print fields[2]; exit } /^\[/ { rust = 0 }' mise.lock)" && \
  test -n "$rust_version" && \
  rustup toolchain install "$rust_version" --profile minimal --target x86_64-unknown-linux-musl && \
  rustup default "$rust_version"
COPY Cargo.toml Cargo.lock ./
RUN \
  --mount=type=cache,target=/usr/local/cargo/bin,sharing=locked \
  --mount=type=cache,target=/usr/local/cargo/registry/index,sharing=locked \
  --mount=type=cache,target=/usr/local/cargo/registry/cache,sharing=locked \
  --mount=type=cache,target=/usr/local/cargo/git/db,sharing=locked \
  mkdir src/ && \
  echo "fn main() {}" > src/main.rs && \
  echo "" > src/lib.rs && \
  cargo build --target x86_64-unknown-linux-musl --release --locked && \
  rm -rf src/
COPY src/ ./src/
RUN \
  --mount=type=cache,target=/usr/local/cargo/bin,sharing=locked \
  --mount=type=cache,target=/usr/local/cargo/registry/index,sharing=locked \
  --mount=type=cache,target=/usr/local/cargo/registry/cache,sharing=locked \
  --mount=type=cache,target=/usr/local/cargo/git/db,sharing=locked \
  touch src/main.rs src/lib.rs && \
  cargo build --target x86_64-unknown-linux-musl --release --locked

FROM debian:13-slim AS deps
RUN \
  --mount=type=cache,target=/var/cache/apt,sharing=locked \
  --mount=type=cache,target=/var/lib/apt/lists,sharing=locked \
  apt-get update && apt-get install -y ca-certificates

FROM scratch
COPY --from=builder /usr/src/app/target/x86_64-unknown-linux-musl/release/otaflux /otaflux
COPY --from=deps /etc/ssl/certs/ca-certificates.crt /ca-certificates.crt
USER 1000:1000
ENV SSL_CERT_FILE=/ca-certificates.crt
EXPOSE 8080 9090
CMD ["/otaflux"]
