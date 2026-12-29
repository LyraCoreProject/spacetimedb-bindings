#!/usr/bin/env bash
# Pass a prepared Fast checkout and cargo build arguments. Each build uses just one bindings crate.
set -eu
root=$(cd "$(dirname "$0")"/../../../.. && pwd)
prototype=$(cd "$1" && pwd)
shift
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$root/target"}
for name in fast live; do
    dir=$CARGO_TARGET_DIR/bench-$name
    mkdir -p "$dir"
    bindings=$root
    flags=()
    if [[ $name == fast ]]; then
        bindings=$prototype/spacetimedb
        flags=(--features fast)
    fi
    cat > "$dir/Cargo.toml" <<MANIFEST
[package]
name = "bench-$name"
version = "0.1.0"
edition = "2024"
[workspace]
[features]
fast = []
[[bin]]
name = "bench-$name"
path = "$root/src/native/live/check/bench.rs"
[dependencies]
spacetimedb = { path = "$bindings" }
MANIFEST
    if [[ $name == fast ]]; then
        cat >> "$dir/Cargo.toml" <<MANIFEST
[patch.crates-io]
spacetimedb-bindings-macro = { path = "$prototype/spacetimedb-bindings-macro" }
MANIFEST
    fi
    cargo build --release --manifest-path "$dir/Cargo.toml" "${flags[@]}" "$@"
done
