#!/usr/bin/env bash
# Build the guest kernel (Linux for ARM64) into image/cache/linux/Image.
#
# Downloads the kernel's source that ../manifest.toml names (~140 MB). The cross GCC comes from the distribution's packages
# (`apt-get download` + `dpkg -x`, no root needed) and lands in image/cache/toolchain.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
. "$ROOT/scripts/toolchain-env.sh"
L="$ROOT/image/cache/linux"
URL="$("$ROOT/kernel-and-bases/manifest.py" kernel source)"
SHA256="$("$ROOT/kernel-and-bases/manifest.py" kernel source_sha256)"
TARBALL="$L/$(basename "$URL")"
mkdir -p "$L"
[ -s "$TARBALL" ] || curl -fL --retry 3 -o "$TARBALL" "$URL"
echo "$SHA256  $TARBALL" | sha256sum -c -
# Of another version, what was unpacked and built is of no use.
[ "$(cat "$L/src.sha256" 2>/dev/null)" = "$SHA256" ] || rm -rf "$L/src" "$L/build"
[ -d "$L/src" ] || { rm -rf "$L/src.tmp" && mkdir -p "$L/src.tmp" && tar -C "$L/src.tmp" --strip-components=1 -xf "$TARBALL" && mv "$L/src.tmp" "$L/src" && echo "$SHA256" > "$L/src.sha256"; }
M="make -C $L/src ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu- O=$L/build"
mkdir -p "$L/build"
# The kernel names who built it and when: the same for everyone, and the date of its source.
export KBUILD_BUILD_USER=subimago KBUILD_BUILD_HOST=subimago KBUILD_BUILD_VERSION=1
KBUILD_BUILD_TIMESTAMP="$(LC_ALL=C date -u -r "$L/src/Makefile")"
export KBUILD_BUILD_TIMESTAMP
$M KCONFIG_ALLCONFIG="$ROOT/kernel-and-bases/kernel/config" allnoconfig
LOG="$L/build.log"
$M -j"$(nproc)" Image >"$LOG" 2>&1 || { grep -nE "error:|undefined reference|not found" "$LOG" | head -30 >&2; tail -5 "$LOG" >&2; exit 1; }
cp "$L/build/arch/arm64/boot/Image" "$L/Image"
echo "built $L/Image ($(du -h "$L/Image" | cut -f1))"
