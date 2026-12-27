#!/usr/bin/env bash
# `make serve`: everything needed to use Subimago in a browser, networking included.
#
# Builds what is missing (the first run downloads ~600 MB and takes 10+ minutes), then runs the
# web server (`subimago serve`) and a relay together until Ctrl-C. There is one port to visit: the web server
# forwards /relay/ to the relay, and the page picks that up by itself.
#
#   PORT (8000)          the page
#   RELAY_ARGS           extra relay options, e.g. "--allow-private"
set -euo pipefail
cd "$(dirname "$0")/.."
PORT="${PORT:-8000}"
L=image/cache/linux
MAKE="${MAKE:-make}"

if [ ! -s $L/Image ] || [ ! -s $L/initramfs.cpio.gz ]; then
  echo "== no kernel yet: building it (this happens once)"
  $MAKE linux
fi
if [ ! -s $L/store/names/alpine.digest ] || [ ! -s $L/store/names/hello.digest ] || [ ! -s $L/initramfs-9p.cpio.gz ]; then
  $MAKE layer
fi
[ -x $L/rootfs/sbin/subimago-net ] || echo "note: this Alpine base predates networking; run 'make linux layer' to get it (committed layers are kept)"

[ -e $L/initrd9p/bin/subimago-agent ] || echo "note: this initramfs cannot open terminals for the page; run 'make linux layer' to get them (committed layers are kept)"

$MAKE web
cargo build --release -p subimago-relay -p subimago-cli

# The relay listens on a private port behind the web server. A fresh token each run keeps
# anything else, such as another site open in the browser, from using that port as a proxy.
RELAY_PORT="$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
TOKEN="$(python3 -I -c 'import secrets; print(secrets.token_hex(16))')"
SUBIMAGO_RELAY_TOKEN="$TOKEN" target/release/subimago-relay --listen "127.0.0.1:$RELAY_PORT" ${RELAY_ARGS:-} &
RELAY=$!
trap 'kill $RELAY 2>/dev/null || true' EXIT
sleep 0.5
kill -0 $RELAY 2>/dev/null || { echo "the relay did not start" >&2; exit 1; }

SUBIMAGO_RELAY_TOKEN="$TOKEN" target/release/subimago serve web --mount /sdk/=sdk --port "$PORT" --relay "http://127.0.0.1:$RELAY_PORT" --kernels "${SUBIMAGO_KERNELS:-$L}" --store "${SUBIMAGO_STORE:-$L/store}"
