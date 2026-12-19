#!/usr/bin/env bash
# Build a riscv64 Linux kernel Image into image/cache/linux/Image.
#
# Downloads the pinned kernel tarball (~140 MB, sha256-pinned) and, only if
# flex/bison are missing, fetches them with `apt-get download` and unpacks them
# locally with `dpkg -x`: no root needed. Uses the RISC-V GCC from `make fetch-isa`.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
C="$ROOT/image/cache"
L="$C/linux"
KVER=6.12.122
KSHA256=9996dbb27157f37ead16b49d64fef540a5a49e87165aeb129dd088d1dfc18f3a
TC="$C/toolchain/xpack-riscv-none-elf-gcc-15.2.0-1/bin"
mkdir -p "$L"

[ -x "$TC/riscv-none-elf-gcc" ] || { echo "RISC-V toolchain missing: run 'make fetch-isa' first" >&2; exit 1; }
export PATH="$TC:$PATH"

# --- host-side tools, fetched locally with apt (no root): `apt-get download` + `dpkg -x` ---
H="$C/hosttools"
mkdir -p "$H/debs"
fetch_debs() {
  (cd "$H/debs" && apt-get download "$@" >/dev/null)
  for d in "$H"/debs/*.deb; do dpkg -x "$d" "$H"; done
}
# flex/bison/m4: the kernel's config system needs them.
if { ! command -v flex >/dev/null || ! command -v bison >/dev/null || ! command -v m4 >/dev/null; } && [ ! -x "$H/usr/bin/bison" ]; then
  fetch_debs flex bison m4 libfl2 libsigsegv2
fi
# A Linux-targeting linker: xPack's bare-metal ld refuses `-shared`, which the vDSO needs.
if ! command -v riscv64-linux-gnu-ld >/dev/null && [ ! -x "$H/usr/bin/riscv64-linux-gnu-ld" ]; then
  fetch_debs binutils-riscv64-linux-gnu binutils-common libjansson4
fi
export PATH="$H/usr/bin:$PATH"
export LD_LIBRARY_PATH="$H/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export BISON_PKGDATADIR="$H/usr/share/bison" M4="$H/usr/bin/m4"
command -v riscv64-linux-gnu-ld >/dev/null || { echo "riscv64-linux-gnu-ld unavailable after fetch" >&2; exit 1; }
riscv64-linux-gnu-ld --version | head -1

# --- kernel source ---
TARBALL="linux-$KVER.tar.xz"
if [ ! -s "$L/$TARBALL" ]; then
  curl -fL --retry 3 -o "$L/$TARBALL" "https://cdn.kernel.org/pub/linux/kernel/v6.x/$TARBALL"
fi
echo "$KSHA256  $L/$TARBALL" | sha256sum -c -
[ -d "$L/src" ] || { mkdir -p "$L/src.tmp" && tar -C "$L/src.tmp" --strip-components=1 -xf "$L/$TARBALL" && mv "$L/src.tmp" "$L/src"; }

# --- configure: riscv defconfig, no modules, trimmed to what a virt machine needs ---
M="make -C $L/src ARCH=riscv CROSS_COMPILE=riscv-none-elf- LD=riscv64-linux-gnu-ld O=$L/build"
$M defconfig
SC="$L/src/scripts/config --file $L/build/.config"
for opt in MODULES EFI PCI DRM SOUND USB_SUPPORT WLAN; do $SC --disable "$opt"; done
$M olddefconfig
# -k: keep going after an error so one run reports every failure. The full log is kept
# in build.log (parallel builds bury the first error far above the final "Error 2").
LOG="$L/build.log"
if ! $M -k -j"$(nproc)" Image 2>&1 | tee "$LOG"; then
  echo >&2; echo "=== kernel build failed. Errors from $LOG: ===" >&2
  grep -nE "error:|Error [0-9]+|fatal|undefined reference|No such file|not found" "$LOG" | grep -v "^.*make\[[0-9]\]: \*\*\*.*Error [0-9]*$" | head -40 >&2 || true
  exit 1
fi
cp "$L/build/arch/riscv/boot/Image" "$L/Image"
echo "built $L/Image ($(du -h "$L/Image" | cut -f1))"
