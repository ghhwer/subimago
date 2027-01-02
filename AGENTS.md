# Working on Subimago

Read [README.md](README.md) for what this is, [docs/CONCEPTS.md](docs/CONCEPTS.md) for the words to use,
[docs/GETTING-STARTED.md](docs/GETTING-STARTED.md#from-source) for building it, and [docs/DESIGN.md](docs/DESIGN.md) for the
architecture and where things are. [docs/STORAGE.md](docs/STORAGE.md) and [docs/RELAY.md](docs/RELAY.md) are about the
filesystem and the relay.

## Commands

| Command | Use |
|---|---|
| `make check` | fast type-check (needs `rustup target add wasm32-unknown-unknown`) |
| `make test` | everything |
| `make test-rust` / `test-web` / `test-relay` / `test-threads` / `test-install` | one part |
| `make web` | rebuild the wasm modules the page serves |
| `make serve` | the [demo app](examples/demo/README.md) with a server of its own |
| `make bench` | time guest workloads in wasm (builds the Python and Node layers first) |

- `make help` lists all targets. What is in JavaScript, the tests and `make bench`, needs a recent Node: 25 works, and GitHub uses 26.
- `cargo build` and `make test-web` do **not** update `sdk/*.wasm`. Run `make web`
  before trying a change in the browser.
- `.github/workflows/tests.yml` tests and `downloads.yml` builds the programs and the SDK that are offered for download, for a version tag or by hand. Keep them apart: no
  tests in the second, no release builds in the first. The tests are one suite, `make test`, on every system; an ARM Mac only for a version tag.
- What builds the kernel and the bases is in `kernel-and-bases/`, a folder for each, with their versions in its `manifest.toml`. All versions are files of
  one release on GitHub, `kernel-and-bases`, which `kernel-and-bases.yml` adds to when run by hand ([the steps](kernel-and-bases/README.md)). A published
  version never changes: after a change to what is in one, raise its `version` and take out its `archive`. That includes the agent for the kernel, if old
  and new cannot talk. Build output stays in `image/cache`. "Image" is not a word for any of this: say kernel, base or layer.
- `make test-install` packs the programs for this machine and the SDK, and uses them as a new user would (`tests/downloads.sh`), from installing to
  uninstalling. A version is a tag `v` and the version in `crates/cli/Cargo.toml`, which `crates/server/Cargo.toml` shares.
- `crates/agent` runs in the guest: after a change to it, run `make layer`. Its own tests run on this machine.
- Keep builds free of compiler warnings, on native and on both wasm targets.
- The code is not `rustfmt`-clean. Don't run `make fmt`: it would bury your change
  in unrelated reformatting. Match the style around you.

## Tests can pass by skipping

Check the skip count before saying something is tested.
On GitHub (`.github/workflows/tests.yml`, for each pull request to `main`) a skip is a failure, so what a new test needs has to
be built there too.

| Needs | For |
|---|---|
| `make programs` | the instruction-set programs (interpreter and JIT) and the bare-metal machine tests; `make baremetal` builds only the latter |
| `make linux` | Linux boot, JIT lock-step, process and multi-core wasm tests |
| `make linux layer`, `rust-src`, the musl Rust target of this machine and Docker | installing (`make test-install`; the target and Docker on Linux only) |
| `make linux layer` | layered filesystem tests, the guest's network (`tests/net.test.mjs`), and commands, terminals and files in a real guest (`tests/guest.test.mjs`) |
| `rustup target add aarch64-unknown-linux-musl` | building the guest's agent (`make layer`) |
| `make web` and `npm i --no-save jsdom fake-indexeddb` | page tests (`tests/page.test.mjs`) |
| `rustup component add rust-src` | the wasm modules, and so every wasm test |

The page tests stub the Worker and the terminal. A change to the page's looks or to
`sdk/worker.js` still needs a real browser.

## Rules that are easy to break

**CPU**

- The interpreter is the reference. The JIT must behave exactly like it, including instruction counts, faults and
  interrupt timing.
- After any change to `cpu.rs`, `jit.rs`, `jit_simd.rs`, `mem.rs` or exception handling, run `tests/jit.test.mjs` (lock-step
  Linux boot with and without the JIT) on **both** wasm targets (`WASM_TARGET=wasm64-unknown-unknown`), and
  `tests/programs.test.mjs` (instruction-set programs, compiled).
- The JIT exists in wasm only, so native `cargo test` covers the interpreter; the Node tests cover the JIT.
- Compiled code reads the processor's state, the TLB and the jump cache by memory offset. Those structures are `repr(C)` for
  that reason.
- Several cores run at the same time: natively processes (Linux, macOS), in wasm Workers, never threads or turns. What processes share must live in the shared mapping
  (`crates/machine/src/share.rs`).

**Wasm and JavaScript**

- `sdk/index.js` is the public API. `examples/demo` imports that and nothing else of `sdk/`, and `sdk/` imports nothing of it;
  there is a test. If the page needs something that is not there, add it to the SDK.
- No URL in `sdk/` may be relative to the page: use `import.meta.url` or an option. The worker's own base is `/sdk/`.
- Releases and the network come from another address than the page (`subimago-server`). What it sends needs CORS.
- Layers, stacks and kernels are not in the public API: an app names a release. Don't bring them back for the demo's sake.
- The emulator module depends on nothing: all it imports is its memory, which is shared, and a clock, and `sdk/emulator.js` gives
  it both. Keep it that way; there is a test. Build the modules with `make wasm-modules`: a plain `cargo build` for wasm makes
  one the SDK cannot load.
- The same Rust builds for wasm32 and wasm64. Every integer crossing to JS is 64-bit
  (`sm_jit_ld` and `sm_jit_st` take a `u32` size, but only compiled code calls them).
  `sdk/emulator.js` converts.
- `sm_stats` in `crates/web/src/lib.rs` and `STAT_NAMES` in `sdk/emulator.js` must list
  the same values in the same order.

**Output**

- Both programs write through `crates/term`. Colours, symbols and progress are for a terminal only: piped or redirected, the text is plain,
  and scripts and tests read it. What a command does is in its `help.rs`.

**Safety**

- What the guest sends over vsock is untrusted, in the device and in `sdk/guest.js`. Only the host opens streams.
- `crates/agent/src/proto.rs` and `sdk/guest.js` must agree. Raise `VERSION` in both when old and new cannot talk.
- Commands never change what `subimago.lock` has, only add to it; `sync --upgrade` is what changes it.
- Layer manifests and chunks are untrusted input: verify digests and validate before
  use.
- The guest has no network unless a transport is explicitly provided.
- Only releases leave a project, by `subimago push`. `subimago-server` never opens a project's folder, and the command line never opens the
  server's: they share `crates/store/src/release.rs` and talk over HTTP. `sdk/remote.js` reads the same format: `tests/release.txt` is the example that both
  sides' tests read. Another format needs another number in its first line.
- Whoever may read releases may not, for that alone, use the network (`Apps` in `crates/server/src/lib.rs`) or push (`only_with_token` in
  `crates/server/src/releases.rs`). A pushed release is untrusted: the server checks all of it before anyone sees it.

**Documentation and comments**

- The README is the front page: what this is, how to try it, where to read on. Details go to `docs/`, in one place only; other pages link there.
- Say what the code cannot: why it is so, what was measured, what others count on, what breaks if it changes. Leave out what the code says itself, such as
  lists of options (`help.rs` has them), values, and what a line does. Leave out how it was before.
- Describe what works, not what is planned.

## Measuring speed

Measure before optimizing, and again after. `scripts/bench.mjs` compares several builds
(`--build old=a.wasm --build new=b.wasm --runs 3`). Single runs vary by about 10% on the
development machine, so compare several alternating runs of old and new builds.

## Commits

- Conventional Commits subjects: `feat:`, `fix:`, `perf:`, `docs:`, `chore:`.
- No `Co-Authored-By` or "Generated with" lines.
- Commit and push only when asked.
