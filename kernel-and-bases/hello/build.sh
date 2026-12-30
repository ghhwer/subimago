#!/usr/bin/env bash
# Make the base `hello`, the smallest userland that boots to a shell: busybox and musl of the one in ../alpine, and files/.
set -euo pipefail
umask 022 # permissions are part of a layer: they must not depend on who builds it
HERE="$(cd "$(dirname "$0")" && pwd)"
L="$HERE/../../image/cache/linux"
[ -d "$L/rootfs/bin" ] || "$HERE/../alpine/rootfs.sh"
D="$L/hellofs"
rm -rf "$D" && mkdir -p "$D"/{lib,sbin,etc,dev,proc,sys,tmp,run,root}
cp -a "$L/rootfs/bin" "$D/bin"
cp "$L/rootfs/lib/ld-musl-aarch64.so.1" "$D/lib/"
ln -s ld-musl-aarch64.so.1 "$D/lib/libc.musl-aarch64.so.1"
install -m 755 "$HERE"/files/sbin/* "$D/sbin/"
cargo build --release -p subimago-cli --manifest-path "$HERE/../../Cargo.toml"
mkdir -p "$L/store/names"
"$HERE/../../target/release/subimago" layer build "$D" --state "$L" > "$L/hello.new"
mv "$L/hello.new" "$L/store/names/hello.digest"
echo "base hello $(cat "$L/store/names/hello.digest")"
