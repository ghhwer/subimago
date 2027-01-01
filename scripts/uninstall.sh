#!/bin/sh
# Remove what install.sh put on this computer, `subimago` and `subimago-server`, and the kernels and bases that are kept for the next project:
#
#   curl -fsSL https://github.com/ghhwer/subimago/releases/latest/download/uninstall.sh | sh
#
# To go from one build to another, run this and then the install.sh of the other. It looks in ~/.local/bin, or in $SUBIMAGO_BIN.
# Projects, the settings and the server's folder with its releases are yours: they stay, and it says where the last two are.
set -eu

fail() {
  echo "subimago: $*" >&2
  exit 1
}

main() {
  [ $# = 0 ] || fail "unknown option $1. There are none"
  [ -n "${HOME:-}" ] || fail "HOME is not set"
  bin="${SUBIMAGO_BIN:-$HOME/.local/bin}"
  found=
  for file in "$bin/subimago" "$bin/subimago-server" "${XDG_CACHE_HOME:-$HOME/.cache}"/subimago/subimago-*.tar.gz "${XDG_CACHE_HOME:-$HOME/.cache}"/subimago/subimago-*.kernel; do
    [ -f "$file" ] || [ -L "$file" ] || continue
    rm -f "$file"
    echo "removed $file"
    found=1
  done
  # Only if nothing else is in it.
  rmdir "${XDG_CACHE_HOME:-$HOME/.cache}/subimago" 2>/dev/null || true
  [ -n "$found" ] || echo "nothing to remove: neither program is in $bin"

  for kept in "${XDG_CONFIG_HOME:-$HOME/.config}/subimago" "${XDG_DATA_HOME:-$HOME/.local/share}/subimago-server"; do
    [ ! -d "$kept" ] || echo "kept $kept"
  done
}

main "$@"
