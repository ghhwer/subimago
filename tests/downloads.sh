#!/usr/bin/env bash
# Use the downloads the way someone does who has nothing else: install, start a project, build a layer, run it, release it to a server.
# Everything goes into a new home, in a temporary folder. Usage: tests/downloads.sh [DIR], the folder with the downloads. `make test-install`
# makes some for this machine, and tries those.
set -euo pipefail
D="$(cd "${1:-$(dirname "$0")/../image/cache/test-downloads}" && pwd)"
T="$(mktemp -d)"
SERVER=
trap '[ -z "$SERVER" ] || kill "$SERVER" 2>/dev/null; rm -rf "$T"' EXIT
export HOME="$T/home" PATH="$T/home/.local/bin:$PATH"
unset SUBIMAGO_STATE SUBIMAGO_DOWNLOADS SUBIMAGO_PUSH_TOKEN SUBIMAGO_SERVER_DATA SUBIMAGO_NETWORK_TOKEN XDG_DATA_HOME SUBIMAGO_BIN XDG_CONFIG_HOME XDG_CACHE_HOME
mkdir -p "$HOME" "$T/project"
cd "$T/project"

echo "== install"
SUBIMAGO_DOWNLOADS="$D" sh "$D/install.sh"
[ "$(command -v subimago)" = "$HOME/.local/bin/subimago" ]
subimago --version
[ ! -e "$HOME/.local/bin/subimago-server" ] # a program of its own

echo "== start a project"
for command in "run alpine" "build" "layer list" "config set build.cores 2" "sync"; do
  # shellcheck disable=SC2086 # several words
  if subimago $command </dev/null 2>"$T/err"; then echo "$command worked without a project" >&2; exit 1; fi
  grep "subimago init" "$T/err"
done
[ -z "$(ls -A)" ]
SUBIMAGO_DOWNLOADS=/nowhere subimago init --from "$D" # what is given on the command line wins
[ -s .subimago/Image ]
subimago sync --from /nowhere | grep "were already in"
if subimago init --from "$D" 2>"$T/err"; then exit 1; fi
grep "subimago sync" "$T/err"
git init -q .
[ "$(git status --porcelain | tr '\n' ' ')" = "?? subimago.lock ?? subimago.toml " ] # and nothing of .subimago
cp subimago.lock "$T/lock"
rm -r .subimago
echo "== a project that was cloned has no kernel and no layers yet"
mkdir sub
for command in "run alpine" "build" "layer list" "layer build sub" "layer prune --builds"; do
  # shellcheck disable=SC2086 # several words
  if subimago $command </dev/null 2>"$T/err"; then echo "$command worked without a kernel" >&2; exit 1; fi
  grep "subimago sync" "$T/err"
done
[ ! -e .subimago ]
(cd sub && subimago sync --from /nowhere) # the download was kept, and the project is the one above
rmdir sub
[ "$(git status --porcelain | tr '\n' ' ')" = "?? subimago.lock ?? subimago.toml " ]
cmp subimago.lock "$T/lock"
sed -i.bak 's/^archive = "./&0/; s/^\(archive = ".\{64\}\)./\1/' subimago.lock
if subimago sync --from "$D" 2>"$T/err"; then echo "another checksum was accepted" >&2; exit 1; fi
grep "from git" "$T/err"
mv subimago.lock.bak subimago.lock
[ ! -e "$HOME/.subimago" ]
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

echo "== another project has layers of its own"
subimago init "$T/other" --name acme/other --from /nowhere
(cd "$T/other" && subimago run alpine --until "userspace is up" --fast-forward </dev/null && if subimago layer show greeting; then exit 1; fi)

