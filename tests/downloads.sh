#!/usr/bin/env bash
# Use the downloads the way someone does who has nothing else: install, start a project, build a layer, run it, release it to a server.
# Everything goes into a new home, in a temporary folder. Usage: tests/downloads.sh [DIR], the folder with the downloads. `make test-install`
# makes some for this machine, and tries those.
set -euo pipefail
D="$(cd "${1:-$(dirname "$0")/../image/cache/test-downloads}" && pwd)"
T="$(mktemp -d)"
SERVER=
V="$(basename "$D"/v*)" # the programs; next to it is kernel-and-bases, with all of those
trap '[ -z "$SERVER" ] || kill "$SERVER" 2>/dev/null; rm -rf "$T"' EXIT
export HOME="$T/home" PATH="$T/home/.local/bin:$PATH"
unset SUBIMAGO_STATE SUBIMAGO_DOWNLOADS SUBIMAGO_PUSH_TOKEN SUBIMAGO_SERVER_DATA SUBIMAGO_NETWORK_TOKEN XDG_DATA_HOME SUBIMAGO_BIN XDG_CONFIG_HOME XDG_CACHE_HOME
mkdir -p "$HOME" "$T/project"
cd "$T/project"

echo "== install"
SUBIMAGO_DOWNLOADS="$D" sh "$D/$V/install.sh"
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
export SUBIMAGO_DOWNLOADS=/nowhere
subimago init # downloads nothing
if subimago init 2>"$T/err"; then exit 1; fi
grep "subimago sync" "$T/err"
git init -q .
[ "$(git status --porcelain)" = "?? subimago.toml" ] # and nothing of .subimago
subimago layer list
if subimago run nothing 2>"$T/err"; then exit 1; fi
grep "no layer" "$T/err"

