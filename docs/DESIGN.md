# Subimago design (v0, living document)

## Shape

```
 browser page ── xterm.js ─┐
                           │ JS shim (thin, in a Worker)
 ┌─────────────────────────▼───────────────────────────────────┐
 │ subimago.wasm (Rust)                                         │
 │  core      AArch64: block-cached interpreter + wasm JIT       │
 │  devices   GICv3, timer, UART, virtio-9p, -net, -vsock       │
 │  netstack  userspace gateway: DHCP, DNS, TCP/UDP termination │
 └───────────────────────────────┬──────────────────────────────┘
                                 │ Transport (trait; JS implements it)
                  ┌──────────────┴───────────────┐
                  │ relay service (HTTP/fetch)   │  ← the only thing that
                  └──────────────┬───────────────┘    leaves the sandbox
                              internet
```

The guest is a real Linux (aarch64, Alpine/musl userland). Nothing in it is
patched; the guest sees an ordinary ethernet NIC.

## Networking

Browsers cannot open raw TCP/UDP sockets, so a guest that "reaches the
network" needs a relay somewhere. Decisions:

1. **virtio-net in the guest, userspace gateway in the WASM.** The guest gets
   a NIC, DHCP lease and a DNS server, all answered by our Rust netstack
   (built on `smoltcp`). The gateway terminates the guest's TCP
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

As built:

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

## Commands, terminals and files

The host runs programs in the guest over virtio-vsock (`crates/machine/src/virtio_vsock.rs`), with a stream for each command,
terminal or file operation. The guest's kernel brings the flow control, so one that is not read does not hold up the others.

- **The agent** (`crates/agent`) is the other end: a static program in the initramfs, which copies it to `/run` and starts it
  before the root's own init. So it needs nothing from the layers and is never committed. `proto.rs` has the records it
  speaks, `sdk/guest.js` the host's side of them; `subimago build` uses them too.
- **Only the host opens streams.** One from the guest is refused. The agent tries one when it is ready: until the device has
  seen that, streams wait, so nothing has to be timed or repeated.
- **Frames**, in the relay's format, carry the streams between the module and its host (`sm_vsock_take`, `sm_vsock_deliver`),
  so the module still has no imports. Without `sm_vsock_attach` the device does not exist.
- **Limits**: 64 streams, 256 KiB on the way in each direction of each, and 256 KiB of input a command has not read, which
  leaves room for signals. The host treats everything that comes back as untrusted.
- **Ends.** Each command has a session of its own. It is over when its own process ends, whatever that left running. When the
  host leaves first (a closed terminal, a timeout), the whole session gets SIGHUP or SIGTERM, and SIGKILL two seconds later.
- A command asked for during boot waits for the network's lease, if there is a card, for at most 8 seconds.

`exec(['true'])` takes about 16 ms on the development machine, and output arrives at about 4 MB/s, a little less than
what a pipe between two programs in the guest does (Node 25, wasm32).

## Status

Linux 6.12 boots with an Alpine userland in the browser, under Node and natively; the layered filesystem streams and commits;
networking works through the relay; Python and Node run. What is missing is under each section below.

## Execution engine

The guest's processor is AArch64: EL0 and EL1 of ARMv8.0 with Advanced SIMD and its AES, SHA-1, SHA-256 and `PMULL`
instructions, plus LSE atomics and CRC32. `Cpu::run` interprets decoded blocks and enters compiled code where there is some.

- **Blocks** are runs of decoded instructions on one physical page, keyed by physical address, so aliases share them. They are
  dropped when the guest invalidates its instruction cache.
- **Wasm JIT** (`crates/core/src/jit.rs`, `jit_simd.rs`). WebAssembly cannot patch its own code, so the emulator *writes* a wasm
  module into an outbox and the host compiles it between `run()` slices. All regions found in one slice are one module, which
  puts its functions into the emulator's own function table itself. The emulator still has no imports; compiled code imports
  the emulator's memory and a few helpers.
  - A *region* is a hot block (2400 hits) and what its direct branches reach on the same physical page, up to 400
    instructions. The dominator tree gives structured control flow, so guest loops are wasm loops, and registers stay in
    wasm locals.
  - Flags are never computed eagerly: the operands are kept, and a condition becomes one wasm comparison of them.
  - Loads and stores probe the software TLB inline. Misses, devices and faults call helpers that are the interpreter's own
    code, as do system instructions, atomics and the rarer SIMD.
  - NEON maps to wasm SIMD where the two agree. Every NaN result goes to the interpreter's code.
  - AES and the SHA message schedules are wasm SIMD too; AES's byte substitution is computed with shuffles, without a table
    in memory. The SHA rounds and `PMULL` are calls.
  - Regions tail-call each other through a jump cache, when the host supports tail calls.
  - Compiled code may run past the end of a slice by a straight stretch of a region.
