FROM rust:1.95-bookworm AS build
WORKDIR /src

# --- Dependency pre-build layer -------------------------------------------
# Copy only the manifests first and give every workspace member a stub source
# tree, then compile. This puts all third-party dependencies (tokio, axum,
# rusqlite, reqwest, ...) in their own image layer that is keyed solely by
# Cargo.toml / Cargo.lock. Ordinary source edits therefore no longer force a
# full dependency recompile; only the small workspace crates are rebuilt below.
COPY Cargo.toml Cargo.lock ./
COPY crates/relay-protocol/Cargo.toml crates/relay-protocol/
COPY crates/relay-server/Cargo.toml crates/relay-server/
COPY crates/relay-cli/Cargo.toml crates/relay-cli/
RUN set -eux; \
    for member in relay-protocol relay-server relay-cli; do \
        mkdir -p "crates/${member}/src"; \
        printf '// placeholder for dependency pre-build\n' > "crates/${member}/src/lib.rs"; \
    done; \
    printf 'fn main() {}\n' > crates/relay-server/src/main.rs; \
    printf 'fn main() {}\n' > crates/relay-cli/src/main.rs; \
    cargo build --locked --release -p relay-server --bin relay-server; \
    cargo clean --release -p relay-server -p relay-protocol

# --- Real build -------------------------------------------------------------
# Clean both stub packages above: COPY can preserve source timestamps older
# than Cargo's fingerprints. Third-party artifacts remain cached.
COPY crates/ crates/
RUN cargo build --locked --release -p relay-server --bin relay-server

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o 10001 -g 10001 /data
COPY --from=build /src/target/release/relay-server /usr/local/bin/relay-server
COPY LICENSE /usr/local/share/doc/relay-server/LICENSE

ENV RELAY_LISTEN=0.0.0.0:8080 \
    RELAY_DATA_DIR=/data
EXPOSE 8080
USER 10001:10001
RUN relay-server --version
HEALTHCHECK --interval=15s --timeout=5s --start-period=15s --retries=3 \
    CMD ["curl", "--noproxy", "*", "-fsS", "--max-time", "3", "http://127.0.0.1:8080/healthz"]
ENTRYPOINT ["/usr/local/bin/relay-server"]
CMD ["serve"]
