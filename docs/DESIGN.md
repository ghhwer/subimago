# Subimago design (v0, living document)

## Shape

```
 browser page ── xterm.js ─┐
                           │ JS shim (thin, in a Worker)
 ┌─────────────────────────▼───────────────────────────────────┐
 │ subimago.wasm (Rust)                                         │
 │  core    RV64 hart: block-cached interpreter + block JITs (wasm, x86-64) │
 │  devices CLINT/PLIC, UART|virtio-console, virtio-9p, virtio-net │
 │  netstack  userspace gateway: DHCP, DNS, TCP/UDP termination │
 └───────────────────────────────┬──────────────────────────────┘
                                 │ Transport (trait; JS implements it)
                  ┌──────────────┴───────────────┐
                  │ relay service (HTTP/fetch)   │  ← the only thing that
                  └──────────────┬───────────────┘    leaves the sandbox
                              internet
```

The guest is a real Linux (riscv64, Alpine/musl userland). Nothing in it is
patched; the guest sees an ordinary ethernet NIC.

## Networking

Browsers cannot open raw TCP/UDP sockets, so a guest that "reaches the
network" needs a relay somewhere. Decisions:

1. **virtio-net in the guest, userspace gateway in the WASM.** The guest gets
   a NIC, DHCP lease and a DNS server, all answered by our Rust netstack
   (`smoltcp` is the candidate). The gateway terminates the guest's TCP
   connections and UDP flows itself, so no raw frames ever leave the sandbox.
2. **The gateway talks to the outside through a `Transport` trait**, not a
   concrete socket API. One method set: open stream (host, port), send,
   receive, close; plus datagrams and DNS lookup. JS implements it.
