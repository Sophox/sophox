#!/usr/bin/env just --justfile

@_default:
    just --list --unsorted

# Clean all build artifacts
clean:
    cargo clean

# Run cargo fmt and cargo clippy
lint: fmt clippy

# Run cargo fmt
fmt:
    cargo +nightly fmt --all -- --config imports_granularity=Module,group_imports=StdExternalCrate

# Run cargo clippy
clippy:
    cargo clippy --workspace --all-targets --bins --tests --lib --benches -- -D warnings

# Build and open code documentation
docs:
    cargo doc --no-deps --open

# Run all Rust checks, as CI does
test:
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace --all-targets
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
    just check-toolchain

# Convert an OSM file, index it in QLever (Docker), and query it through sparql-proxy
e2e *ARGS:
    scripts/e2e.sh {{ ARGS }}

# Fail if docker/rust.Dockerfile and rust-toolchain.toml use different Rust versions
check-toolchain:
    #!/usr/bin/env bash
    set -euo pipefail
    want="$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)"
    grep -q "^FROM rust:${want}-" docker/rust.Dockerfile || { echo "docker/rust.Dockerfile must use rust:${want}"; exit 1; }

# Run all tests, review, and approve them
bless:
    cargo insta test --accept --unreferenced=auto

[private]
osm-to-pbf DIR FORMAT="pbf" PREFIX="":
    #!/usr/bin/env bash
    set -euo pipefail
    shopt -s nullglob
    for ext in "osm" "osh"; do
        for file in crates/osm2rdf/tests/fixtures/{{ DIR }}/src/*.${ext}; do
            echo "Converting ${file} to {{ FORMAT }}..."
            osmium cat --no-progress --overwrite --input-format ${ext} --output-format ${ext}.{{ FORMAT }} -o "crates/osm2rdf/tests/fixtures/{{ DIR }}/{{ PREFIX }}$(basename "$file").pbf" "${file}"
        done
    done

# The PBF files of each update scenario: old.osm.pbf, and new.osm.pbf, which is that with the replication diffs applied
[private]
update-pbf:
    #!/usr/bin/env bash
    set -euo pipefail
    for dir in crates/osm2rdf/tests/fixtures/update/*/; do
        echo "Converting ${dir}src/old.osm and applying the diffs of ${dir}replication..."
        osmium cat --no-progress --overwrite -o "${dir}old.osm.pbf" "${dir}src/old.osm"
        osmium apply-changes --no-progress --overwrite -o "${dir}new.osm.pbf" "${dir}old.osm.pbf" "${dir}"replication/000/000/*.osc
    done

# Regenerate PBF files from OSM source files in tests/fixtures
gen-pbf: (osm-to-pbf "libosmium") (osm-to-pbf "osm2rdf" "pbf,pbf_dense_nodes=true" "dense_") (osm-to-pbf "osm2rdf" "pbf,pbf_dense_nodes=false" "nodense_") update-pbf

# Run all tests, review, and approve them
review:
    cargo insta test --review --unreferenced=auto

# Run osm2rdf
[no-exit-message]
run *ARGS:
    cargo run --bin osm2rdf -- {{ ARGS }}