echo "== what is used is pulled, and locked"
if subimago run alpine 2>"$T/err"; then exit 1; fi
grep "/nowhere/kernel-and-bases/subimago-alpine-" "$T/err"
[ ! -e subimago.lock ]
export SUBIMAGO_DOWNLOADS="$D"
subimago run alpine --until "userspace is up" --fast-forward </dev/null
[ -s .subimago/Image ]
[ "$(grep -c "^\[" subimago.lock)" = 2 ] # the kernel and alpine
if grep hello subimago.lock; then exit 1; fi
cp subimago.lock "$T/lock"
export SUBIMAGO_DOWNLOADS=/nowhere
subimago sync
rm -r .subimago
echo "== a project that was cloned gets the same"
mkdir sub
(cd sub && subimago sync) # the downloads were kept, and the project is the one above
rmdir sub
[ -s .subimago/Image ]
[ "$(git status --porcelain | tr '\n' ' ')" = "?? subimago.lock ?? subimago.toml " ]
cmp subimago.lock "$T/lock"
sed -i.bak 's/^archive = "./&0/; s/^\(archive = ".\{64\}\)./\1/' subimago.lock
if subimago sync --from "$D" 2>"$T/err"; then echo "another checksum was accepted" >&2; exit 1; fi
grep "from git" "$T/err"
mv subimago.lock.bak subimago.lock
[ ! -e "$HOME/.subimago" ]
hello="$(basename "$D"/kernel-and-bases/subimago-hello-*.tar.gz .tar.gz)"
printf 'FROM hello:%s\nCOPY subimago.toml /\n' "${hello#subimago-hello-}" > other.recipe
SUBIMAGO_DOWNLOADS="$D" subimago build other.recipe
grep "^\[bases.\"hello:${hello#subimago-hello-}\"\]" subimago.lock
subimago layer show "hello:${hello#subimago-hello-}" --verify
subimago layer show alpine --verify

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
subimago init "$T/other" --name acme/other
(cd "$T/other" && subimago run alpine --until "userspace is up" --fast-forward </dev/null && if subimago layer show greeting; then exit 1; fi)

echo "== a server, installed by itself, gets a release"
SUBIMAGO_DOWNLOADS="file://$D" SUBIMAGO_BIN="$T/server-bin" sh -s -- --server < "$D/$V/install.sh"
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
if curl -fsS "$url/blob/$(cat .subimago/store/names/hello:*.digest)" -o /dev/null; then echo "a layer that was not released is there" >&2; exit 1; fi
curl -fsS -X POST -H "Origin: http://localhost:3000" -o /dev/null "$url/relay/v1/session"
if curl -fsS -X POST -H "Origin: https://app.example" -o /dev/null "$url/relay/v1/session"; then exit 1; fi

echo "== an app with the SDK gets it, too"
mkdir "$T/app"
tar -xzf "$D/$V"/subimago-sdk-*.tar.gz -C "$T/app" --strip-components=1
[ -s "$T/app/LICENSE-MIT" ] && [ -s "$T/app/licenses/rust/standard-library.html" ]
cat > "$T/app/try.mjs" <<'J'
import { readFileSync } from 'node:fs';
import { Machine, Remote } from './index.js';
import { Subimago } from './emulator.js';
const read = (name) => readFileSync(new URL(name, import.meta.url));
const release = await new Remote(process.argv[2]).release('acme/greeter');
if (release.version !== '0.1.0' || !Machine.boot) throw new Error('not the release');
for (const [name, bits] of [['subimago.wasm', 32], ['subimago64.wasm', 64]]) {
  const sm = (await Subimago.load(read(name))).create({ ramMib: 16 });
  if (sm.bits !== bits) throw new Error(`${name} has ${sm.bits} bits`);
}
for (const name of ['subimago-mt.wasm', 'subimago-mt64.wasm']) {
  const shared = WebAssembly.Module.imports(await WebAssembly.compile(read(name)));
  if (!shared.some((i) => i.kind === 'memory')) throw new Error(`${name} has a memory of its own`);
}
J
"${NODE:-node}" "$T/app/try.mjs" "$url"
kill "$SERVER"
SERVER=

echo "== a download that is not the right one is refused"
mkdir "$T/bad"
cp -R "$D/." "$T/bad"
for f in "$T"/bad/*/*.tar.gz; do echo x >> "$f"; done
if SUBIMAGO_DOWNLOADS="file://$T/bad" SUBIMAGO_BIN="$T/none" sh "$T/bad/$V/install.sh"; then exit 1; fi
[ ! -e "$T/none/subimago" ]
if SUBIMAGO_DOWNLOADS="file://$T/bad" SUBIMAGO_BIN="$T/none" sh "$T/bad/$V/install.sh" --server; then exit 1; fi
[ ! -e "$T/none/subimago-server" ]
if SUBIMAGO_DOWNLOADS="file://$D" SUBIMAGO_BIN="$T/none" sh "$D/$V/install.sh" --sever; then exit 1; fi
[ ! -e "$T/none/subimago" ]
rm -r "$HOME/.cache/subimago"
subimago init "$T/none"
if (cd "$T/none" && subimago sync --from "$T/bad"); then exit 1; fi
[ ! -e "$T/none/.subimago/Image" ] && [ ! -e "$T/none/subimago.lock" ]

echo "== one variable says where everything is"
(cd "$T/none" && SUBIMAGO_DOWNLOADS="file://$D" subimago run alpine --until "userspace is up" --fast-forward </dev/null)
[ -s "$T/none/.subimago/Image" ]

echo "== uninstall, and install again"
touch "$HOME/.local/bin/other"
sh "$D/$V/uninstall.sh" | tee "$T/out"
grep "^kept $HOME/.local/share/subimago-server" "$T/out"
[ "$(ls "$HOME/.local/bin")" = other ]
[ ! -e "$HOME/.cache/subimago" ]
[ -s "$HOME/.local/share/subimago-server/server.toml" ] && [ -s "$T/none/.subimago/Image" ]
SUBIMAGO_BIN="$T/server-bin" sh "$D/$V/uninstall.sh"
[ ! -e "$T/server-bin/subimago-server" ]
sh "$D/$V/uninstall.sh" | grep "nothing to remove"
if sh "$D/$V/uninstall.sh" --all; then exit 1; fi
SUBIMAGO_DOWNLOADS="$D" sh "$D/$V/install.sh"
(cd "$T/none" && subimago layer show alpine)

if [ "$(uname -s)" = Linux ]; then
  if docker info >/dev/null 2>&1; then
    SUBIMAGO_DOWNLOADS="$D" sh "$D/$V/install.sh" --server
    for image in debian:10-slim alpine:3.18; do
      echo "== $image: an old Linux, or one without glibc"
      docker run --rm -v "$HOME/.local/bin:/programs:ro" -v "$D:/downloads:ro" "$image" sh -ec '
        /programs/subimago-server --version
        export SUBIMAGO_DOWNLOADS=/downloads
        /programs/subimago init /project
        cd /project
        /programs/subimago run alpine --fast-forward --until "userspace is up" </dev/null' >"$T/out" 2>&1 || { cat "$T/out"; exit 1; }
      grep "userspace is up" "$T/out"
    done
  else
    echo "note: skipped the programs on an old Linux (needs docker)"
  fi
fi
echo "== all good"
