#!/usr/bin/env bash
# Build image/cache/linux/initramfs-9p.cpio.gz, which goes with the kernel: busybox, the agent (crates/agent) and init, which mounts the layers
# over virtio-9p, starts the agent and hands over to the base (docs/STORAGE.md, "Boot path").
set -euo pipefail
umask 022
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$HERE/../.."
L="$HERE/../../image/cache/linux"
[ -d "$L/rootfs/bin" ] || "$HERE/../alpine/rootfs.sh"

# The agent runs commands and terminals for the host. Rust brings all it takes to link it.
TARGET=aarch64-unknown-linux-musl
rustc --print target-libdir --target "$TARGET" | xargs -I{} test -d {} || { echo "the guest's agent needs a Rust target: rustup target add $TARGET" >&2; exit 1; }
RUSTFLAGS="-C linker=rust-lld -C link-self-contained=yes -C opt-level=s -C strip=symbols" \
  cargo build --release -p subimago-agent --target "$TARGET" --manifest-path "$ROOT/Cargo.toml"

I="$L/initrd9p"
rm -rf "$I" && mkdir -p "$I/bin" "$I/lib"
cp "$L/rootfs/bin/busybox" "$I/bin/busybox"
cp "$L/rootfs/lib/ld-musl-aarch64.so.1" "$I/lib/"
ln -s ld-musl-aarch64.so.1 "$I/lib/libc.musl-aarch64.so.1"
cp "$ROOT/target/$TARGET/release/subimago-agent" "$I/bin/"
for a in sh mount mkdir umount switch_root echo sleep poweroff cp chroot date; do ln -s busybox "$I/bin/$a"; done
install -m 755 "$HERE/init" "$I/init"
"$HERE/../mkinitramfs.py" "$I" "$L/initramfs-9p.cpio.gz"
echo "built $L/initramfs-9p.cpio.gz ($(du -h "$L/initramfs-9p.cpio.gz" | cut -f1))"
