#!/usr/bin/env bash
set -eu
root=$(cd "$(dirname "$0")"/../../../.. && pwd)
engine=$(cd "$1" && pwd)
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$root/target"}
dir=$CARGO_TARGET_DIR/check
# Cargo cannot lock two different path crates with the same name and version.
# Distinguish the forked macro from the engine macro in this test workspace.
mkdir -p "$dir/bindings"
cp -R "$root"/{Cargo.toml,macro,src,abi,README.md} "$dir/bindings/"
sed -i 's/^version = "2.14.0"$/version = "2.14.0+lyracore"/' "$dir/bindings/macro/Cargo.toml"
sed -e "s|@engine@|$engine|g" -e "s|@bindings@|$dir/bindings|g" \
    "$root/src/native/live/check/Cargo.toml.in" > "$dir/Cargo.toml"
shift
cargo run --manifest-path "$dir/Cargo.toml" --bin compare "$@"
