#!/usr/bin/env bash
# Make the base `alpine` of what rootfs.sh unpacked: a layer in the store image/cache/linux/store, which is kept across builds, and its name there.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
L="$HERE/../../image/cache/linux"
[ -d "$L/rootfs/bin" ] || "$HERE/rootfs.sh"
cargo build --release -p subimago-cli --manifest-path "$HERE/../../Cargo.toml"
mkdir -p "$L/store/names"
"$HERE/../../target/release/subimago" layer build "$L/rootfs" --state "$L" --exclude init > "$L/alpine.new"
mv "$L/alpine.new" "$L/store/names/alpine.digest"
echo "base alpine $(cat "$L/store/names/alpine.digest")"
