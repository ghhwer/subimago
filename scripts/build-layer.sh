#!/usr/bin/env bash
# Package the guest userland as a content-addressed base layer and build the tiny
# initramfs that mounts it over virtio-9p (docs/STORAGE.md, "Boot path").
#
# Needs `make linux` first (it provides image/cache/linux/rootfs). Outputs, all
# under image/cache/linux:
#   store/            dev layer store: blobs named by sha256. Kept across rebuilds: it holds committed layers
#   store/names/alpine.digest   manifest digest of the Alpine base layer
#   store/names/hello.digest    manifest digest of the "hello" base: busybox only, greets and opens a shell
#   initramfs-9p.cpio.gz   busybox + the agent + /init: mount 9p "root", tmpfs scratch, start the agent, switch_root
set -euo pipefail
umask 022 # permissions are part of a layer: they must not depend on who builds it
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
L="$ROOT/image/cache/linux"
[ -d "$L/rootfs/bin" ] || { echo "no rootfs: run 'make linux' first" >&2; exit 1; }

# The agent runs commands and terminals for the host (crates/agent). Rust brings all it takes to link it.
TARGET=aarch64-unknown-linux-musl
rustc --print target-libdir --target "$TARGET" | xargs -I{} test -d {} || { echo "the guest's agent needs a Rust target: rustup target add $TARGET" >&2; exit 1; }
RUSTFLAGS="-C linker=rust-lld -C link-self-contained=yes -C opt-level=s -C strip=symbols" \
  cargo build --release -p subimago-agent --target "$TARGET" --manifest-path "$ROOT/Cargo.toml"

# The userspace session the real root runs after switch_root. It lives in the layer,
# so it can be replaced by a later layer.
cat > "$L/rootfs/sbin/subimago-init" <<'INIT'
#!/bin/sh
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin HOME=/root TERM=linux
/sbin/subimago-net
echo "subimago: userspace is up on a layered 9p root (busybox $(/bin/busybox | head -1 | cut -d' ' -f2))"
# Not exec: PID 1 must never exit (the kernel would panic). When the shell ends, power off.
/bin/busybox setsid /bin/busybox cttyhack /bin/sh
echo "subimago: shell exited, powering off"
exec /bin/busybox poweroff -f
INIT
chmod 755 "$L/rootfs/sbin/subimago-init"

cargo build --release -p subimago-cli --manifest-path "$ROOT/Cargo.toml"
CLI="$ROOT/target/release/subimago"
N="$L/store/names"
mkdir -p "$N"
"$CLI" layer build "$L/rootfs" --state "$L" --exclude init > "$N/alpine.digest"
echo "base layer $(cat "$N/alpine.digest")"

# --- the "hello" base: the smallest userland that boots to a shell ---
D="$L/hellofs"
rm -rf "$D" && mkdir -p "$D"/{lib,sbin,etc,dev,proc,sys,tmp,run,root}
cp -a "$L/rootfs/bin" "$D/bin"
cp "$L/rootfs/lib/ld-musl-aarch64.so.1" "$D/lib/"
ln -s ld-musl-aarch64.so.1 "$D/lib/libc.musl-aarch64.so.1"
cat > "$D/sbin/subimago-init" <<'INIT'
#!/bin/sh
export PATH=/bin HOME=/root TERM=linux
echo "hello from subimago"
# Not exec: PID 1 must never exit.
/bin/busybox setsid /bin/busybox cttyhack /bin/sh
exec /bin/busybox poweroff -f
INIT
chmod 755 "$D/sbin/subimago-init"
"$CLI" layer build "$D" --state "$L" > "$N/hello.digest"
echo "hello base layer $(cat "$N/hello.digest")"

# --- the boot initramfs: just enough to mount the layered root ---
I="$L/initrd9p"
rm -rf "$I" && mkdir -p "$I/bin" "$I/lib"
cp "$L/rootfs/bin/busybox" "$I/bin/busybox"
cp "$L/rootfs/lib/ld-musl-aarch64.so.1" "$I/lib/"
ln -s ld-musl-aarch64.so.1 "$I/lib/libc.musl-aarch64.so.1"
cp "$ROOT/target/$TARGET/release/subimago-agent" "$I/bin/"
for a in sh mount mkdir umount switch_root echo sleep poweroff cp chroot date; do ln -s busybox "$I/bin/$a"; done
cat > "$I/init" <<'INIT'
#!/bin/sh
export PATH=/bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
# The machine has no calendar: the host says on the command line what the date was when it started.
read -r args < /proc/cmdline
read -r up _ < /proc/uptime
for w in $args; do
  case $w in subimago.epoch=*) date -s "@$((${w#*=} + ${up%%.*}))" >/dev/null ;; esac
done
mkdir -p /newroot
# ignoreqv: without it the kernel caches no file data (our server gives every file version 0, which it takes for
# "do not cache") and reads and writes page by page. sync: writes go to the host at once, so a commit has them all
# and a full disk is an error where it happens.
if ! mount -t 9p -o trans=virtio,version=9p2000.L,msize=262144,cache=loose,ignoreqv,sync root /newroot; then
  echo "subimago: cannot mount the 9p root (was the machine started with --base?)"
  exec sleep 100000
fi
# Scratch space stays in guest memory: it never crosses 9p, so it never lands in a layer.
mount -t tmpfs tmpfs /newroot/tmp
mount -t tmpfs tmpfs /newroot/run
mount -o move /proc /newroot/proc
mount -o move /sys /newroot/sys
mount -o move /dev /newroot/dev
mkdir -p /newroot/dev/shm /newroot/dev/pts
mount -t tmpfs tmpfs /newroot/dev/shm
mount -t devpts -o ptmxmode=666 devpts /newroot/dev/pts
# It lives in memory: nothing of it is in the layers, and nothing in them can be missing for it.
mkdir -p /newroot/run/subimago
cp /bin/subimago-agent /newroot/run/subimago/agent
# It returns when it is listening and goes on in the background (with &, switch_root could be faster than it starts).
chroot /newroot /run/subimago/agent </newroot/dev/null >/newroot/dev/null 2>&1
exec switch_root /newroot /sbin/subimago-init
INIT
chmod 755 "$I/init"
python3 "$ROOT/scripts/mkinitramfs.py" "$I" "$L/initramfs-9p.cpio.gz"
echo "built $L/initramfs-9p.cpio.gz ($(du -h "$L/initramfs-9p.cpio.gz" | cut -f1))"
