#!/usr/bin/env bash
# Build the test programs that run without an operating system:
#   tests/baremetal/*.S    -> image/cache/baremetal: interrupts, timer, firmware calls, atomics
#   GCC's C torture and NEON intrinsics tests, and tests/programs/crypto.c -> image/cache/tests (`baremetal` as the
#                             argument leaves these out):
#                             self-checking programs that exercise the instruction set
# The compiler is fetched on first use (scripts/toolchain-env.sh).
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT=$PWD
. scripts/toolchain-env.sh
CACHE=$ROOT/image/cache
CC=aarch64-linux-gnu-gcc
mkdir -p "$CACHE/baremetal"
for f in tests/baremetal/*.S; do
  p=$CACHE/baremetal/$(basename "$f" .S)
  $CC -nostdlib -static -no-pie -Wl,--build-id=none,--no-warn-rwx-segments -Wa,-Itests/baremetal -T tests/programs/link.ld -o "$p.elf" "$f"
  aarch64-linux-gnu-objcopy -O binary "$p.elf" "$p.bin"
done
echo "built $(ls "$CACHE"/baremetal/*.bin | wc -l) bare-metal programs"
[ "${1:-}" = baremetal ] && exit 0
SRC=$CACHE/gcc-tests
VERSION=13.3.0
SHA256=0845e9621c9543a13f484e94584a49ffc0129970e9914624235fc1d061a0c083
if [ ! -d "$SRC/gcc.target" ]; then
  mkdir -p "$SRC"
  [ -f "$SRC/gcc.tar.xz" ] || curl -sSfL -o "$SRC/gcc.tar.xz" "https://ftp.gnu.org/gnu/gcc/gcc-$VERSION/gcc-$VERSION.tar.xz"
  echo "$SHA256  $SRC/gcc.tar.xz" | sha256sum -c -
  tar xJf "$SRC/gcc.tar.xz" -C "$SRC" --strip-components=3 "gcc-$VERSION/gcc/testsuite/gcc.c-torture/execute" "gcc-$VERSION/gcc/testsuite/gcc.target/aarch64/advsimd-intrinsics"
fi
export OUT=$CACHE/tests LIB=$ROOT/tests/programs
rm -rf "$OUT"; mkdir -p "$OUT/obj" "$OUT/bin"
$CC -O2 -ffreestanding -fno-builtin -fno-tree-loop-distribute-patterns -fno-stack-protector -fno-pic -fno-pie -c "$LIB/libc.c" -o "$OUT/obj/libc.o"
$CC -c "$LIB/crt.S" -o "$OUT/obj/crt.o"
# suite, options tag, options, file
one() {
  local name own; name=$1-$2-$(basename "$4" .c)
  # The options the test itself asks for (-fwrapv and such).
  own=$(sed -n 's/.*dg-\(additional-\)\?options "\([^"]*\)" *}.*/\2/p' "$4" | tr '\n' ' ')
  # Tests that need what bare metal does not have, or another compiler mode, do not build; that is fine.
  if aarch64-linux-gnu-gcc $3 $own -std=gnu99 -w -U_FORTIFY_SOURCE -static -nostdlib -fno-pic -fno-pie -no-pie -fno-stack-protector -fno-asynchronous-unwind-tables -Wl,--build-id=none -I"$(dirname "$4")" -T "$LIB/link.ld" \
      -o "$OUT/obj/$name.elf" "$OUT/obj/crt.o" "$4" "$OUT/obj/libc.o" -lgcc 2>/dev/null; then
    aarch64-linux-gnu-objcopy -O binary "$OUT/obj/$name.elf" "$OUT/bin/$name.bin"
  else
    echo "$name" >> "$OUT/not-built.txt"
  fi
}
export -f one
{
  printf '%s\0' own O2 "-O2 -march=armv8-a+crypto" "$LIB/crypto.c"
  for f in "$SRC"/gcc.c-torture/execute/*.c "$SRC"/gcc.c-torture/execute/ieee/*.c; do
    printf '%s\0' torture O0 "-O0" "$f" torture O2 "-O2 -march=armv8-a+lse+crc" "$f" torture O3 "-O3 -funroll-loops" "$f"
  done
  for f in "$SRC"/gcc.target/aarch64/advsimd-intrinsics/*.c; do
    printf '%s\0' neon O0 "-O0" "$f" neon O2 "-O2" "$f"
  done
} | xargs -0 -n4 -P"$(nproc)" bash -c 'one "$@"' _
echo "built $(ls "$OUT/bin" | wc -l) programs, $(sort -u "$OUT/not-built.txt" | wc -l) did not build (see $OUT/not-built.txt)"
