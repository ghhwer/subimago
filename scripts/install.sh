#!/bin/sh
# Install the Subimago command line, which makes layers and releases:
#
#   curl -fsSL https://github.com/ghhwer/subimago/releases/latest/download/install.sh | sh
#
# or, with `| sh -s -- --server` instead of `| sh`, the server that web apps get their machines from. They are two programs, for two jobs:
# the server does not need the command line, nor the other way round.
#
# It puts one file, `subimago` or `subimago-server`, in ~/.local/bin, or in $SUBIMAGO_BIN. Nothing needs root, and deleting that file undoes it.
# This is version @VERSION@, and the checksums are those of its downloads: scripts/build-downloads.py wrote them here.
set -eu

version='@VERSION@'
sums='@SUMS@'
from="${SUBIMAGO_DOWNLOADS:-https://github.com/ghhwer/subimago/releases/download/v$version}" # a folder or an address, for trying other builds
bin="${SUBIMAGO_BIN:-$HOME/.local/bin}"

fail() {
  echo "subimago: $*" >&2
  exit 1
}

# Download $1, a program, and unpack it in $tmp.
get() {
  name="$1-$version-$os-$cpu"
  want="$(echo "$sums" | sed -n "s/^\([0-9a-f]\{64\}\)  $name\.tar\.gz\$/\1/p")"
  [ -n "$want" ] || fail "there is no download of $1 for $os on $cpu"
  echo "getting $1 $version for $os on $cpu"
  case "$from" in
    *://*) curl -fsSL --retry 3 -o "$tmp/$name.tar.gz" "$from/$name.tar.gz" || fail "cannot download $from/$name.tar.gz" ;;
    *) cp "$from/$name.tar.gz" "$tmp/$name.tar.gz" || fail "cannot copy $from/$name.tar.gz" ;;
  esac
  if command -v sha256sum >/dev/null; then
    got="$(sha256sum "$tmp/$name.tar.gz")"
  else
    got="$(shasum -a 256 "$tmp/$name.tar.gz")"
  fi
  [ "${got%% *}" = "$want" ] || fail "the download is not the file it should be (SHA-256 ${got%% *}, not $want). Nothing was installed"
  tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
}

# Put $1, which is in $tmp, in its place.
put() {
  # Beside the old one and then in its place: it may be running.
  cp "$tmp/$1-$version-$os-$cpu/$1" "$bin/.$1.new"
  chmod 755 "$bin/.$1.new"
  mv "$bin/.$1.new" "$bin/$1"
  "$bin/$1" --version >/dev/null || fail "$bin/$1 does not start on this system"
  echo "installed $bin/$1"
}

# In a function, so that a download of this file that is cut short does nothing.
main() {
  program=subimago
  for option in "$@"; do
    case "$option" in
      --server) program=subimago-server ;;
      *) fail "unknown option $option. There is one: --server, to install subimago-server instead of the command line" ;;
    esac
  done
  for tool in curl tar; do
    command -v $tool >/dev/null || fail "$tool is needed for this, and it is not installed"
  done
  case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) fail "there is no download for $(uname -s). It can be built from source: https://github.com/ghhwer/subimago" ;;
  esac
  case "$(uname -m)" in
    x86_64 | amd64) cpu=x86_64 ;;
    aarch64 | arm64) cpu=aarch64 ;;
    *) fail "there is no download for $(uname -m) processors. It can be built from source: https://github.com/ghhwer/subimago" ;;
  esac
  # A shell that is translated says x86_64 on a Mac with an ARM processor.
  if [ $os = macos ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then cpu=aarch64; fi

  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM
  get "$program"
  mkdir -p "$bin"
  put "$program"

  case ":$PATH:" in
    *":$bin:"*) next=$program ;;
    *)
      next="$bin/$program"
      echo "$bin is not in your PATH. To call what is in it by its name, add this line to your shell's settings (~/.profile, ~/.zshrc):"
      echo "  export PATH=\"$bin:\$PATH\""
      ;;
  esac
  if [ $program = subimago ]; then
    echo "next, start a project, with the Linux kernel and the base layers: $next init my-app"
  else
    echo "next, make the server's folder and the token for pushing to it: $next init"
  fi
}

main "$@"
