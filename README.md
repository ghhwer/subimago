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
- **Web page** with a terminal, running the machine in a Worker.
- **Layered filesystem**: an immutable base plus content-addressed diff layers, served
  over virtio-9p. File data streams in as the guest reads it, and a session's changes
  can be committed as a new layer. See [docs/STORAGE.md](docs/STORAGE.md).
- **Speed**: a block-cached interpreter and a WebAssembly JIT for the page. The CLI only interprets. See
  [docs/DESIGN.md](docs/DESIGN.md#execution-engine) for measurements and limits.
- **Python and Node** run unmodified from Alpine's packages, `npm` included: see the two example
  [recipes](#building-layers-from-a-recipe).
- **64-bit build** (memory64) for more than 4 GiB of guest RAM.
- **Side panels** while a machine runs (toggled from the right edge): what it has changed on disk, and live CPU time, JIT, cache, memory and disk streaming figures.
- **Networking** (opt-in): DHCP, DNS, outbound TCP and UDP, and ping through a relay, so `apk`, `wget`
  and HTTPS work. See [networking](#networking).

Not yet:

- No inbound connections and no traceroute.
- No speed limit: a machine runs as fast as it can.

## Getting started

You need Linux (the guest build scripts assume a Debian or Ubuntu host), Rust via
`rustup`, a host C compiler, Python 3 and Node (tested with 25).

```sh
rustup target add wasm32-unknown-unknown
rustup component add rust-src   # optional: enables the 64-bit wasm build

make serve       # http://127.0.0.1:8000, with networking
```

`make serve` builds whatever is missing (the first time it downloads about 200 MB and takes
10+ minutes), then runs the page and a network relay together until Ctrl-C. There is one
address to visit: the web server forwards `/relay/` to the relay. On the **Machine** view,
select what to boot (the Alpine userland, a busybox-only hello, or a state saved on one of them), then press
**Boot Linux**. The page finds the relay by itself and shows **services ok**. Clear the **relay**
field under **Boot options** to boot a guest with no network. The environment variable `PORT` changes the
page's port, and `RELAY_ARGS` passes options to the relay (see [networking](#networking)).

Everything the page offers to boot comes from the server (`GET /catalog`): kernels (`Image*` in
`image/cache/linux/`) and base layers. The page always boots them through
`initramfs-9p.cpio.gz`, which only mounts the layers.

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
make layer       # package the userland as a base layer
```

Downloads and build output go under `image/cache/`.

To boot in your terminal instead, run `make boot` (Ctrl-A x quits).

`subimago run` gives the guest one CPU core. `--cores N` gives it up to 16 that take turns
(repeatable, no faster); add `--processes` (Linux) to run each in a process of its own. In the page,
choose *cores* under Boot options or in New layer; they run at once where the browser can share memory
between Workers (localhost or https). See [docs/SMP.md](docs/SMP.md).

Memory and writable disk are `--mem MiB` and `--disk MiB`, and selectors in the same two places in the page.
2 GiB of memory and more uses the 64-bit module, which is slower and runs one core at a time.

`make help` lists every target.

### Networking

A guest has no network card unless you give it one. In the terminal, add `--net` to
`subimago run`; it uses this machine's sockets directly.

A browser cannot open sockets, so the page needs a relay. `make serve` runs one for you.
To use a relay somewhere else, put its URL in the page's **relay** field (under **Boot options**) before booting
(`make relay` runs one on its own, at http://127.0.0.1:8787).

Both the guest's gateway and the relay refuse loopback and private addresses by default.
To reach your LAN while developing, run `make serve RELAY_ARGS=--allow-private` and add `?netprivate` to the
page URL (`--net-allow-private` in the terminal). See [docs/RELAY.md](docs/RELAY.md).

UDP and `ping` are on by default. The person running the relay can turn them off:
`make serve RELAY_ARGS="--allow-udp false"`. The performance panel shows what goes through the relay.

A guest image built before networking existed needs `make linux layer` again.

### Building layers from a recipe

`subimago build` boots a base, runs a short Dockerfile-like recipe in the guest and saves what
changed as one new layer:

```sh
cargo build --release -p subimago-cli                # needs `make linux layer` first
target/release/subimago build recipes/example_python.recipe  # prints the new layer's digest
```

```
FROM alpine                     # alpine, hello or a digest, then any layers to stack on it
COPY hello.sh /usr/local/bin/   # from the recipe's directory; only before the first RUN
RUN apk add --no-cache python3  # stops at the first failure; `\` continues a line
TEMPLATE app.conf /etc/app.conf # a file that needs a key (see below); only at the end
```

Git ignores everything in `recipes/` that is not named `example_...`, so your own recipes stay private.

The layer goes into the page's store (`--store` to change it), so it appears on the **Machine**
view under its base. A recipe has networking unless you pass `--no-net`. There is no build cache:
every run does all the steps again. Two layers built separately on `alpine` cannot be stacked on
each other; to get both, put the first one's digest on the second recipe's `FROM` line.

The page does the same under **New layer**: choose what to build on, add files if you need any, and write
the commands one per line, for example `RUN apk add --no-cache python3`.

### Layers that need a key

A layer can hold a file with a placeholder, such as `key={{subimago:API_KEY}}`. Whoever runs the layer
supplies the value on their own machine; the store never sees it:

```sh
subimago layer build mylayer --store STORE --template etc/app.conf   # prints the digest, and "needs API_KEY"
API_KEY=... subimago run ... --layer DIGEST --param API_KEY          # or --param API_KEY=@file
```

A recipe does it with `TEMPLATE app.conf /etc/app.conf`. The file is added after the commands have run: building
needs no key, and the commands do not see the file. To run a program with its key, boot the finished layer.
`recipes/example_template.recipe` is a small one to start from.

In the page, make such a layer under **New layer**: write the file with its placeholder, press **Create
layer**, then **Select it in Machine**. The page asks for the value above **Boot Linux** and keeps it in
memory only.

Saving a session is refused if it would put the value in a layer.
See [docs/STORAGE.md](docs/STORAGE.md#template-layers).

### Page options

| URL parameter | Effect |
|---|---|
| `?wasm64` | use the 64-bit-memory module (guest RAM beyond 4 GiB) when the browser supports memory64; the default 32-bit one is 12-20% faster |
| `?nojit` | interpret everything |
| `?netprivate` | let the guest ask the relay for private addresses |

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
| `crates/cli` | native runner and layer builder |
| `crates/net` | the guest's gateway (DHCP, DNS, TCP) and the relay wire format |
| `crates/relay` | network relay service |
| `sdk/` | the JavaScript SDK: machines in a Worker, the layer store client, the emulator's wrapper and wasm modules |
| `web/` | the page, which is built on the SDK |
| `scripts/` | guest image builds and the dev server |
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

The vendored [xterm.js](web/vendor/xterm) is MIT licensed by its own authors. The
guest images you build contain third-party software, such as the Linux kernel and
BusyBox (both GPL-2.0), which keeps its own licenses.
