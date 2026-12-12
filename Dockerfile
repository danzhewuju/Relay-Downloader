FROM rust:1.95-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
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
