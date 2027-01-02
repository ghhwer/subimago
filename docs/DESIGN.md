# Design

How Subimago works inside, and why it is made like that. The comment at the top of each file says more about its part.

## Goals

- **Boot fast enough to feel disposable.** If spinning one up isn't cheaper than thinking about whether you should, the ephemerality is a gimmick.
- **Real software support.** The measure of success is running an ordinary program that was never built with Subimago in mind, without patching it first.
- **Hermetic.** A guest that can't reach the host can't damage it. The sandbox is the security boundary, and it's the whole boundary.
- **Cheap at scale.** One is convenient. A thousand simultaneously should still be reasonable.
- **Sized to the job.** Whoever starts a machine chooses its memory, its disk and its cores.

Not goals:

- Being a general-purpose desktop, a gaming platform, or a place to keep your data.
- Persistence as a first-class feature. Durable state is opt-in, and stays opt-in.
- Reimplementing the Linux ecosystem. Subimago runs existing software; it doesn't ask that software to change.

## The parts

```mermaid
flowchart LR
  subgraph browser["Browser"]
    app["A web app"] <--> sdk["The SDK"]
    sdk <--> wasm["In a Worker, subimago.wasm:<br>processor, devices, filesystem, gateway"]
  end
  sdk <-- "releases" --> server["subimago-server"]
  wasm <-- "files, network" --> server
  server <--> net(("Internet"))
```

The module has no dependency but a WebAssembly engine: all it imports is its memory and a clock. Everything else goes through its caller, so the same machine
runs in the command line, which reads files and opens sockets itself and needs no server.

| Path | Contents |
|---|---|
| `crates/core` | the AArch64 processor: interpreter, FP and SIMD, MMU, and the compiler to WebAssembly |
| `crates/machine` | RAM, interrupt controller, timer, UART, virtio, firmware calls, device tree |
| `crates/vfs` | the layered filesystem and its 9P server |
| `crates/net` | the guest's gateway, and the format in which its traffic leaves the module |
| `crates/web` | the WebAssembly interface |
| `crates/cli` | `subimago`: runs machines, builds layers, pushes releases |
| `crates/server` | `subimago-server`: keeps releases, and gives web apps those and a network |
| `crates/store` | a project's layers, and the format of a release: what those two share |
| `crates/agent` | runs in the guest: starts commands and terminals, and handles files for the host |
| `crates/term` | how both programs write to a terminal |
| `sdk/`, `examples/demo` | the SDK, and an app built on it |
| `kernel-and-bases/` | what builds the kernel and the bases |

## Processor

The guest sees ARMv8.0 in 64-bit mode, with Advanced SIMD, the AES, SHA-1, SHA-256 and `PMULL` instructions, and a little of what came later: LSE atomics,
CRC32, `LDAPR` and `FJCVTZS`. It is ARM because some software only comes as ARM binaries, and a core of our own because everything in it is laid out for
compiling to WebAssembly.

- **The interpreter is the reference.** It runs blocks of decoded instructions, which are kept by physical address, so that all mappings of a page share them.
- **In the browser, blocks that run often are compiled** to WebAssembly (`crates/core/src/jit.rs`). A module cannot change its own code, so the emulator writes
  another one and its host instantiates that between two slices of work. Registers live in wasm locals, and guest loops become wasm loops. What is rare calls
  the interpreter's own code, so that there is one implementation of it. The command line only interprets.
- **Two builds**, with 32- and 64-bit memory. The second can have 2 GiB of guest memory and more, and pays for it with explicit bounds checks. Both have the
  same interface to JavaScript.

## Machine

An interrupt controller (GICv3), a timer, a UART for the console, and virtio devices for the disk, the network and the agent. The emulator itself answers the
firmware's calls, so there is no firmware. Several cores are in [Several cores](SMP.md), and the disk is in [Storage](STORAGE.md).

## Network

A browser cannot open sockets, so a machine in a page needs a relay. What it does not need is trust in one:

- **The gateway is in the module.** The guest has an ordinary network card. The gateway gives it an address, answers its DNS, and ends its TCP connections and
  UDP flows. What leaves the sandbox is never the guest's packets, but requests such as "open a connection to this host". They are
  [the relay's frames](RELAY.md), which a page sends on with `fetch()` and the command line turns into sockets.
- **No network unless it is given.** Without it the machine has no card at all. With it, the gateway refuses private addresses and, if asked, all but some
  ports. The relay does so too, as it cannot know who is asking.
- **TLS stays in the guest.** The relay sees where connections go, and only ciphertext of what they carry. Certificates are the guest's business, as on any
  Linux.
- **The guest gets the real result.** Its `connect` is held until the connection outside is there, or failed.

Passing the guest's packets to a virtual switch in the relay would be simpler on the wire. But then the relay would see them all, and would have to keep
machines apart.

## Commands, terminals and files

The host does not type into the console: it talks to a small agent in the guest, over virtio-vsock, with a stream for each command, terminal or file.

- **The agent comes with the kernel's initramfs** and starts before the root's own init. So it needs nothing from the layers, and is never in one.
- **Only the host opens streams.** A program in the guest cannot reach the host. What comes back is treated as untrusted.
- **Each stream has its own flow control.** A command whose output nobody reads waits, and holds up no other.
- **A command is over when its own process ends**, whatever it left running. When the host leaves first, all that the command started is ended.

## Speed

Seconds on the development machine, in January 2027. WebAssembly is the 32-bit build in Node (`make bench`), which compiles what runs often. The command line
only interprets.

| | WebAssembly | Terminal |
|---|---|---|
| Boot, until there is a shell | 0.6 | 0.6 |
| Shell loop, 100,000 passes | 4.6 | 17.6 |
| `sha256sum` of 32 MiB | 3.8 | 13.3 |
| Python: start | 0.7 | 0.6 |
| Python: import json, re and asyncio | 3.8 | 4.0 |
| Python: integer loop, float loop, JSON | 2.0, 1.3, 2.2 | 5.4, 3.8, 5.1 |
| Node: start | 1.6 | 1.7 |
| Node: integer loop, JSON | 1.3, 1.4 | 3.3, 2.7 |
| `npm --version` | 6.1 | 6.4 |

A program that starts runs most of its code once, which is not worth compiling. All files were at hand here; in a page they are loaded first.

`openssl` uses the processor's instructions for cryptography: in WebAssembly it does 30 MB/s of AES-256-GCM, and 52 MB/s of SHA-256. BusyBox's `sha256sum` does
not use them.

## How the processor is tested

- More than 5000 programs from GCC's test suite check themselves, interpreted and with nearly everything compiled. One of our own does so for the crypto
  instructions.
- Linux boots twice in lock step, with and without the compiler: all registers are compared after every turn, and memory now and then.
- Small programs without an operating system test interrupts, the timer, firmware calls, and atomics between cores.

## What is missing

- **Processor:** 32-bit programs, and most of what came after ARMv8.0, such as SVE, SHA-512, DotProd and half-precision arithmetic. The guest is told so, and
  programs that check do without; those built for a later version fail. Of floating point: exception flags other than `QC`, rounding modes other than to nearest
  for arithmetic, and flush-to-zero.
- **Speed limit:** a machine runs as fast as it can.
- **Network:** nobody can connect to a machine. There is no IPv6, and no traceroute.