3. **First transport: a `fetch()` relay** (docs/RELAY.md). One multiplexed
   HTTP endpoint carries framed TCP streams, so it works from any page, Worker
   or proxy-fronted host with no WebSocket support required. The relay is a
   separate service the page is pointed at; for dev it's `cargo run -p
   subimago-relay` on this machine, later it's a hosted service with the same
   API. Alternatives stay open behind the same trait: WebSocket/Wisp for lower
   latency, WebTransport, or a native socket transport when the core runs
   outside a browser (tests, CLI, server-side scale-out).
4. **Hermetic by default.** No `Transport` means no NIC, and the guest cannot
   reach the host or the network at all. A transport is opt-in per instance and
   carries a policy (allow/deny host and port lists, rate and byte limits,
   no RFC1918 / loopback targets by default). Policy is enforced in the
   gateway *and* should be enforced by the relay; the relay is untrusted
   infrastructure from the sandbox's point of view, not a security boundary
   we depend on.
5. **TLS stays in the guest.** The relay sees ciphertext, so `apk`, `pip`,
   `npm` and `curl` work against real HTTPS servers without us touching
   certificate handling. The rootfs ships a CA bundle.

As built (phase 5):

- The gateway is sans-I/O: it takes ethernet frames and emits relay-protocol frames, so
  the wasm module still has no imports and the host is the `Transport`.
- The guest's SYN is held until the outside connection succeeds, so `connect` reports the
  real result. DHCP and DNS are answered by hand-written code; smoltcp does ARP, ICMP echo
  (to the gateway) and TCP. UDP flows and pings to other hosts are passed to the host
  (`UDP` and `PING` frames), which the relay allows unless `--allow-udp false`.
- Both directions are windowed (512 KiB per connection), and there are limits on
  connections (128) and, if set, total bytes. Rate limits are not implemented.
- Lookups return A records only; the guest has no IPv6 route out.
- A networked guest needs two things from the host: entropy (device tree `rng-seed`,
  without which TLS hangs in `getrandom`) and the date (`subimago.epoch=` on the kernel
  command line, without which certificates look not yet valid).
- A networked run is not deterministic, and idle time is not skipped while a connection
  or lookup is open.

Why not a full virtual L2 bridge to the relay? It is simpler on the wire, but
the relay would then see guest frames and have to enforce isolation per
instance. Terminating in the gateway keeps the policy point inside the
sandbox and makes the thousand-instances-per-relay case cheap.

## Storage

The guest filesystem is an immutable base plus content-addressed diff layers, served
by a VFS inside the WASM over virtio-9p, with layers fetched from an untrusted
store. See docs/STORAGE.md.

## Phases

| Phase | Deliverable | Status |
|---|---|---|
| 0 | Workspace, RV64IM interpreter, tests, builds for wasm32 | done |
| 1a | A, C, Zicsr, M/S/U privilege, traps/delegation, interrupts, Sv39 (hand-written tests; PMP stored, not enforced; no TLB) | done |
| 1b | Official riscv-tests: all 245 rv64ui/um/ua/uc/uf/ud/mi/si binaries pass (`make isa`); `breakpoint` skipped (needs debug triggers) | done |
| 1c | F/D via rustc_apfloat (own sqrt, NaN-boxing, canonical NaNs); all rv64uf/ud pass | done |
| 2a | TLB; CLINT, PLIC, 16550 UART; generated device tree; native SBI (no firmware blob); deterministic instruction-based time with idle fast-forward; terminal runner (`crates/machine`, `crates/cli`; 4 bare-metal programs pass) | done |
| 2b | Boot Linux 6.12 to a busybox shell (`make linux && make boot`): 464M instructions, ~13 s native / ~20 s in wasm-under-Node, deterministic. Idle waits in real time (`--fast-forward` for CI) | done |
| 3 | WASM build (~120 KB, no imports) + xterm.js page in a Worker (`crates/web`, `web/`, `make serve`). Linux boot + typed commands verified through the same wasm/JS wrapper in Node; the page itself (HTML/xterm/Worker) confirmed working in a real browser (no network, as expected before phase 5). **Milestone A minus fs/net** | done |
| 4 | virtio-mmio + virtio-9p (`crates/machine/src/virtio.rs`) over a layered, content-addressed VFS with a 9P2000.L server (`crates/vfs`, docs/STORAGE.md). Linux boots a tiny initramfs, mounts the 9p root and `switch_root`s onto it; guest changes commit as a diff layer and restore from a digest list, natively (`make layer`, `subimago run --base/--layer/--commit`) and in wasm under Node and the page. Chunks stream lazily on demand (`Stop::Fetch`); only manifests are needed up front. **Milestone A** | done |
| 4.5 | Relay service + fetch client, policy, e2e tests (`crates/relay`, `web/relay-client.js`) | done |
| 5 | virtio-net + in-WASM gateway (`crates/net`, smoltcp) wired to the relay client (`web/net.js`) and to native sockets (`subimago run --net`). HTTPS, `apk add` and `curl` work natively; DHCP, DNS and `wget` through the relay work in wasm under Node (`tests/net.test.mjs`). Not yet checked in a real browser | done |
| 5.5 | Speed: fetch cache, decoded-block cache with a predecoded fast path, inline RAM access (Linux boot 32 → 121 MIPS native, 26 → 88 in wasm/Node), then a wasm block JIT (below). Differential tests keep it honest (`tests/jit.test.mjs`, riscv-tests through both `step` and `step_block`) | done |
| 6 | Python, then Node (measure; extend the JIT if needed). **Milestone B** | |

Network (phase 5) is deliberately ordered after the filesystem, but its
interfaces (`Transport`, device model) are fixed now so earlier phases don't
paint us into a corner.

## Execution engine

`Cpu::step` is the plain one-instruction interpreter (kept as the reference and
for tests). `Cpu::step_block` is what the machine runs:

- **Block cache** (`crates/core/src/block.rs`): runs of instructions on one
  physical page, RVC-expanded and predecoded, keyed by physical address so
  aliases share a block. A block ends after a jump, SYSTEM or FENCE, at the
  page end, or at 32 ops; not-taken branches stay inside it. Integer ALU,
  loads/stores, branches and jumps take a tight fast path; everything else
  calls the full `execute`. The loop is written for the host compiler: it reads
  each op by reference, every load, store and branch has its own arm (no second
  dispatch), an op without a result writes `Op::dst` = 32, a scratch slot after
  `regs` (so x0 is never rewritten), and retired instructions are counted by
  advancing the op index instead of a counter. Together that took about 18% off
  the host instructions per guest instruction. Coherency follows the architecture: blocks drop on
  `fence.i` and SBI fences, not on ordinary stores. Blocks chain across plain
  branches and jumps, and the machine polls devices every 4096 instructions, so a
  device or timer interrupt arrives up to that much late.
- **Wasm JIT** (`crates/core/src/jit.rs`, wasm only): WebAssembly cannot
  patch its own code, so the emulator *writes* a wasm module for a hot block
  (1000 hits) into an outbox, and the host compiles it between `run()` slices
  and puts the function in the emulator's own exported function table
  (`--export-table --growable-table`). The emulator then calls it with
  `call_indirect`. The module still has no imports; compiled code imports the
  emulator's memory and two helpers (`sm_jit_ld`/`sm_jit_st`) so the MMU, MMIO
  and faults behave exactly as in the interpreter. Compiled blocks keep guest
  registers in wasm locals, write back on every exit and are position
  independent (pc is an argument). Aligned loads and stores probe the
  emulator's software TLB and touch RAM inline (the layout is `repr(C)` and
  the per-call translation context is handed over in `Jit`); misaligned,
  TLB-miss, MMIO and faulting accesses call the helpers. A block whose
  conditional branch jumps back to its own first op becomes a wasm `loop`
  that runs while a whole further pass fits in the instruction budget, so
  counts and interrupt timing stay the interpreter's. Only the leading run of
  fast ops is compiled; the interpreter carries on from the first slow op. Floating-point
  instructions are not slow ops in wasm: they compile to a call of `sm_jit_fp`, which runs
  `exec_fp` on the hart's state (the F registers live there). Integer inputs are stored to the
  hart first and an integer result is read back, since registers are wasm locals. The native
  x86-64 JIT still stops at them.
  A 32-bit instruction that straddles the end of a page cannot be decoded with its block, since its
  second half is on another page. It is a one-op block of kind `STEP`, run by `step_exec` every time.
  The wasm JIT compiles that block as a stub that calls `sm_jit_step` and then chains on from wherever
  the pc ended up. It does not run CSR and `fence` instructions (they need an exact instruction count
  and may flush blocks), and it stops chaining after a trap or when an interrupt is pending, so the
  interpreter sees the state at the same point it would have. Without this, every pass over such a
  boundary in hot code (CPython's interpreter loop has one) left compiled code, about 11% of a
  Python loop.
  Compiled blocks reach each other without going back through the interpreter
  loop: a static exit to a compiled block on the same page checks that block's
  header in memory and tail-calls its table slot (`return_call_indirect`, when the
  host supports tail calls). Other exits (an indirect jump, a return, another page) do the
  same lookup `Cpu::jit_find` does, inline: probe the fetch half of the software TLB, hash the
  physical address to its slot, and tail-call if that block is compiled in full. After a fault
  they never chain, since the pc is then the faulting instruction. A hot block also
  pulls in the blocks its branches lead to on the same page (up to 8, already
  decoded): they compile into one function with a dispatch loop, so moving
  between them is a jump and the registers stay in locals. After a `fence.i`, a
  block that decodes to the same instructions keeps its compiled code (Linux
  fences whenever it maps an executable page; a region is not kept, since only its
  first block is compared). Lowering the 1000-hit threshold made things slower:
  the cost is in moving between blocks, not in compiling. JS enables it with
  `Subimago.enableJit()` (the page does, `?nojit` turns it off).
- **Native x86-64 JIT** (`crates/core/src/x64.rs`, Linux only, the CLI): the same
  ops and the same contract as the wasm JIT, but the generated machine code runs
  in place, so there is no outbox or host step: a block is compiled the moment it
  gets hot (50 hits) into an executable arena. It is a template compiler: guest
  registers stay in memory (no register allocation), loads and stores probe the
  TLB inline and call helpers otherwise. Compiled blocks jump straight into each
  other: a static exit that stays on the page goes through a patchable cell that
  is filled in when its target is compiled, and any other exit (indirect jumps,
  other pages) asks `native_lookup`, which probes the fetch TLB and the block
  cache. Each block has a second entry that skips the prologue and checks that
  the whole block fits in the instruction budget, so counts and interrupt timing
  stay the interpreter's. `fence.i` throws all native code away. `--no-jit`
  turns it off. `crates/machine/tests/jit_native.rs` runs Linux in lock step
  with and without it, and the riscv-tests run in a third, JIT, mode.

  Measured against QEMU 10.0.13 (TCG, one core) booting the same kernel and
  Alpine userland, boot time subtracted (seconds): shell loop 6.5 (QEMU) / 17.2
  (interpreter) / 5.9 (JIT); `sha256sum` of 32 MiB 10.6 / 18.4 / 5.2; Python
  integer loop 2.2 / 8.2 / 2.4; Python JSON decode of a 0.8 MB document 20 times
  9.9 / 33.3 / 12.1. Without the JIT the interpreter spent about 75 host
  instructions per guest instruction, 2.4 per cycle, so it was instruction-bound
  rather than stalled.
- **32- and 64-bit builds.** The same source builds for `wasm32` and for
  `wasm64` (memory64, tier-3 Rust target: `make web` needs the `rust-src`
  component and skips it with a note otherwise). The wasm64 build lets guest
  RAM exceed 4 GiB (`sm_create` refuses a size the build cannot address
  rather than wrapping). Every integer crossing the JS boundary is 64-bit in
  both builds, so JS sees one ABI (BigInt); `web/machine.js` adapts it to
  numbers. The page loads `subimago.wasm` (the 32-bit build runs 12-20% faster:
  the 64-bit one needs explicit bounds checks) and `subimago64.wasm` only for `?wasm64`. The tests run against both
  (`WASM_TARGET=wasm64-unknown-unknown`).

Measured (Node 25, this machine, wasm32 / wasm64), interpreter → JIT: cold
Linux boot 92 → 95 / 81 → 81 MIPS (mostly cold code, MMIO and traps); a hot ALU
loop 147 → 836 / 125 → 694; a mixed kernel+userland `sha256sum` 118 → 193 /
108 → 156. wasm64 runs about 15% slower than wasm32 (explicit bounds checks
instead of guard pages), so it is the choice when you need the RAM, not for
speed. The block cache is 32768 entries: at 8192, hot blocks evicted each other
and lost their hit counts and compiled code. Known limits: each block still
returns to the dispatcher instead of linking to its successor inside wasm, the
fast ops behind a slow op in a block are interpreted (about 9% of
`sha256sum`), and each block is its own module.

Guest workloads are measured with `make bench` (`scripts/bench.mjs`). Polling every
4096 instructions instead of 128, and hashing the block cache's slots instead of
XORing in the page number, made them 1.2 to 1.6 times as fast on wasm64 (Node 25, median
of 3): a shell loop 56 → 82 MIPS, `sha256sum` 157 → 246, a Python integer loop 80 → 140,
a Node one 119 → 157. The figures above predate both changes.

Tried and dropped, because they made no measurable difference: a tight loop from one
compiled block to the next, compiling blocks of one or two instructions, and doubling the
block cache.

Python is slow mostly because it executes many instructions: about 260 for one pass of an
empty `for` loop. Alpine's build is already optimized (PGO, LTO, computed gotos). About a
tenth of that loop is `__tls_get_addr`, a cost of libpython being a shared library.

## Seeing inside

The page's performance sidebar (`web/telemetry-panel.js`) shows the running totals the
emulator keeps (`Cpu::stats`, `P9Stats`, `sm_stats`), how the worker's time
splits between guest code, module installs, disk waits, idle and overhead, a
map of which guest RAM pages hold data (scanned a slice at a time), and the
layer downloads. The worker samples twice a second, only while the panel is
open.

## Machine size and limits

We want three settings per instance, chosen by whoever starts it, from the page,
the JavaScript API and the CLI.

| Setting | Today | What it takes |
|---|---|---|
| **Memory** | settable in the CLI (`--mem`) and the JavaScript API (`ramMib`); the page always uses 256 MiB; above 4 GiB needs the wasm64 build | a control on the page, and sensible bounds checked against what the browser will allocate |
| **Core count** | one hart | SMP, see below |
| **Max MIPS** | none: the machine runs as fast as the host allows | the host pacing `run()` slices against a budget per unit of real time |

**Max MIPS** is for keeping many instances from starving each other and the page.
It should limit how fast a machine runs, not change what it computes. Guest time
is derived from instructions retired (with idle time supplied by the host), so a
throttled guest would see its clock run slow unless the pacing accounts for it.

**Multi-core** is the large one. Open points:

- Harts need their own registers, CSRs, TLB and interrupt state, plus IPIs, SBI
  hart start/stop, remote fences, and LR/SC and AMOs that are correct across harts.
- The first step could be several harts interleaved on one host thread. That keeps
  runs deterministic and tests the guest-visible behaviour, but adds no speed.
- Real parallelism needs wasm threads and shared memory, so the page must be served
  cross-origin isolated (COOP/COEP headers). It also means shared block caches, a
  JIT table per worker, locked devices and a weaker-than-sequential memory model to
  get right.
- Lock-step testing relies on determinism, so a deterministic single-thread mode
  should stay.

## Why our own core

Surveyed 2026-12: the Rust RISC-V crates on crates.io are either stale
(`rvemu` 2021, `rv64emu` 2023) or RV64IMAC only (`rueda-rvemu`). Mainstream
riscv64 userlands (Alpine, Debian) are built for rv64gc and need F/D. We
also need the dispatch loop to be replaceable by a JIT. Writing the core is a
few thousand lines; the existing ones remain useful as test oracles.

## Open questions

- Guest image: decided. Kernel built from a pinned 6.12 LTS tarball (riscv
  defconfig, no modules) with the xPack GCC; userland is Alpine's minirootfs
  (musl + busybox) packed into an initramfs. Revisit the kernel config for
  boot time once it boots.
- Relay deployment: who runs it for users of a hosted page? Self-hosted
  only for now.
- SMP/threads: single hart until phase 6. Whether the first multi-core version is
  interleaved or threaded is open (see "Machine size and limits").
