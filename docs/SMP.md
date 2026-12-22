# Several harts

The guest can have up to 16 harts (`--harts N`, `harts` in the JavaScript API). There are
two ways to run them; both use the same device tree, SBI (HSM, IPI, remote fences) and
per-hart timers, so the same kernel image runs either way.

| | Interleaved (default) | Threads (`--threads`, native only) |
|---|---|---|
| Harts run | one after another on the emulator's thread, `quantum` instructions each (4096) | each on its own host thread, at once |
| Deterministic | yes: same input, same run, same instruction counts | no |
| Guest time | instructions retired: a round of turns lasts as long as its longest turn, so guest-visible speed grows with the hart count | the host clock |
| Host speed-up | none (the same work, in slices) | up to the number of cores |
| Works in | the browser (wasm32 and wasm64), CLI | CLI; the browser needs wasm threads (see below) |
| JIT lock-step test | yes, `tests/jit.test.mjs` boots 4 harts with and without the JIT | atomics test only |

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

