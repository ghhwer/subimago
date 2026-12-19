#!/usr/bin/env bash
# Build image/cache/linux/initramfs.cpio.gz: Alpine's riscv64 minirootfs (musl +
# busybox) plus a tiny /init. ~3 MB download, sha256-pinned.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
L="$ROOT/image/cache/linux"
VER=3.25.1
TARBALL="alpine-minirootfs-$VER-riscv64.tar.gz"
SHA256=a063c755016f21902d3fee36674737e9dffd2008b610eeefe59221512c93cd72
mkdir -p "$L"

if [ ! -s "$L/$TARBALL" ]; then
  curl -fL --retry 3 -o "$L/$TARBALL" "https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/riscv64/$TARBALL"
fi
echo "$SHA256  $L/$TARBALL" | sha256sum -c -

rm -rf "$L/rootfs" && mkdir -p "$L/rootfs"
# Device nodes can't be created as a normal user; mkinitramfs.py adds the few we need.
tar -C "$L/rootfs" --no-same-owner --exclude='./dev/*' -xzf "$L/$TARBALL"

cat > "$L/rootfs/init" <<'INIT'
#!/bin/sh
export PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root TERM=linux
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t devtmpfs devtmpfs /dev 2>/dev/null
echo "subimago: userspace is up (busybox $(/bin/busybox | head -1 | cut -d' ' -f2))"
# Not exec: PID 1 must never exit (the kernel would panic). When the shell ends, power off.
/bin/busybox setsid /bin/busybox cttyhack /bin/sh
echo "subimago: shell exited, powering off"
exec /bin/busybox poweroff -f
INIT
chmod 755 "$L/rootfs/init"

python3 "$ROOT/scripts/mkinitramfs.py" "$L/rootfs" "$L/initramfs.cpio.gz"
echo "built $L/initramfs.cpio.gz ($(du -h "$L/initramfs.cpio.gz" | cut -f1))"
