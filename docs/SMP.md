# Several cores

The guest can have up to 16 cores (`--cores N`, `cores` in the JavaScript API). There are two ways to run them; both use
the same device tree, PSCI calls and per-core timers, so the same kernel image runs either way.

| | Taking turns (default) | At once (`--processes` in the CLI, Workers in the page) |
|---|---|---|
| Cores run | one after another on the emulator's thread, `quantum` instructions each (4096) | each in its own host process or Worker |
| Deterministic | with `fast_forward`: same input, same run, same instruction counts | no |
| Guest time | the host's clock; with `fast_forward`, instructions retired: a round of turns lasts as long as its longest turn | the host's clock |
| Host speed-up | none (the same work, in slices) | up to the number of host cores |
| Works in | the browser (wasm32 and wasm64), CLI | CLI on Linux; the page, where memory can be shared (see below); wasm under Node (`scripts/threads-wasm.mjs`) |
| Tests | `tests/jit.test.mjs` boots 4 cores in lock step with and without the JIT | an atomics test and Linux on 4 processes (`crates/machine/tests`), Linux on 4 Workers (`make test-threads`) |

## Taking turns

`Machine` keeps the running core in `cpu` and the others in `slots`; a turn swaps a `Core` (registers, system registers,
TLB, exclusive monitor) in and out. The decoded blocks and the compiled code are shared, since they are keyed by
physical address. Idle cores are skipped (`wfi` with nothing pending).

Tests and the CLI's `--fast-forward` count time in instructions: it advances by the longest turn of each round, so four busy
cores see the same time as one, and when none can run it jumps to the next timer.

## Time

`crates/machine/src/clock.rs` is the one place that reads the host's clock (natively the TSC, calibrated once; in wasm the
function `clock_ms`, the module's only import besides shared memory). It is read when the guest reads its counter or sets a timer,
when a core sleeps or wakes, and every 131072 instructions to see whether a timer is due. Not more often, because on some
hosts it takes microseconds. Workers' clocks can differ a little, so the latest time anyone was told is shared: it never goes back.

## At once

`crates/machine/src/mt.rs`; natively `share.rs` as well. The caller of `Machine::run` services virtio and the network, and
gets control back for console output or network requests. Each core runs a `Cpu<CoreBus>`.

- **RAM** is read and written in place. Atomics and exclusive stores are host compare-and-swaps: a `stxr` succeeds if memory
  still holds what the `ldxr` read, so ABA is not caught.
- **Interrupts and invalidations** are flags: an interrupt sets the target's flag and wakes it; a broadcast `tlbi` or `ic` is a
  request the target serves at its next slice.
- **The interrupt controller** is shared, behind a lock.

### Natively: processes

There is no mode with threads. Each core is a process forked before the guest starts. RAM, the cores' control blocks and
the interrupt controller are in a mapping they share, with locks and wake-ups on futexes. The UART and virtio devices are
the parent's: a core posts an access and `Machine::run` does it, so the embedder has to keep calling that. A core whose
process dies stops the machine (exit code 101), and the cores die with the parent.

Threads, which this replaced, were as fast (four cores, seconds, medians of 3):

| | threads | processes |
|---|---|---|
| shell loops and sha256sum | 5.86 | 5.90 |
| printing 60,000 lines | 3.67 | 3.41 |
| four Pythons importing over 9p, reading 800 files | 10.81 | 10.90 |

### In the browser: Workers

The same loop, built with shared memory and atomics (`make web-threads`, which needs `rust-src` as the wasm64 build does):

- The module **imports** its memory (shared memory must be created by the host). The ordinary modules import only the
  clock, and there is a test that says so.
- One instance of the module per core, each in its own Worker, all on the same memory. The page's emulator Worker boots the
  machine, calls `sm_mt_prepare`, then `sm_run` as before. A core's Worker gives its instance a stack and TLS block from
  the shared heap (`__stack_pointer`, `__wasm_init_tls`), calls `sm_mt_core_new(h)`, then `sm_mt_core_slice()` in a loop.
  `scripts/threads-wasm.mjs` is a working driver in Node.
- Each core installs its own compiled code (`sm_mt_jit_*`) into its own instance's function table.
- Sleeping is `memory.atomic.wait32`/`notify`.
- Serving the page needs `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`;
  `examples/demo/serve.py` sends both. The server with the layers can be elsewhere: `subimago-server` allows it. The page must also be a secure context: localhost or https.

In the page (`sdk/cores.js`, `sdk/core-worker.js`), *cores* under Boot options picks 1, 2, 4 or 8. More than one
uses `sdk/subimago-mt.wasm` (built by `make web` if the toolchain can); without that module or shared memory, or with
`?nothreads`, the cores take turns and the page says so. The machine's Worker waits for every core to report before its
first `sm_run`: that call blocks, and a browser starts nested Workers only while their parent is free. There is no
automated test of the page's part: it needs a real browser.

Checked by hand in Zen 1.26 (Firefox's engine): `sha256sum` of 32 MiB takes 6.3 s on one core, and four of them at once take 5.5 s on
four.

## Which to use

Taking turns is the default: it is deterministic. Use `--processes` for speed in the CLI, and several cores in the page only
for work that is parallel.
