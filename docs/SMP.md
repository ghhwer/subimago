# Several cores

A machine can have up to 16 cores, which really run at the same time: in the terminal each in a process of its own, in a browser each in a Worker. There is
nothing to choose but their number.

| | One core | Several |
|---|---|---|
| Runs on | the emulator's own thread or Worker | a process or Worker for each |
| The guest's time is | the real one, or with `--fast-forward` counted in instructions | the real one |
| Does the same again | with `--fast-forward` | never |

So tests that compare two runs, such as the one in lock step, use one core.

## What the cores share

- **Memory** is read and written in place, and the guest's atomics are the host's. An exclusive store succeeds if memory still holds what the load read, so a
  value that changed and changed back is not noticed.
- **The interrupt controller** is behind a lock. An interrupt sets a flag of the core it is for, and wakes it.
- **Everything else belongs to a core**: registers, TLB, decoded blocks and compiled code. To invalidate something everywhere, a core leaves a request with the
  others, and waits until all that could notice have served it.
- **Time** is the host's clock. It is read when the guest asks, when a core sleeps or wakes, and now and then to see whether a timer is due, because on some
  hosts reading it takes microseconds. The clocks of two Workers can differ a little, so the latest time anyone was told is shared: it never goes back.

`crates/machine/src/mt.rs` has the loop that every core runs, and `share.rs` the locks and wake-ups.

## In the terminal: processes

Each core is a process, forked before the guest starts. Memory and the interrupt controller are in a mapping that they share. The other devices belong to the
parent: a core leaves what it wants from them, and `Machine::run` does it, so whoever embeds the machine has to keep calling that. If a core's process dies, the
machine stops, and the cores die with the parent.

## In a browser: Workers

Each core has its own instance of the module, all on the same memory, and installs its compiled code in its own function table. The module imports that memory
and a clock, and nothing else; there is a test that says so.

- **Every machine needs a page that may share memory**, with one core too: both builds of the module are made for it. What that asks of the page is in
  [the SDK](SDK.md#add-it-to-your-site).
- **The machine's Worker waits until every core has reported** before it starts. From then on it blocks, and a browser starts nested Workers only while their
  parent is free.
- `make test-threads` runs this in Node, with `scripts/threads-wasm.mjs` in the place of `sdk/cores.js`. The page's own part is not tested automatically: after
  a change to it, try the [demo](../examples/demo/README.md) with several cores.
