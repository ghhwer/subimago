# Subimago

An ephemeral Linux that boots inside WebAssembly, does real work, and is gone.

## The name

Mayflies are the only insects that grow wings **twice**. The first winged stage — the
*subimago* — is unique to the order Ephemeroptera: it can fly, but it moults one final
time before reaching its adult form. Both winged stages are short-lived.

That's the shape of this project. A machine that gets all the way to being genuinely
useful, and then evaporates.

## What it is

A RISC-V (RV64GC) emulator written in Rust, with its own CPU core, that boots an
unpatched Linux 6.12 with an Alpine userland. It runs in a browser tab, under Node,
or natively in a terminal.

## Status

Working:

- **Linux boots to a busybox shell**, natively and in WebAssembly (about 5 seconds in
  wasm on the development machine).
- **Web page** with a terminal, running the machine in a Worker.
- **Layered filesystem**: an immutable base plus content-addressed diff layers, served
  over virtio-9p. File data streams in as the guest reads it, and a session's changes
  can be committed as a new layer. See [docs/STORAGE.md](docs/STORAGE.md).
- **Speed**: a block-cached interpreter and a WebAssembly JIT. See
  [docs/DESIGN.md](docs/DESIGN.md#execution-engine) for measurements and limits.
- **64-bit build** (memory64) for more than 4 GiB of guest RAM.
- **Machine panel**: live CPU time, JIT, cache, memory and disk streaming figures.

Not yet:

- **No networking in the guest.** The relay service and its JavaScript client exist
  ([docs/RELAY.md](docs/RELAY.md)), but the guest has no network card yet. That is the
  next phase.
- No snapshot and restore of a running machine.
- One CPU core. Python and Node inside the guest are still goals.
- No machine size controls on the page: it always boots with 256 MiB and runs as fast as
  it can.

## Getting started

You need Linux (the guest build scripts assume a Debian or Ubuntu host), Rust via
`rustup`, a host C compiler, Python 3 and Node (tested with 25).

```sh
rustup target add wasm32-unknown-unknown
rustup component add rust-src   # optional: enables the 64-bit wasm build

make fetch-isa   # RISC-V GCC (~430 MB) and the official ISA tests
make linux       # kernel and Alpine userland (~150 MB download, 10+ minutes)
make layer       # package the userland as a base layer
make serve       # http://127.0.0.1:8000
```

Then press **Boot Linux**. Downloads and build output go under `image/cache/`.

To boot in your terminal instead, run `make boot` (Ctrl-A x quits).

`make help` lists every target.

### Page options

| URL parameter | Effect |
|---|---|
| `?wasm32` | use the 32-bit module even if the browser supports memory64 |
| `?nojit` | interpret everything |

## Tests

```sh
make test
```

Tests that need something you haven't built are skipped, not failed, so read the skip
count. For full coverage run `make fetch-isa baremetal linux layer` first, and
`npm i --no-save jsdom` for the page tests.

## Layout

| Path | Contents |
|---|---|
| `crates/core` | RV64 hart: decoder, FPU, MMU, block cache, JIT |
| `crates/machine` | RAM, interrupt controllers, UART, virtio, firmware calls, device tree |
| `crates/vfs` | layered content-addressed filesystem and 9P server |
| `crates/web` | the WebAssembly interface |
| `crates/cli` | native runner and layer builder |
| `crates/relay` | network relay service |
| `web/` | the page, its Worker and the JavaScript wrapper |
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

TBD.
