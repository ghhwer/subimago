# Several cores

The guest can have up to 16 cores (`--cores N`, `cores` in the JavaScript API). They run at the same time: natively each
in a process of its own, in wasm each in a Worker. There is nothing to choose.

| | One core (default) | Several |
|---|---|---|
| Runs | on the emulator's thread | each core in a process (Linux, macOS) or a Worker (wasm) |
| Deterministic | with `fast_forward`: same input, same run, same instruction counts | no |
| Guest time | the host's clock; with `fast_forward`, instructions retired | the host's clock |
| Tests | `tests/jit.test.mjs` boots Linux in lock step with and without the JIT | an atomics test and Linux on 4 processes (`crates/machine/tests`); Linux and compiled atomics on 4 Workers (`make test-threads`) |

## Time

`crates/machine/src/clock.rs` is the one place that reads the host's clock (natively the TSC, calibrated once; in wasm the
function `clock_ms`, the module's only import besides its memory). It is read when the guest reads its counter or sets a timer,
when a core sleeps or wakes, and every 131072 instructions to see whether a timer is due. Not more often, because on some
hosts it takes microseconds. Workers' clocks can differ a little, so the latest time anyone was told is shared: it never goes back.

## Shared and per core

`crates/machine/src/mt.rs` and `share.rs`. The caller of `Machine::run` services virtio and the network, and
gets control back for console output or network requests. Each core runs a `Cpu<CoreBus>`.

- **RAM** is read and written in place. Atomics and exclusive stores are host compare-and-swaps: a `stxr` succeeds if memory
  still holds what the `ldxr` read, so ABA is not caught.
- **Interrupts and invalidations** are flags: an interrupt sets the target's flag and wakes it; a broadcast `tlbi` or `ic` is a
  request the target serves at its next slice.
- **The interrupt controller** is shared, behind a lock.

### Natively: processes

There are no threads. Each core is a process forked before the guest starts. RAM, the cores' control blocks and
the interrupt controller are in a mapping they share, with locks and wake-ups on futexes. The UART and virtio devices are
the parent's: a core posts an access and `Machine::run` does it, so the embedder has to keep calling that. A core whose
process dies stops the machine (exit code 101), and the cores die with the parent.

This is how the command line runs on Linux and macOS. On Linux the system kills a core whose parent dies; macOS has no
such signal, so there each core asks for its parent at least every 100 ms.

### In the browser: Workers

The same loop. Both modules (32- and 64-bit memory) are built with shared memory and atomics, for one core as for several
(`make wasm-modules`, which needs `rust-src`: the standard library is built with atomics):

- The module **imports** its memory (shared memory must be created by the host) and the clock, nothing else, and there is a
  test that says so.
- So **every** machine needs a page that may share memory: see the headers below.
- One core runs on the emulator's own Worker, as natively on the emulator's own thread, with the large block cache. The
  rest of this list is about several.
- One instance of the module per core, each in its own Worker, all on the same memory. The page's emulator Worker boots the
  machine, calls `sm_mt_prepare`, then `sm_run` as before. A core's Worker gives its instance a stack and TLS block from
  the shared heap (`__stack_pointer`, `__wasm_init_tls`), calls `sm_mt_core_new(h)`, then `sm_mt_core_slice()` in a loop.
  `scripts/threads-wasm.mjs` is a working driver in Node.
- Each core installs its own compiled code (`sm_mt_jit_*`) into its own instance's function table.
- Sleeping is `memory.atomic.wait32`/`notify`.
- Serving the page needs `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`;
  `examples/demo/serve.py` sends both. The server with the layers can be elsewhere: `subimago-server` allows it. The page must also be a secure context: localhost or https.

In the page (`sdk/cores.js`, `sdk/core-worker.js`), *cores* under Boot options picks 1, 2, 4 or 8. A machine gets
`sdk/subimago.wasm`, or from 2 GiB of memory `sdk/subimago64.wasm` (`make web` builds both). Nothing is given less than
it asks for: without that module, or on a page that may not share memory, booting fails. `pageProblem()` of the SDK says
beforehand whether the page may, and the demo shows it. The machine's Worker waits for every core to report before its
first `sm_run`: that call blocks, and a browser starts nested Workers only while their parent is free. There is no
automated test of the page's part: it needs a real browser.

Checked by hand in Zen 1.26 (Firefox's engine): `sha256sum` of 32 MiB takes 6.3 s on one core, and four of them at once take 5.5 s on
four.
