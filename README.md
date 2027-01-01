# Subimago

An ephemeral Linux that boots inside WebAssembly, does real work, and is gone.

## The name

Mayflies are the only insects that grow wings **twice**. The first winged stage — the
*subimago* — is unique to the order Ephemeroptera: it can fly, but it moults one final
time before reaching its adult form. Both winged stages are short-lived.

That's the shape of this project. A machine that gets all the way to being genuinely
useful, and then evaporates.

## What it is

An ARM64 (AArch64) emulator written in Rust, with its own CPU core, that boots an
unpatched Linux 6.12 with an Alpine userland. It runs in a browser tab, under Node,
or natively in a terminal.

## Status

Working:

- **Linux boots to a busybox shell**, natively and in WebAssembly (about 2 seconds in
  wasm on the development machine).
- **Web page** with as many terminals as you open, running the machine in a Worker.
- **Commands, terminals and files from outside**: the page and the [SDK](#the-sdk) run programs in a machine and read and
  write its files, without going through its console.
- **Layered filesystem**: an immutable base plus content-addressed diff layers, served
  over virtio-9p. File data streams in as the guest reads it, and a session's changes
  can be committed as a new layer in the terminal. See [docs/STORAGE.md](docs/STORAGE.md).
- **Speed**: a block-cached interpreter and a WebAssembly JIT for the page. The CLI only interprets. See
  [docs/DESIGN.md](docs/DESIGN.md#execution-engine) for measurements and limits.
- **Python and Node** run unmodified from Alpine's packages, `npm` included: see the two example
  [recipes](#building-layers-from-a-recipe).
- **64-bit build** (memory64) for more than 4 GiB of guest RAM.
- **Side panels** while a machine runs (toggled from the right edge): what it has changed on disk, and live CPU time, JIT, cache, memory and disk streaming figures.
- **Networking** (opt-in): DHCP, DNS, outbound TCP and UDP, and ping, in a browser through a server, so `apk`, `wget`
  and HTTPS work. See [networking](#networking).

Not yet:

- No inbound connections and no traceroute.
- No speed limit: a machine runs as fast as it can.

## Getting started

```mermaid
flowchart LR
  recipe["A recipe"] -- "subimago build" --> layer["A layer"]
  layer -- "subimago run" --> terminal["Linux in your terminal"]
  layer -- "subimago push" --> release["A release on your server"]
  release -- "the SDK" --> page["Linux in your web page"]
```

On Linux and macOS, without this repository or a compiler:

```sh
curl -fsSL https://github.com/ghhwer/subimago/releases/latest/download/install.sh | sh
subimago init my-app && cd my-app    # a project
subimago run alpine                  # gets the Linux kernel and the Alpine base, and boots
```

Or [build it from source](docs/GETTING-STARTED.md#from-source).

| Page | Answers |
|---|---|
| [Getting started](docs/GETTING-STARTED.md) | how do I get from nothing to a layer of my own that runs? |
| [Concepts](docs/CONCEPTS.md) | what are a kernel, a layer, a base, a recipe and a release? |
| [Make a release](docs/RELEASES.md) | how do my layers get into a web app? |
| [Run a server](docs/SERVER.md) | how do I install and run what web apps get their machines from? |
| [Services](docs/SERVICES.md) | what must I run, what does it see, and what if it is down? |

How it works inside: [DESIGN](docs/DESIGN.md), [STORAGE](docs/STORAGE.md), [RELAY](docs/RELAY.md) and [SMP](docs/SMP.md).

### The page, from source

You need Linux (the guest build scripts assume a Debian or Ubuntu host), Rust via
`rustup`, a host C compiler, Python 3 and Node (tested with 25).

```sh
rustup target add wasm32-unknown-unknown aarch64-unknown-linux-musl
rustup component add rust-src   # the wasm modules build the standard library from source

make serve       # http://127.0.0.1:8000, with networking
```

`make serve` builds whatever is missing (the first time it downloads about 200 MB and takes
10+ minutes), then runs two programs until Ctrl-C: the demo app of [`examples/demo`](examples/demo), at the address above, and
a [`subimago-server`](#a-server-for-your-web-app) for it, to which it pushes a release with Alpine. On the **Machine** view,
select a release, then press
**Boot Linux**. The script says how to push one of your own projects to it. The page shows **services ok** when the server gives it all it needs. The demo's machines have a network; turn it
off under **Boot options**.

The page shows the boot on the machine's console and then opens a terminal. **+** opens more, and closing one ends
what runs in it. **Console**, on the right, goes back to the serial console, which has a shell of its own: leaving that one
powers the machine off. The environment variable `PORT` changes the
page's port, `SERVER_PORT` the server's, and `SERVER_ARGS` passes options to the server (see [networking](#networking)).

Everything the page offers to boot comes from the server, as whole releases. It only reads: layers are made, named and removed in a project, with
the command line.

### The standalone initramfs (testing and development)

`make linux` also builds `image/cache/linux/initramfs.cpio.gz`: the whole Alpine userland in RAM,
with no layers and no commit. It is left from before the layered filesystem, and the web page does
not offer it. It is still used by:

- `make boot`, to boot in your terminal;
- `tests/web-wasm.test.mjs` and the JIT lock-step test (`tests/jit.test.mjs`), which boot Linux
  without the filesystem involved, so a failure points at the CPU or the JIT.

The guest builds can also be run on their own:

```sh
make linux       # cross compiler, kernel and Alpine userland (~200 MB download, 10+ minutes)
make layer       # make the bases of it, and the initramfs that mounts layers
```

What builds them is in [`kernel-and-bases/`](kernel-and-bases), with a folder for each. Downloads and build output go under `image/cache/`.

To boot in your terminal instead, run `make boot` (Ctrl-A x quits).

### The command line

The command line works on this computer. It builds, keeps and runs layers in a folder here, with no server running. Only `subimago push` sends anything:
[a release](docs/RELEASES.md). `subimago layer help` lists what it can do with them.

```sh
eval "$(make alias)"                       # in this repository: builds it, and calls it `subimago` in this shell only
subimago run alpine --net                  # boot in the terminal; Ctrl-A x quits
subimago build recipes/example_python.recipe --name python
subimago run python --mem 1024 --net
subimago layer list                        # the layers on this computer
```

A layer goes by its name, its digest or the first characters of that. Names are `names/NAME.digest` files in the
project's store. `subimago help` lists every option.

`subimago init` starts a project. It writes a `subimago.toml`, which also counts in the directories below it:

```toml
[project]
name = "acme/python"
version = "0.1.0"
state = "build/subimago"       # the folder with the kernel, and with the layers in `store`; relative to this file

[build]                        # what a recipe's BUILD line does not say
memory = 1024
cores = 4
```

Without `state` they are in `.subimago`, next to the file. That folder has a `.gitignore` that ignores all of it.

The kernel and the bases are downloaded when they are first used: by `run`, by `build` for the recipe's `FROM`, or by `push`. `subimago.lock` then has
their versions and checksums, and only of those that the project uses. Put both files in git. After a clone the same ones are used, and `subimago sync`
gets them all at once. They never change by themselves. `subimago sync --upgrade` goes to those that your version of Subimago was released with.
Before one in the lock file is used, it is checked: the kernel and its initramfs are compared with the files in the archive that the lock file
names, and a base by the digest of its layer. A command stops if they were changed, or built here: `subimago sync --force` puts the locked ones
back. What you built yourself is used as it is where the lock file has no entry for it, and everything in a folder given with `--state`.
To choose, write `alpine:3.25.1` instead of `alpine`, and `kernel = "6.12.122-1"` in `[project]`. All versions are in one [release on GitHub](https://github.com/ghhwer/subimago/releases/tag/kernel-and-bases).

To try a build that is not public, put its downloads in a folder or on a web server, as they are at GitHub: a folder for the programs, such as `v0.1.0`,
and `kernel-and-bases`. Say where that is, and the installer and the command line use it instead of GitHub, and still check every checksum.
Only use a place you trust: for the programs, and for a kernel or base whose checksum is neither in `subimago.lock` nor known to your version of Subimago,
the checksum comes from that place too.

```sh
export SUBIMAGO_DOWNLOADS="$HOME/downloads"          # or http://192.168.1.10:8000
sh "$SUBIMAGO_DOWNLOADS/v0.1.0/install.sh"           # or curl -fsSL "$SUBIMAGO_DOWNLOADS/v0.1.0/install.sh" | sh
subimago init my-app
```

To change from one build to another, run the old one's `uninstall.sh` and then the new one's `install.sh`. It removes the programs and the downloads that were
kept, and leaves your projects, your settings and the server's folder.

This repository has a `subimago.toml` too, with `image/cache/linux`.
`~/.config/subimago/config.toml` can have a `[build]` and a `remote` for all projects.

`subimago config set build.cores 4` writes a setting (`--user` for all projects) and `subimago config show` tells where each comes
from. `--state DIR` wins over the environment (`SUBIMAGO_STATE`), which wins over the files.

A project with several layers lists their recipes there too:

```toml
[layers]
python = "recipes/python.recipe"
tools = "recipes/tools.recipe"    # begins with FROM python
```

`subimago build` then makes them all, each after what it starts from, and names them. `subimago build tools` makes that one and
what it starts from.

A build does only what has changed: it goes on from the last command that is the same as before, with the same files copied and
the same layers underneath. It cannot tell that a download has a newer version: `--force` does everything again. What a command leaves
in `/tmp` is not kept for the next build, so clean up and use such files in the same `RUN`.

`subimago run` gives the guest one CPU core. `--cores N` gives it up to 16, each in a process of its
own. In the page, choose *cores* under Boot options: each runs in a Worker. See [docs/SMP.md](docs/SMP.md).

Memory and writable disk are `--mem MiB` and `--disk MiB`, and selectors in the same place in the page.
2 GiB of memory and more uses the 64-bit module, which is slower.

`make help` lists every target.

### Networking

A guest has no network card unless you give it one. In the terminal, add `--net` to
`subimago run`; it uses this machine's sockets directly.

A browser cannot open sockets, so in a web app the network comes from [`subimago-server`](#a-server-for-your-web-app), and a machine has
one only if the app asks for it (`network: true` in the SDK).

Both the guest's gateway and the server refuse loopback and private addresses by default.
To reach your LAN while developing, run `make serve SERVER_ARGS=--allow-private` and add `?netprivate` to the
page URL (`--net-allow-private` in the terminal). See [docs/RELAY.md](docs/RELAY.md).

UDP and `ping` are on by default. The person running the server can turn them off:
`make serve SERVER_ARGS="--allow-udp false"`. The performance panel shows what goes through it.

An Alpine base built before networking existed needs `make linux layer` again.

### A server for your web app

**To serve Subimago in a web application you need `subimago-server`, for both the network and the releases.** It is a program of its own, installed by
itself, on a server or on your computer. Your app itself comes from wherever you host it.

```sh
curl -fsSL https://github.com/ghhwer/subimago/releases/latest/download/install.sh | sh -s -- --server
subimago-server init                                # its folder, and the token for `subimago push`
subimago-server serve                               # for pages on this computer
subimago-server serve --app https://app.example     # for a web app of yours
```

To build it yourself, run `cargo build --release -p subimago-server` in this repository.

Any web app may read the releases; only the apps you name may use the network, and only who has the token may push. [Run a server](docs/SERVER.md) has the
rest, also what to do before others can reach it.

### The SDK

`sdk/index.js` is what the demo is built on, and all that an app needs besides a server. The [downloads](https://github.com/ghhwer/subimago/releases/latest)
have it as `subimago-sdk-VERSION.tar.gz`, with the wasm modules: unpack it where your web server finds it, here as `/sdk`.

**Your page must be cross-origin isolated**, whatever the number of cores: send it with
`Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`, over https or from localhost.
Without that `boot()` fails with an error that says what is missing, and `pageProblem()` says it beforehand. The headers are for the whole page:
it can then load things from other sites only if those allow it, and loses touch with pop-ups of other sites, such as for signing in.

```js
import { Machine, Remote } from '/sdk/index.js';

const remote = new Remote('http://127.0.0.1:8787');
const release = await remote.release('acme/python'); // the newest version; or acme/python@0.1.0, or acme/python@dev
const machine = await Machine.boot({ release, network: true }); // no network if left out
await machine.writeFile('/root/data.txt', 'b\na\n');
const { stdout, stderr, exitCode } = await machine.exec('sort data.txt', { timeoutMs: 10_000 });

const clock = machine.spawn(['sh', '-c', 'while sleep 1; do date; done']); // stdout and stderr as they come
const terminal = machine.terminal({ cols: 80, rows: 24 });                 // for xterm.js; there can be several
machine.stop();
```

Commands run as root in root's home folder unless told otherwise, and may be asked for right after `boot()`. The comments in
`sdk/machine.js` describe every call. `remote.releases()` lists what the server has, `release.secrets` names the
values that `boot({ secrets })` needs, and `release.keep()` keeps a copy in the browser. See [docs/DESIGN.md](docs/DESIGN.md#commands-terminals-and-files).

### Building layers from a recipe

`subimago build` boots a base, runs a short Dockerfile-like recipe in the guest and saves what
changed as one new layer:

```sh
subimago build recipes/example_python.recipe --name python  # prints the new layer's digest
```

```
FROM alpine                     # alpine, alpine:3.25.1, hello, or a layer by name or digest
BUILD memory=1024 cores=4       # the machine that builds (see below); optional
COPY hello.sh /usr/local/bin/   # from the recipe's directory; only before the first RUN
RUN apk add --no-cache python3  # stops at the first failure; `\` continues a line
TEMPLATE app.conf /etc/app.conf # a file that needs a key (see below); only at the end
```

Git ignores everything in `recipes/` that is not named `example_...`, so your own recipes stay private.

`BUILD` sets the machine the commands run in: `memory` (512 MiB unless set), `disk`, how much they may write (1024 MiB), `cores`
(1; on Linux they run at the same time) and `timeout`, the seconds each command may take (1800). It does not affect whoever boots the layer.
More cores help commands that do several things at once, such as `make -j`; a package install is no faster.
`--mem`, `--disk`, `--cores` and `--timeout` win over it.

The layer goes into the project's store and stays there until you [release](docs/RELEASES.md) it. A recipe has networking unless you pass `--no-net`. Two layers built separately
on `alpine` cannot be stacked on each other; to get both, begin the second recipe with `FROM` and the first one's name.

### Layers that need a key

A layer can hold a file with a placeholder, such as `key={{subimago:API_KEY}}`. Whoever runs the layer
supplies the value on their own machine; the store never sees it:

```sh
subimago layer build mylayer --template etc/app.conf   # prints the digest, and "needs API_KEY"
API_KEY=... subimago run DIGEST --param API_KEY        # or --param API_KEY=@file
```

A recipe does it with `TEMPLATE app.conf /etc/app.conf`. The file is added after the commands have run: building
needs no key, and the commands do not see the file. To run a program with its key, boot the finished layer.
`recipes/example_template.recipe` is a small one to start from.

In the page, select a release with such a layer: it asks for the value above **Boot Linux** and keeps it in
memory unless you save it.

Saving a session is refused if it would put the value in a layer.
See [docs/STORAGE.md](docs/STORAGE.md#template-layers).

### Page options

| URL parameter | Effect |
|---|---|
| `?wasm64` | use the 64-bit-memory module (guest RAM beyond 4 GiB) when the browser supports memory64; the default 32-bit one is 12-20% faster |
| `?nojit` | interpret everything |
| `?netprivate` | let the guest ask for private addresses; the server needs `--allow-private` as well |

## Tests

```sh
make test
```

Tests that need something you haven't built are skipped, not failed, so read the skip
count. For full coverage run `make programs linux layer` first, and
`npm i --no-save jsdom fake-indexeddb` for the page tests.

## Layout

| Path | Contents |
|---|---|
| `crates/core` | AArch64 processor: decoder, FP and SIMD, MMU, block cache, wasm JIT |
| `crates/machine` | RAM, interrupt controller, timer, UART, virtio, firmware calls, device tree |
| `crates/vfs` | layered content-addressed filesystem and 9P server |
| `crates/web` | the WebAssembly interface |
| `crates/cli` | the command line: runs machines and builds layers |
| `crates/agent` | runs in the guest: starts commands and terminals and handles files for the host |
| `crates/net` | the guest's gateway (DHCP, DNS, TCP) and the wire format of a browser's network |
| `crates/store` | a project's layers, and the format of a release: what the command line and the server share |
| `crates/server` | `subimago-server`: keeps releases, and gives web apps those and a network |
| `sdk/` | the JavaScript SDK: machines in a Worker, the client of a server, the emulator's wrapper and wasm modules |
| `examples/demo` | the demo app, which is built on the SDK |
| [`kernel-and-bases/`](kernel-and-bases) | what builds the kernel and the bases, and the manifest of their versions |
| `scripts/` | builds of the downloads, and the installer |
| `tests/` | bare-metal programs and Node tests |

## Design goals

- **Boot fast enough to feel disposable.** If spinning one up isn't cheaper than thinking
  about whether you should, the ephemerality is a gimmick.
- **Real software support.** The measure of success is running an ordinary program that
  was never built with Subimago in mind, without patching it first.
- **Hermetic.** A guest that can't reach the host can't damage it. The sandbox is the
  security boundary, and it's the whole boundary.
- **Cheap at scale.** One is convenient. A thousand simultaneously should still be
  reasonable.
- **Sized to the job.** Whoever starts a machine should choose its memory, its number of
  CPU cores and a ceiling on its speed (MIPS). Not all there yet: see
  [machine size](docs/DESIGN.md#machine-size-and-limits).

## Non-goals

- Being a general-purpose desktop, a gaming platform, or a place to keep your data.
- Persistence as a first-class feature. Durable state is opt-in, and stays opt-in.
- Reimplementing the Linux ecosystem. Subimago runs existing software; it doesn't ask
  that software to change.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this project by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.

Each download of the kernel and the bases has the license texts in it and the complete source next to it. The vendored [xterm.js](examples/demo/vendor/xterm) is MIT licensed by its own authors. The
kernels and base layers you build contain third-party software, such as the Linux kernel and
BusyBox (both GPL-2.0), which keeps its own licenses.
