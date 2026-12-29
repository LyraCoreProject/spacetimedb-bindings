#!/usr/bin/env bash
set -eu
root=$(cd "$(dirname "$0")"/../../../.. && pwd)
engine=$(cd "$1" && pwd)
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$root/target"}
dir=$CARGO_TARGET_DIR/check
mkdir -p "$dir"
sed -e "s|@engine@|$engine|g" -e "s|@bindings@|$root|g" \
    "$root/src/native/live/check/Cargo.toml.in" > "$dir/Cargo.toml"
shift
cargo run --manifest-path "$dir/Cargo.toml" --bin compare "$@"
