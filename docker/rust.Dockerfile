# syntax=docker/dockerfile:1
# Builds every Sophox Rust binary from this repo. Compose services pick theirs with `target:`.
# The Rust version must match rust-toolchain.toml (CI checks this); Cargo.lock pins every dependency.

FROM rust:1.100.1-slim-trixie AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --workspace --bins \
    && mkdir -p /out \
    && cp target/release/osm2rdf target/release/sparql-proxy /out/

FROM debian:trixie-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --system --uid 1000 --create-home sophox
USER sophox

FROM runtime AS sparql-proxy
COPY --from=build /out/sparql-proxy /usr/local/bin/
EXPOSE 8080
ENTRYPOINT ["sparql-proxy"]

FROM runtime AS osm2rdf
COPY --from=build /out/osm2rdf /usr/local/bin/
ENTRYPOINT ["osm2rdf"]
