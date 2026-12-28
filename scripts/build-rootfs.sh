#!/usr/bin/env bash
# Build image/cache/linux/initramfs.cpio.gz: Alpine's aarch64 minirootfs (musl +
# busybox) plus a tiny /init. ~3 MB download, sha256-pinned.
set -euo pipefail
umask 022 # permissions are part of a layer: they must not depend on who builds it
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
L="$ROOT/image/cache/linux"
VER=3.25.1
TARBALL="alpine-minirootfs-$VER-aarch64.tar.gz"
SHA256=ec3045bc27d4fdb0a6f4405f7f8a71058477832225c03f853f062e949d442964
mkdir -p "$L"

if [ ! -s "$L/$TARBALL" ]; then
  curl -fL --retry 3 -o "$L/$TARBALL" "https://dl-cdn.alpinelinux.org/alpine/v${VER%.*}/releases/aarch64/$TARBALL"
fi
echo "$SHA256  $L/$TARBALL" | sha256sum -c -

rm -rf "$L/rootfs" && mkdir -p "$L/rootfs"
# Device nodes can't be created as a normal user; mkinitramfs.py adds the few we need.
tar -C "$L/rootfs" -p --no-same-owner --exclude='./dev/*' -xzf "$L/$TARBALL"

# Network setup, shared by both inits: nothing to do without a card.
cat > "$L/rootfs/sbin/subimago-net" <<'NET'
#!/bin/sh
/bin/busybox ip link set lo up
[ -e /sys/class/net/eth0 ] || exit 0
/bin/busybox ip link set eth0 up
/bin/busybox udhcpc -i eth0 -q -n -t 3 -T 2 -s /sbin/subimago-dhcp >/dev/null 2>&1 || echo "subimago: no network lease"
NET
cat > "$L/rootfs/sbin/subimago-dhcp" <<'DHCP'
#!/bin/sh
# udhcpc hook. resolv.conf lives on tmpfs so a lease never ends up in a committed layer.
[ "$1" = bound ] || [ "$1" = renew ] || exit 0
/bin/busybox ip addr flush dev "$interface"
/bin/busybox ip addr add "$ip/$mask" dev "$interface"
for r in $router; do /bin/busybox ip route add default via "$r" dev "$interface"; done
: > /run/resolv.conf
for d in $dns; do echo "nameserver $d" >> /run/resolv.conf; done
DHCP
chmod 755 "$L/rootfs/sbin/subimago-net" "$L/rootfs/sbin/subimago-dhcp"
ln -sf /run/resolv.conf "$L/rootfs/etc/resolv.conf"

cat > "$L/rootfs/init" <<'INIT'
#!/bin/sh
export PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root TERM=linux
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t devtmpfs devtmpfs /dev 2>/dev/null
/bin/busybox mkdir -p /dev/pts
/bin/busybox mount -t devpts -o ptmxmode=666 devpts /dev/pts
# The machine has no calendar: the host says on the command line what the date was when it started.
read -r args < /proc/cmdline
read -r up _ < /proc/uptime
for w in $args; do
  case $w in subimago.epoch=*) /bin/busybox date -s "@$((${w#*=} + ${up%%.*}))" >/dev/null ;; esac
done
/sbin/subimago-net
echo "subimago: userspace is up (busybox $(/bin/busybox | head -1 | cut -d' ' -f2))"
# Not exec: PID 1 must never exit (the kernel would panic). When the shell ends, power off.
/bin/busybox setsid /bin/busybox cttyhack /bin/sh
echo "subimago: shell exited, powering off"
exec /bin/busybox poweroff -f
INIT
chmod 755 "$L/rootfs/init"

python3 "$ROOT/scripts/mkinitramfs.py" "$L/rootfs" "$L/initramfs.cpio.gz"
echo "built $L/initramfs.cpio.gz ($(du -h "$L/initramfs.cpio.gz" | cut -f1))"
