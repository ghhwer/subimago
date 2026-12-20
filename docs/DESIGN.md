# Subimago design (v0, living document)

## Shape

```
 browser page ── xterm.js ─┐
                           │ JS shim (thin, in a Worker)
 ┌─────────────────────────▼───────────────────────────────────┐
 │ subimago.wasm (Rust)                                         │
 │  core    RV64 hart: block-cached interpreter + wasm block JIT │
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
| 5 | virtio-net + in-WASM gateway (smoltcp) wired to the relay client; `wget` from the page works | |
| 5.5 | Speed: fetch cache, decoded-block cache with a predecoded fast path, inline RAM access (Linux boot 32 → 121 MIPS native, 26 → 88 in wasm/Node), then a wasm block JIT (below). Differential tests keep it honest (`tests/jit.test.mjs`, riscv-tests through both `step` and `step_block`) | done |
| 6 | Snapshot/restore, CoW memory | |
| 7 | Python, then Node (measure; extend the JIT if needed). **Milestone B** | |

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
  calls the full `execute`. Coherency follows the architecture: blocks drop on
  `fence.i` and SBI fences, not on ordinary stores. Interrupts are checked
  between blocks (at most 32 instructions late).
- **Wasm JIT** (`crates/core/src/jit.rs`, wasm32 only): WebAssembly cannot
  patch its own code, so the emulator *writes* a wasm module for a hot block
  (1000 hits) into an outbox, and the host compiles it between `run()` slices
  and puts the function in the emulator's own exported function table
  (`--export-table --growable-table`). The emulator then calls it with
  `call_indirect`. The module still has no imports; compiled code imports the
  emulator's memory and two helpers (`sm_jit_ld`/`sm_jit_st`) so the MMU, MMIO
  and faults behave exactly as in the interpreter. Compiled blocks keep guest
  registers in wasm locals, write back on every exit and are position
  independent (pc is an argument). Only the leading run of fast ops is
  compiled; the interpreter carries on from the first slow op. JS enables it
  with `Subimago.enableJit()` (the page does, `?nojit` turns it off).

Measured (Node 25, this machine): cold Linux boot is about break-even, because
boot is mostly cold code, MMIO and traps; a hot ALU loop goes 144 → 246 MIPS
and a mixed kernel+userland `sha256sum` 109 → 130 MIPS. Known limits, in order
of likely payoff: every load/store still calls a helper (no inline TLB), each
block returns to the dispatcher instead of looping or linking inside wasm,
and each block is its own module (instantiation is the main cost on cold code).

## Why our own core

Surveyed 2026-12: the Rust RISC-V crates on crates.io are either stale
(`rvemu` 2021, `rv64emu` 2023) or RV64IMAC only (`rueda-rvemu`). Mainstream
riscv64 userlands (Alpine, Debian) are built for rv64gc and need F/D. We
also need the memory model to support snapshots and CoW, and the dispatch
loop to be replaceable by a JIT. Writing the core is a few thousand lines;
the existing ones remain useful as test oracles.

## Open questions

- Guest image: decided. Kernel built from a pinned 6.12 LTS tarball (riscv
  defconfig, no modules) with the xPack GCC; userland is Alpine's minirootfs
  (musl + busybox) packed into an initramfs. Revisit the kernel config for
  boot time once it boots.
- Relay deployment: who runs it for users of a hosted page? Self-hosted
  only for now.
- SMP/threads: single hart until phase 7.
