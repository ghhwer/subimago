#!/usr/bin/env bash
# Unpack Alpine's aarch64 minirootfs (musl and busybox, ~4 MB) into image/cache/linux/rootfs and add files/ to it. The base is made of it,
# and `hello` and the kernel's initramfs take busybox from it.
#
# Also image/cache/linux/initramfs.cpio.gz: all of it in memory with a tiny /init, for tests that need no filesystem.
set -euo pipefail
umask 022 # permissions are part of a layer: they must not depend on who builds it
HERE="$(cd "$(dirname "$0")" && pwd)"
L="$HERE/../../image/cache/linux"
URL="$("$HERE/../manifest.py" alpine source)"
SHA256="$("$HERE/../manifest.py" alpine source_sha256)"
TARBALL="$L/$(basename "$URL")"
mkdir -p "$L"
[ -s "$TARBALL" ] || curl -fL --retry 3 -o "$TARBALL" "$URL"
echo "$SHA256  $TARBALL" | sha256sum -c -

rm -rf "$L/rootfs" && mkdir -p "$L/rootfs"
# Device nodes can't be created as a normal user; mkinitramfs.py adds the few we need.
tar -C "$L/rootfs" -p --no-same-owner --exclude='./dev/*' -xzf "$TARBALL"
# subimago-net sets up the network, for both inits. subimago-init is what runs once the layers are mounted.
install -m 755 "$HERE"/files/sbin/* "$L/rootfs/sbin/"
ln -sf /run/resolv.conf "$L/rootfs/etc/resolv.conf"
install -m 755 "$HERE/init" "$L/rootfs/init"

"$HERE/../mkinitramfs.py" "$L/rootfs" "$L/initramfs.cpio.gz"
echo "built $L/initramfs.cpio.gz ($(du -h "$L/initramfs.cpio.gz" | cut -f1))"
