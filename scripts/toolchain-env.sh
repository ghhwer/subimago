# Sourced: puts an aarch64-linux-gnu GCC (and flex, bison, m4) on PATH, fetching them on first use
# into image/cache/toolchain with apt (Debian/Ubuntu host, no root).
T="$ROOT/image/cache/toolchain"
D="$ROOT/image/cache/debs"
if [ ! -x "$T/usr/bin/aarch64-linux-gnu-gcc" ]; then
  mkdir -p "$T" "$D"
  (cd "$D" && apt-get download gcc-13-aarch64-linux-gnu gcc-13-aarch64-linux-gnu-base cpp-13-aarch64-linux-gnu \
    binutils-aarch64-linux-gnu binutils-common libjansson4 libgcc-13-dev-arm64-cross libgcc-s1-arm64-cross libc6-dev-arm64-cross \
    libc6-arm64-cross linux-libc-dev-arm64-cross flex bison m4 libfl2 libsigsegv2 libisl23 libmpc3 libmpfr6 libgmp10 libzstd1 >/dev/null)
  for d in "$D"/*.deb; do dpkg -x "$d" "$T"; done
  ln -sf aarch64-linux-gnu-gcc-13 "$T/usr/bin/aarch64-linux-gnu-gcc"
  # The packaged linker scripts of libc name absolute paths.
  sed -i "s#/usr/aarch64-linux-gnu/lib/##g" "$T/usr/aarch64-linux-gnu/lib/libc.so" "$T/usr/aarch64-linux-gnu/lib/libm.so" 2>/dev/null || true
fi
export PATH="$T/usr/bin:$PATH"
export LD_LIBRARY_PATH="$T/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export BISON_PKGDATADIR="$T/usr/share/bison" M4="$T/usr/bin/m4"
