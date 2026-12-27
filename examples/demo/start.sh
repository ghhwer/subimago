#!/usr/bin/env bash
# `make serve`: the demo app and the subimago-server it needs, together, until Ctrl-C.
#
# They are two programs at two addresses, as they are for any app: the server has the kernel, the layers and the network,
# and the app comes from a web server of its own. Builds what is missing first (the first run downloads about 200 MB and
# takes 10 minutes or more).
#
#   PORT (8000)           the demo
#   SERVER_PORT (8787)    subimago-server
#   SERVER_ARGS           more options for it, such as "--allow-private" or "--no-network"
set -euo pipefail
cd "$(dirname "$0")/../.."
PORT="${PORT:-8000}" SERVER_PORT="${SERVER_PORT:-8787}" MAKE="${MAKE:-make}"
L=image/cache/linux

if [ ! -s $L/Image ] || [ ! -s $L/initramfs.cpio.gz ]; then
  echo "== no kernel yet: building it (this happens once)"
  $MAKE linux
fi
if [ ! -s $L/store/names/alpine.digest ] || [ ! -s $L/store/names/hello.digest ] || [ ! -s $L/initramfs-9p.cpio.gz ]; then
  $MAKE layer
fi
$MAKE web
cargo build --release -p subimago-server

# shellcheck disable=SC2086 # SERVER_ARGS is several options
target/release/subimago-server --listen "127.0.0.1:$SERVER_PORT" --kernels "$L" ${SERVER_ARGS:-} &
SERVER=$!
trap 'kill $SERVER 2>/dev/null || true' EXIT
sleep 0.5
kill -0 $SERVER 2>/dev/null || { echo "subimago-server did not start" >&2; exit 1; }

python3 -I examples/demo/serve.py "$PORT" "http://127.0.0.1:$SERVER_PORT/"
