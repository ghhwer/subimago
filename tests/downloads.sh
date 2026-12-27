#!/usr/bin/env bash
# Use the downloads the way someone does who has nothing else: install, set up, build a layer, run it, serve it.
# Everything goes into a new home, in a temporary folder. Usage: tests/downloads.sh [DIR], the folder with the downloads
set -euo pipefail
D="$(cd "${1:-$(dirname "$0")/../image/cache/downloads}" && pwd)"
T="$(mktemp -d)"
SERVER=
trap 'if [ -n "$SERVER" ]; then kill "$SERVER" 2>/dev/null || true; fi; rm -rf "$T"' EXIT
export HOME="$T/home" PATH="$T/home/.local/bin:$PATH"
unset SUBIMAGO_KERNELS SUBIMAGO_STORE XDG_CONFIG_HOME
mkdir -p "$HOME" "$T/project"
cd "$T/project"

echo "== install"
SUBIMAGO_DOWNLOADS="file://$D" sh "$D/install.sh"
[ "$(command -v subimago)" = "$HOME/.local/bin/subimago" ]
subimago --version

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

echo "== serve it"
echo "<p>hi" > index.html
subimago serve --port 0 > "$T/served" 2>/dev/null &
SERVER=$!
for _ in $(seq 50); do grep -q http "$T/served" && break; sleep 0.1; done
URL="$(grep -o 'http://[0-9.:]*' "$T/served")"
[ "$(curl -fsS "$URL/")" = "<p>hi" ]
curl -fsS "$URL/layers" | grep -q '"greeting"'
curl -fsS "$URL/guest/Image" | cmp - "$HOME/.subimago/Image"

echo "== a download that is not the right one is refused"
mkdir "$T/bad"
cp "$D"/*.tar.gz "$D/install.sh" "$T/bad"
for f in "$T"/bad/*.tar.gz; do echo x >> "$f"; done
if SUBIMAGO_DOWNLOADS="file://$T/bad" SUBIMAGO_BIN="$T/none" sh "$T/bad/install.sh"; then exit 1; fi
[ ! -e "$T/none/subimago" ]
if subimago setup --from "$T/bad" --kernels "$T/other"; then exit 1; fi
[ ! -e "$T/other/Image" ]
echo "== all good"
