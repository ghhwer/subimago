#!/usr/bin/env bash
# Use the downloads the way someone does who has nothing else: install, set up, build a layer, run it, serve it.
# Everything goes into a new home, in a temporary folder. Usage: tests/downloads.sh [DIR], the folder with the downloads
set -euo pipefail
D="$(cd "${1:-$(dirname "$0")/../image/cache/downloads}" && pwd)"
T="$(mktemp -d)"
SERVER=
trap '[ -z "$SERVER" ] || kill "$SERVER" 2>/dev/null; rm -rf "$T"' EXIT
export HOME="$T/home" PATH="$T/home/.local/bin:$PATH"
unset SUBIMAGO_STATE SUBIMAGO_KERNELS SUBIMAGO_STORE SUBIMAGO_SERVER_TOKEN SUBIMAGO_BIN XDG_CONFIG_HOME
mkdir -p "$HOME" "$T/project"
cd "$T/project"

echo "== install"
SUBIMAGO_DOWNLOADS="file://$D" sh "$D/install.sh"
[ "$(command -v subimago)" = "$HOME/.local/bin/subimago" ]
subimago --version
[ ! -e "$HOME/.local/bin/subimago-server" ] # only for who asks

echo "== set up"
if subimago run alpine </dev/null 2>"$T/err"; then echo "it ran without a kernel" >&2; exit 1; fi
grep "subimago setup" "$T/err"
subimago setup --from "$D"
[ -s "$HOME/.subimago/Image" ]
subimago setup --from /nowhere | grep "here already"
subimago layer show alpine --verify
subimago layer show hello --verify

echo "== build a layer and run it"
cat > hello.recipe <<'R'
FROM alpine
RUN echo "made in a build" > /etc/greeting
R
subimago build hello.recipe --no-net --name greeting
subimago run greeting --until "userspace is up" --fast-forward --stats </dev/null
(sleep 5; echo "cat /etc/greeting; poweroff -f") | subimago run greeting | tee "$T/out"
grep "^made in a build" "$T/out"

echo "== the server for web apps"
SUBIMAGO_DOWNLOADS="file://$D" sh -s -- --server < "$D/install.sh"
[ "$(command -v subimago-server)" = "$HOME/.local/bin/subimago-server" ]
subimago-server --listen 127.0.0.1:0 >"$T/server" 2>"$T/err" &
SERVER=$!
for _ in $(seq 50); do ! grep -q "^subimago-server on" "$T/server" || break; sleep 0.1; done
cat "$T/server" "$T/err"
[ ! -s "$T/err" ] # it warns about what is missing
url="$(sed -n 's/^subimago-server on \(.*\)\/ (layers and network)$/\1/p' "$T/server")"
curl -fsS "$url/guest/Image" | cmp - "$HOME/.subimago/Image"
greeting="$(cat "$HOME/.subimago/store/names/greeting.digest")"
curl -fsS "$url/layers" >"$T/layers"
grep -q "$greeting" "$T/layers"
curl -fsS "$url/blob/$greeting" | cmp - "$HOME/.subimago/store/$greeting"
curl -fsS -X POST -H "Origin: http://localhost:3000" -o /dev/null "$url/relay/v1/session"
if curl -fsS -X POST -H "Origin: https://app.example" -o /dev/null "$url/relay/v1/session"; then exit 1; fi
kill "$SERVER"
SERVER=

echo "== a download that is not the right one is refused"
mkdir "$T/bad"
cp "$D"/*.tar.gz "$D/install.sh" "$T/bad"
for f in "$T"/bad/*.tar.gz; do echo x >> "$f"; done
if SUBIMAGO_DOWNLOADS="file://$T/bad" SUBIMAGO_BIN="$T/none" sh "$T/bad/install.sh"; then exit 1; fi
[ ! -e "$T/none/subimago" ]
cp "$D"/subimago-[0-9]*.tar.gz "$T/bad" # only the server's is wrong now: nothing is installed either
if SUBIMAGO_DOWNLOADS="file://$T/bad" SUBIMAGO_BIN="$T/none" sh "$T/bad/install.sh" --server; then exit 1; fi
[ ! -e "$T/none/subimago" ]
if SUBIMAGO_DOWNLOADS="file://$D" SUBIMAGO_BIN="$T/none" sh "$D/install.sh" --sever; then exit 1; fi
[ ! -e "$T/none/subimago" ]
if subimago setup --from "$T/bad" --state "$T/other"; then exit 1; fi
[ ! -e "$T/other/Image" ]
echo "== all good"
