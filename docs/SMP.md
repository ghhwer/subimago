# Several harts

The guest can have up to 16 harts (`--harts N`, `harts` in the JavaScript API). There are
two ways to run them; both use the same device tree, SBI (HSM, IPI, remote fences) and
per-hart timers, so the same kernel image runs either way.

| | Interleaved (default) | Threads (`--threads` in the CLI) |
|---|---|---|
| Harts run | one after another on the emulator's thread, `quantum` instructions each (4096) | each on its own host thread, at once |
| Deterministic | yes: same input, same run, same instruction counts | no |
| Guest time | instructions retired: a round of turns lasts as long as its longest turn, so guest-visible speed grows with the hart count | the host clock (wasm: the busiest hart's retired instructions plus skipped idle time) |
| Host speed-up | none (the same work, in slices) | up to the number of cores |
| Works in | the browser (wasm32 and wasm64), CLI | CLI; the page, where memory can be shared (see below); wasm under Node (`scripts/threads-wasm.mjs`) |
| JIT lock-step test | yes, `tests/jit.test.mjs` boots 4 harts with and without the JIT | no: an atomics test, and a 4-hart Linux boot in wasm (`make test-threads`) |

## Interleaved

`Machine` keeps the running hart in `cpu` and the others in `slots`; a turn swaps a
`Hart` (registers, CSRs, TLB, reservation) in and out. The decoded-block cache and the
compiled code are shared, since they are keyed by physical address. Two things make that
sound:

- A hart that stops between `lr` and `sc` is given a few more instructions to reach the
  `sc`, so no other hart can store in between.
- `fence.i` and SBI remote fences drop the shared block cache, and flush the other
  harts' TLBs.

Time is `clock`, advanced by the longest turn of each round, so four busy harts see the
same time as one. Idle harts are skipped (`wfi` with nothing pending); when none can run,
time jumps to the next timer as before.

## Threads

`crates/machine/src/mt.rs`. The thread that calls `Machine::run` stays the device thread:
it services virtio and the network, and returns to the embedder for console output or
network requests. Each hart thread owns a `Cpu<HartBus>`.

- **RAM** is read and written in place. Loads and stores are plain (aligned ones are
  single instructions on x86-64, and RISC-V's memory model is weaker than x86's); AMOs and
  `sc` go through `Bus::cas`, which is a host compare-and-swap. An `sc` succeeds if memory
  still holds what the `lr` read (like QEMU's multi-threaded mode), so ABA is not caught.
- **Devices** (UART, PLIC, CLINT, virtio) are behind one lock. After every device access
  the PLIC's output lines and the CLINT state are copied into atomics each hart reads
  without the lock.
- **Interrupts and fences** are flags: an IPI sets the target's `ssip` and unparks it; a
  remote `sfence.vma` or `fence.i` is a request the target serves at its next slice, and
  the caller waits for the acknowledgement (serving its own meanwhile).
- **Time** is the host clock. On x86-64 it is read from the TSC (calibrated once), because
  a hart looks at it every slice and `clock_gettime` costs microseconds on hosts whose
  clock source is HPET. With the OS clock, one hart ran at 40% of the interleaved speed.
- A hart runs `SLICE` (8192) instructions between looks at its flags. Each return from
  compiled code costs speed, and a long slice delays interrupts; `SUBIMAGO_SLICE` changes
  it for experiments.

## Measured

Eight shell loops (`while [ $j -lt 20000 ]; do j=$((j+1)); done`) at once, native
x86-64 with the JIT, seconds from first to last:

| harts | interleaved | threads |
|---|---|---|
| 1 | 11.7 | 10.5 |
| 2 | | 5.4 |
| 4 | 11.2 | 2.8 |
| 8 | | 2.7 |


## Threads in the browser (wasm)

The same `mt.rs` runs in WebAssembly, built with shared memory and atomics (`make web-threads`,
which needs `rust-src` as the wasm64 build does). Differences from native:

- The module **imports** its memory (shared memory must be created by the host). The ordinary
  modules still import nothing, and the test that says so is unchanged; this is a separate build.
- One instance of the module per hart, each in its own Worker, all on the same memory. The
  device thread (the page's emulator Worker) boots the machine, calls `sm_mt_prepare`, then
  `sm_run` as before. A hart's Worker gives its instance a stack and TLS block from the shared
  heap (`__stack_pointer`, `__wasm_init_tls`), calls `sm_mt_hart_new(h)`, then
  `sm_mt_hart_slice()` in a loop. `scripts/threads-wasm.mjs` is a working driver in Node.
- Each hart installs its own compiled code (`sm_mt_jit_*`) into its own instance's function
  table, the same way the page does between `sm_run` slices.
- Sleeping is `memory.atomic.wait32`/`notify`. No clock can be read (the module has no
  imports), so guest time is the busiest hart's retired instructions plus idle time the device
  thread skips, as in the interleaved mode.
- Serving the page needs `Cross-Origin-Opener-Policy: same-origin` and
  `Cross-Origin-Embedder-Policy: require-corp` (for `SharedArrayBuffer`); `scripts/serve.py`
  sends both. The page must also be a secure context: localhost or https.

In the page (`web/harts.js`, `web/hart-worker.js`), *cores* under Boot options and in New layer picks 1, 2, 4
or 8. More than one uses `web/subimago-mt.wasm` (built by `make web` if the toolchain can); without that
module or shared memory, or with `?nothreads`, the harts take turns and the page says so. The machine's Worker
waits for every hart to report before its first `sm_run`: that call blocks, and a browser starts nested
Workers only while their parent is free. There is no automated test of this part: it needs a real browser.

Building a layer in headless Chromium: four shell loops at once took 2.3 s with four cores and 4.4 s with
one, `apk add python3` (one thread) 57 s and 60 s, and booting 17 s and 7 s, so use several only for work
that is parallel.

Measured in Node (v25) with the same eight shell loops as above, wall-clock seconds:

| harts | no JIT | JIT |
|---|---|---|
| 1 | 32.7 | 28.8 |
| 2 | 16.9 | 16.0 |
| 4 | 9.2 | 10.0 |

Scaling is 3.5x at four harts; the JIT helps little on this workload with or without threads
(shell loops spend their time in fork, exec and page faults).

## Threads or processes

- **Host level.** A process per hart would need shared RAM across processes (shared memory
  plus an RPC to whichever process owns the devices) for no gain over threads, and a browser has
  no equivalent at all. Threads share RAM for free, and CAS on it gives the atomics.
- **Inside the guest** (what a program like Claude Code does with Node): `worker_threads`
  beat `child_process.fork` on every run with more than one hart (heavy indexing, 4 harts:
  10.4 s against 11.8 s), because each forked Node costs about 270M instructions to start.
  With one hart, neither helps the total (14.9 s single-threaded, 16.9 s and 18.1 s with
  workers and processes), but both keep the TUI responsive: a keystroke echoed in about
  0.3-0.5 s during indexing, against about 15 s when the work runs on the main thread.

## Recommendation

- Keep interleaved as the default (deterministic, and the only mode with lock-step tests).
- `--threads` for speed on the CLI.
- In the page, one core unless the work is parallel; hosts that cannot send the two headers
  get the interleaved module.
