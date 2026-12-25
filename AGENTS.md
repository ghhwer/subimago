# Working on Subimago

Read [README.md](README.md) for what this is and how to build it,
[docs/DESIGN.md](docs/DESIGN.md) for architecture and phases,
[docs/STORAGE.md](docs/STORAGE.md) and [docs/RELAY.md](docs/RELAY.md) for the
filesystem and the relay.

## Commands

| Command | Use |
|---|---|
| `make check` | fast type-check |
| `make test` | everything |
| `make test-rust` / `test-web` / `test-relay` / `test-threads` | one part |
| `make web` | rebuild the wasm modules the page serves |
| `make bench` | time guest workloads in wasm (builds the Python and Node layers first) |

- `cargo build` and `make test-web` do **not** update `web/*.wasm`. Run `make web`
  before trying a change in the browser.
- Keep builds free of compiler warnings, on native and on both wasm targets.
- The code is not `rustfmt`-clean. Don't run `make fmt`: it would bury your change
  in unrelated reformatting. Match the style around you.

## Tests can pass by skipping

Check the skip count before saying something is tested.

| Needs | For |
|---|---|
| `make fetch-isa` | official RISC-V ISA tests |
| `make baremetal` | machine tests, JIT loop test |
| `make linux` | Linux boot, JIT lock-step and threaded wasm tests |
| `make linux layer web` | guest networking test (`tests/net.test.mjs`) |
| `make layer` | layered filesystem tests |
| `npm i --no-save jsdom` | page tests (`tests/page.test.mjs`) |
| `rustup component add rust-src` | wasm64 and threaded wasm builds and tests |

The page tests stub the Worker and the terminal. A change to the page's looks or to
`web/worker.js` still needs a real browser.

## Rules that are easy to break

**CPU**

- `Cpu::step` is the reference interpreter. `Cpu::step_block` and the JIT must behave
  exactly like it, including instruction counts, faults and interrupt timing.
- After any change to `block.rs`, `jit.rs`, `mmu.rs` or trap handling, run
  `tests/jit.test.mjs` (lock-step Linux boot with and without the JIT) on **both** wasm
  targets (`WASM_TARGET=wasm64-unknown-unknown`), and the riscv-tests.
- There are two JITs: wasm (the browser) and native x86-64 on Linux (the CLI, `x64.rs`).
  Native `cargo test` covers the second one (`crates/machine/tests/jit_native.rs`, and the
  riscv-tests in JIT mode); the wasm one is covered only by the Node tests.
- Compiled code reads the TLB and `Jit` fields by memory offset. `Tlb` and `TlbEntry`
  are `repr(C)` for that reason.
- Blocks are keyed by physical address and are only dropped by `fence.i` and SBI
  fences.

**Wasm and JavaScript**

- The emulator module has no imports. Keep it that way; there is a test.
- The same Rust builds for wasm32 and wasm64. Every integer crossing to JS is 64-bit
  (`sm_jit_ld` and `sm_jit_st` take a `u32` size, but only compiled code calls them).
  `web/machine.js` converts.
- `sm_stats` in `crates/web/src/lib.rs` and `STAT_NAMES` in `web/machine.js` must list
  the same values in the same order.

**Safety**

- Layer manifests and chunks are untrusted input: verify digests and validate before
  use.
- The guest has no network unless a transport is explicitly provided.

## Measuring speed

Measure before optimizing, and again after. `scripts/bench.mjs` compares several builds
(`--build old=a.wasm --build new=b.wasm --runs 3`). Single runs vary by about 10% on the
development machine, so compare several alternating runs of old and new builds.

## Commits

- Conventional Commits subjects: `feat:`, `fix:`, `perf:`, `docs:`, `chore:`.
- No `Co-Authored-By` or "Generated with" lines.
- Commit and push only when asked.
