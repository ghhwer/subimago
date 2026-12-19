#!/usr/bin/env bash
# Fetch a RISC-V GCC (xPack) and the official riscv-tests, then build the ISA
# tests into image/cache/isa/. Everything lands in the gitignored image/cache.
# Downloads ~433 MB (toolchain, sha256-verified) plus a git clone of riscv-tests.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
C="$ROOT/image/cache"
TC_VER="v15.2.0-1"
TC="xpack-riscv-none-elf-gcc-${TC_VER#v}"
mkdir -p "$C/toolchain" "$C/riscv-tests" "$C/isa"

if [ ! -x "$C/toolchain/$TC/bin/riscv-none-elf-gcc" ]; then
  # Keep the upstream filename: the .sha file refers to it by name.
  tarball="$TC-linux-x64.tar.gz"
  url="https://github.com/xpack-dev-tools/riscv-none-elf-gcc-xpack/releases/download/$TC_VER/$tarball"
  [ -s "$C/toolchain/$tarball" ] || curl -fL --retry 3 -o "$C/toolchain/$tarball" "$url"
  curl -fL -o "$C/toolchain/$tarball.sha" "$url.sha"
  (cd "$C/toolchain" && sha256sum -c "$tarball.sha")
  tar -C "$C/toolchain" -xzf "$C/toolchain/$tarball"
fi
export PATH="$C/toolchain/$TC/bin:$PATH"

if [ ! -d "$C/riscv-tests/src/.git" ]; then
  git clone --recurse-submodules https://github.com/riscv-software-src/riscv-tests "$C/riscv-tests/src"
fi
make -C "$C/riscv-tests/src/isa" -j"$(nproc)" \
  RISCV_PREFIX=riscv-none-elf- XLEN=64 \
  rv64ui rv64um rv64ua rv64uf rv64ud rv64uc rv64mi rv64si >"$C/riscv-tests/build.log" 2>&1 \
  || { tail -30 "$C/riscv-tests/build.log"; exit 1; }
find "$C/riscv-tests/src/isa" -maxdepth 1 -type f -name 'rv64*-*' ! -name '*.dump' -exec cp {} "$C/isa/" \;
echo "built $(ls "$C/isa" | wc -l) test binaries in $C/isa"