echo "== a server, installed by itself, gets a release"
SUBIMAGO_DOWNLOADS="file://$D" SUBIMAGO_BIN="$T/server-bin" sh -s -- --server < "$D/install.sh"
[ "$(ls "$T/server-bin")" = subimago-server ]
server="$T/server-bin/subimago-server"
if "$server" serve 2>"$T/err"; then exit 1; fi
grep "subimago-server init" "$T/err"
SUBIMAGO_PUSH_TOKEN="$("$server" init)"
export SUBIMAGO_PUSH_TOKEN
[ -s "$HOME/.local/share/subimago-server/server.toml" ]
"$server" serve --listen 127.0.0.1:0 >"$T/server" 2>"$T/err" &
SERVER=$!
for _ in $(seq 50); do ! grep -q "^subimago-server on" "$T/server" || break; sleep 0.1; done
cat "$T/server" "$T/err"
[ ! -s "$T/err" ]
url="$(sed -n 's/^subimago-server on \(.*\)\/ (releases and network)$/\1/p' "$T/server")"
sed -i.bak 's|^name = .*|name = "acme/greeter"|' subimago.toml
printf '\n[layers]\ngreeting = "hello.recipe"\n\n[release]\nlayer = "greeting"\n\n[releases."acme/plain"]\nlayer = "alpine"\nversion = "2.0.0"\n' >> subimago.toml
subimago remote set "$url"
subimago push
"$server" list | grep "^acme/greeter@0.1.0 "
"$server" list | grep "^acme/plain@2.0.0 "
curl -fsS "$url/releases/acme/greeter" >"$T/release"
greeting="$(cat .subimago/store/names/greeting.digest)"
grep -x "layer $greeting" "$T/release"
curl -fsS "$url/blob/$(sed -n 's/^kernel \(.*\) .*/\1/p' "$T/release")" | cmp - .subimago/Image
curl -fsS "$url/blob/$greeting" | cmp - ".subimago/store/$greeting"
if curl -fsS "$url/blob/$(cat .subimago/store/names/hello.digest)" -o /dev/null; then echo "a layer that was not released is there" >&2; exit 1; fi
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
if SUBIMAGO_DOWNLOADS="file://$T/bad" SUBIMAGO_BIN="$T/none" sh "$T/bad/install.sh" --server; then exit 1; fi
[ ! -e "$T/none/subimago-server" ]
if SUBIMAGO_DOWNLOADS="file://$D" SUBIMAGO_BIN="$T/none" sh "$D/install.sh" --sever; then exit 1; fi
[ ! -e "$T/none/subimago" ]
rm -r "$HOME/.cache/subimago"
if subimago init "$T/none" --from "$T/bad"; then exit 1; fi
if SUBIMAGO_DOWNLOADS="$T/bad" subimago init "$T/none"; then exit 1; fi
[ ! -e "$T/none" ]

echo "== one variable says where everything is"
SUBIMAGO_DOWNLOADS="file://$D" subimago init "$T/none"
[ -s "$T/none/.subimago/Image" ]

echo "== uninstall, and install again"
touch "$HOME/.local/bin/other"
sh "$D/uninstall.sh" | tee "$T/out"
grep "^kept $HOME/.local/share/subimago-server" "$T/out"
[ "$(ls "$HOME/.local/bin")" = other ]
[ ! -e "$HOME/.cache/subimago" ]
[ -s "$HOME/.local/share/subimago-server/server.toml" ] && [ -s "$T/none/.subimago/Image" ]
SUBIMAGO_BIN="$T/server-bin" sh "$D/uninstall.sh"
[ ! -e "$T/server-bin/subimago-server" ]
sh "$D/uninstall.sh" | grep "nothing to remove"
if sh "$D/uninstall.sh" --all; then exit 1; fi
SUBIMAGO_DOWNLOADS="$D" sh "$D/install.sh"
(cd "$T/none" && subimago layer show alpine)

if [ "$(uname -s)" = Linux ]; then
  if docker info >/dev/null 2>&1; then
    SUBIMAGO_DOWNLOADS="$D" sh "$D/install.sh" --server
    for image in debian:10-slim alpine:3.18; do
      echo "== $image: an old Linux, or one without glibc"
      docker run --rm -v "$HOME/.local/bin:/programs:ro" -v "$D:/downloads:ro" "$image" sh -ec '
        /programs/subimago-server --version
        /programs/subimago init /project --from /downloads
        cd /project
        /programs/subimago run alpine --fast-forward --until "userspace is up" </dev/null' >"$T/out" 2>&1 || { cat "$T/out"; exit 1; }
      grep "userspace is up" "$T/out"
    done
  else
    echo "note: skipped the programs on an old Linux (needs docker)"
  fi
fi
echo "== all good"