- **No native JIT**: the CLI interprets, at about 165 MIPS.
- **32- and 64-bit builds.** The same source builds for `wasm32` and `wasm64` (memory64, a tier-3 Rust target: `make web` needs
  the `rust-src` component and skips it with a note otherwise). The wasm64 build lets guest RAM reach 2 GiB and more; it pays
  for explicit bounds checks. Every integer crossing the JS boundary is 64-bit in both builds, so JS sees one ABI (BigInt);
  `sdk/emulator.js` adapts it to numbers. Firefox copies the whole of a 64-bit memory whenever it grows, so that build's allocator
  (`crates/web/src/grow.rs`) grows it 128 MiB at a time.

Guest workloads are measured with `make bench` (`scripts/bench.mjs`). Node 25, wasm32, seconds:

| | |
|---|---|
| shell loop, 100,000 passes | 4.9 |
| `sha256sum` of 32 MiB | 4.5 |
| Python: start / import json, re, asyncio | 1.25 / 4.7 |
| Python: integer loop / float loop / JSON | 2.1 / 1.4 / 2.5 |
| Node: start / integer loop / JSON | 2.1 / 1.6 / 1.5 |
| `npm --version` | 7.1 |

`openssl speed` in 16 KiB blocks, MB/s, against the same build without the crypto instructions:

| | wasm32 before | wasm32 | CLI before | CLI |
|---|---|---|---|---|
| AES-256-GCM | 8 | 32 | 2 | 30 |
| SHA-256 | 10 | 60 | 4 | 52 |

BusyBox's own `sha256sum` does not use them.

Not implemented:

- FP exception flags other than QC, rounding modes other than nearest for arithmetic, flush-to-zero.
- Everything after ARMv8.0 except LSE atomics and CRC32: no SHA-512 or SHA-3, FP16 arithmetic, DotProd, PAN or SVE. The guest is told
  so, and programs that check run without; binaries built for a later baseline will not.
- 32-bit ARM programs.

## Machine

RAM at 0x4000_0000, a GICv3 at 0x0800_0000, a 16550 UART at 0x0900_0000, virtio-9p, virtio-net and virtio-vsock at 0x0a00_0000, a test finisher at
0x0b00_0000, a 10 MHz virtual timer, and PSCI over HVC answered by the emulator, so there is no firmware blob.

## How the processor is tested

- 5376 self-checking programs from GCC's test suite (C torture and NEON intrinsics; `make programs`), in the interpreter and with
  nearly everything compiled. 4 are skipped: DotProd and flush-to-zero.
- One of our own for the crypto instructions, against plain C written from the standards and published examples
  (`tests/programs/crypto.c`), run the same two ways.
- Linux in lock step with and without the JIT, on 1 and 4 cores: all registers, flags, vectors and system registers after every
  turn, RAM every 2000 turns.
- Small bare-metal programs for interrupts, the timer, firmware calls and atomics between cores (`make baremetal`).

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
| **Memory** | `--mem` in the CLI, `ramMib` in the JavaScript API, 256 MiB to 4 GiB in the page (from 2 GiB with the wasm64 build) | asking the browser what it can allocate before offering it |
| **Core count** | 1 to 16 in the CLI (`--cores`, `--processes`) and the JavaScript API (`cores`, taking turns); 1, 2, 4 or 8 in the page, on a Worker each | faster boot with several |
| **Max MIPS** | none: the machine runs as fast as the host allows | the host pacing `run()` slices against a budget per unit of real time |

**Max MIPS** is for keeping many instances from starving each other and the page.
It should limit how fast a machine runs, not change what it computes. Guest time
is derived from instructions retired (with idle time supplied by the host), so a
throttled guest would see its clock run slow unless the pacing accounts for it.

**Multi-core** is built in two forms (docs/SMP.md): cores that take turns on one host thread, which is deterministic and the
default, and cores that run at once in processes or Workers. Lock-step testing relies on the first, so it stays.

## Why our own core

The module has no requirements beyond a WebAssembly engine, and the dispatch loop is built around the wasm JIT. ARM64
because some software only comes as ARM binaries.

## Open questions

- What the guest runs: decided. Kernel built from a pinned 6.12 LTS tarball with a small configuration
  (`scripts/kernel.config`, no modules); userland is Alpine's minirootfs (musl + busybox).
- Relay deployment: who runs it for users of a hosted page? Self-hosted
  only for now.
