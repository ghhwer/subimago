#!/usr/bin/env bash
# Build the guest kernel (Linux for ARM64) into image/cache/linux/Image.
#
# Downloads the pinned kernel tarball (~140 MB, sha256-pinned). The cross GCC comes from the distribution's packages
# (`apt-get download` + `dpkg -x`, no root needed) and lands in image/cache/toolchain.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/toolchain-env.sh"
L="$ROOT/image/cache/linux"
KVER=6.12.122
KSHA256=9996dbb27157f37ead16b49d64fef540a5a49e87165aeb129dd088d1dfc18f3a
mkdir -p "$L"
TARBALL="linux-$KVER.tar.xz"
[ -s "$L/$TARBALL" ] || curl -fL --retry 3 -o "$L/$TARBALL" "https://cdn.kernel.org/pub/linux/kernel/v6.x/$TARBALL"
echo "$KSHA256  $L/$TARBALL" | sha256sum -c -
[ -d "$L/src" ] || { mkdir -p "$L/src.tmp" && tar -C "$L/src.tmp" --strip-components=1 -xf "$L/$TARBALL" && mv "$L/src.tmp" "$L/src"; }
M="make -C $L/src ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- O=$L/build"
mkdir -p "$L/build"
# The kernel names who built it and when: the same for everyone, and the date of its source.
export KBUILD_BUILD_USER=subimago KBUILD_BUILD_HOST=subimago KBUILD_BUILD_VERSION=1
KBUILD_BUILD_TIMESTAMP="$(LC_ALL=C date -u -r "$L/src/Makefile")"
export KBUILD_BUILD_TIMESTAMP
$M KCONFIG_ALLCONFIG="$ROOT/scripts/kernel.config" allnoconfig
LOG="$L/build.log"
$M -j"$(nproc)" Image >"$LOG" 2>&1 || { grep -nE "error:|undefined reference|not found" "$LOG" | head -30 >&2; tail -5 "$LOG" >&2; exit 1; }
cp "$L/build/arch/arm64/boot/Image" "$L/Image"
echo "built $L/Image ($(du -h "$L/Image" | cut -f1))"
